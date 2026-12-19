//! `serve`: directories of tapes as one ACP agent, each tape a model. The
//! model picker chooses what the next prompt plays, so a client compares
//! cases with no agent configured per tape.
//!
//! A turn plays as `play --autoplay` does: the first recorded prompt stands
//! for the live one, and later ones arrive as `user_message_chunk` updates.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::{Context, bail};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex as AsyncMutex, Notify, oneshot};

use crate::play::Pacer;
use crate::tape::{Direction, Kind, Message, Payload, Tape};

const MODEL_OPTION: &str = "model";
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;
const TOOL_CALL_ID_FIELDS: [&str; 3] = [
    "/params/update/toolCallId",
    "/params/toolCall/toolCallId",
    "/params/toolCallId",
];

pub struct Options {
    pub dirs: Vec<PathBuf>,
    pub pacer: Pacer,
}

struct Group {
    id: String,
    tapes: Vec<Served>,
}

struct Served {
    value: String,
    name: String,
    messages: Vec<Message>,
}

struct Session {
    model: Mutex<String>,
    cancelled: AtomicBool,
    cancelling: Notify,
}

impl Session {
    fn model(&self) -> String {
        self.model
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

struct Server {
    groups: Vec<Group>,
    pacer: Pacer,
    stdout: AsyncMutex<tokio::io::Stdout>,
    sessions: Mutex<HashMap<String, Arc<Session>>>,
    pending: Mutex<HashMap<String, oneshot::Sender<()>>>,
    next_request_id: AtomicU64,
}

pub async fn run(options: Options) -> anyhow::Result<i32> {
    let server = Arc::new(Server {
        groups: load_groups(&options.dirs)?,
        pacer: options.pacer,
        stdout: AsyncMutex::new(tokio::io::stdout()),
        sessions: Mutex::default(),
        pending: Mutex::default(),
        next_request_id: AtomicU64::new(0),
    });
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        let message = Message::classify(0, 0, Direction::ClientToAgent, &line);
        Arc::clone(&server).dispatch(message).await?;
    }
    Ok(0)
}

fn load_groups(dirs: &[PathBuf]) -> anyhow::Result<Vec<Group>> {
    let groups = dirs
        .iter()
        .map(|dir| load_group(dir))
        .collect::<anyhow::Result<Vec<_>>>()?;
    if groups.iter().all(|group| group.tapes.is_empty()) {
        bail!("no tapes to serve: looked for *.jsonl in {dirs:?}");
    }
    let mut seen = HashSet::new();
    for tape in groups.iter().flat_map(|group| &group.tapes) {
        if !seen.insert(tape.value.as_str()) {
            bail!("two tapes would both be served as `{}`", tape.value);
        }
    }
    Ok(groups)
}

fn load_group(dir: &Path) -> anyhow::Result<Group> {
    let id = dir.file_name().map_or_else(
        || "tapes".into(),
        |name| name.to_string_lossy().into_owned(),
    );
    let mut paths = std::fs::read_dir(dir)
        .with_context(|| format!("cannot read {}", dir.display()))?
        .map(|entry| entry.map(|e| e.path()))
        .collect::<Result<Vec<_>, _>>()?;
    paths.retain(|path| path.extension().is_some_and(|e| e == "jsonl"));
    paths.sort();
    let tapes = paths
        .iter()
        .map(|path| {
            let tape =
                Tape::load(path).with_context(|| format!("cannot serve {}", path.display()))?;
            let name = tape_name(path);
            Ok(Served {
                value: format!("{id}/{name}"),
                name,
                messages: tape.messages,
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    Ok(Group { id, tapes })
}

fn tape_name(path: &Path) -> String {
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    stem.strip_suffix(".tape").unwrap_or(&stem).to_owned()
}

fn session_of(message: &Message) -> Option<String> {
    message
        .params()
        .and_then(|p| p.get("sessionId"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn id_key(id: &Value) -> String {
    id.to_string()
}

impl Server {
    async fn write(&self, value: &Value) -> anyhow::Result<()> {
        let mut stdout = self.stdout.lock().await;
        stdout.write_all(value.to_string().as_bytes()).await?;
        stdout.write_all(b"\n").await?;
        stdout.flush().await?;
        Ok(())
    }

    async fn respond(&self, id: &Value, result: Value) -> anyhow::Result<()> {
        self.write(&json!({"jsonrpc": "2.0", "id": id, "result": result}))
            .await
    }

    async fn refuse(&self, id: &Value, code: i64, message: &str) -> anyhow::Result<()> {
        self.write(
            &json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}),
        )
        .await
    }

    fn session(&self, id: &str) -> Option<Arc<Session>> {
        self.sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(id)
            .cloned()
    }

    fn tape(&self, value: &str) -> Option<&Served> {
        self.groups
            .iter()
            .flat_map(|group| &group.tapes)
            .find(|tape| tape.value == value)
    }

    fn first_model(&self) -> Option<&str> {
        self.groups
            .iter()
            .flat_map(|group| &group.tapes)
            .map(|tape| tape.value.as_str())
            .next()
    }

    fn config_options(&self, current: &str) -> Value {
        let groups: Vec<Value> = self
            .groups
            .iter()
            .filter(|group| !group.tapes.is_empty())
            .map(|group| {
                let options: Vec<Value> = group
                    .tapes
                    .iter()
                    .map(|tape| json!({"value": tape.value, "name": tape.name}))
                    .collect();
                json!({"group": group.id, "name": group.id, "options": options})
            })
            .collect();
        json!([{
            "id": MODEL_OPTION,
            "name": "Model",
            "category": "model",
            "type": "select",
            "currentValue": current,
            "options": groups,
        }])
    }

    async fn dispatch(self: Arc<Self>, message: Message) -> anyhow::Result<()> {
        match message.kind {
            Kind::Request => self.dispatch_request(&message).await,
            Kind::Response => {
                let waiter = message.msg_id.as_ref().and_then(|id| {
                    self.pending
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .remove(&id_key(id))
                });
                if let Some(waiter) = waiter {
                    let _ = waiter.send(());
                }
                Ok(())
            }
            Kind::Notification => {
                if message.method.as_deref() == Some("session/cancel")
                    && let Some(session) = session_of(&message).and_then(|id| self.session(&id))
                {
                    session.cancelled.store(true, Ordering::SeqCst);
                    session.cancelling.notify_waiters();
                }
                Ok(())
            }
            Kind::Unclassified | Kind::Raw => Ok(()),
        }
    }

    async fn dispatch_request(self: Arc<Self>, message: &Message) -> anyhow::Result<()> {
        let id = message.msg_id.clone().unwrap_or(Value::Null);
        match message.method.as_deref().unwrap_or_default() {
            "initialize" => {
                let result = json!({
                    "protocolVersion": 1,
                    "agentCapabilities": {},
                    "agentInfo": {"name": "acp-cassette", "version": env!("CARGO_PKG_VERSION")},
                    "authMethods": [],
                });
                self.respond(&id, result).await
            }
            "session/new" => self.new_session(&id).await,
            "session/set_config_option" => self.set_model(&id, message).await,
            "session/prompt" => self.prompt(id, message).await,
            method => {
                let text = format!("serve does not answer `{method}`");
                self.refuse(&id, METHOD_NOT_FOUND, &text).await
            }
        }
    }

    async fn new_session(&self, id: &Value) -> anyhow::Result<()> {
        let Some(model) = self.first_model().map(str::to_owned) else {
            return self.refuse(id, -32000, "no tapes to serve").await;
        };
        let session_id = uuid::Uuid::new_v4().to_string();
        let result = json!({"sessionId": session_id, "configOptions": self.config_options(&model)});
        self.sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                session_id,
                Arc::new(Session {
                    model: Mutex::new(model),
                    cancelled: AtomicBool::new(false),
                    cancelling: Notify::new(),
                }),
            );
        self.respond(id, result).await
    }

    async fn set_model(&self, id: &Value, message: &Message) -> anyhow::Result<()> {
        let params = message.params();
        let option = params
            .and_then(|p| p.get("configId"))
            .and_then(Value::as_str);
        let value = params.and_then(|p| p.get("value")).and_then(Value::as_str);
        let session = session_of(message).and_then(|sid| self.session(&sid));
        let (Some(MODEL_OPTION), Some(value), Some(session)) = (option, value, session) else {
            return self
                .refuse(
                    id,
                    INVALID_PARAMS,
                    "serve sets only `model` on a live session",
                )
                .await;
        };
        if self.tape(value).is_none() {
            let text = format!("no tape is served as `{value}`");
            return self.refuse(id, INVALID_PARAMS, &text).await;
        }
        value.clone_into(&mut session.model.lock().unwrap_or_else(PoisonError::into_inner));
        self.respond(id, json!({"configOptions": self.config_options(value)}))
            .await
    }

    async fn prompt(self: Arc<Self>, id: Value, message: &Message) -> anyhow::Result<()> {
        let live_session = session_of(message).unwrap_or_default();
        let Some(session) = self.session(&live_session) else {
            let text = format!("no session `{live_session}`");
            return self.refuse(&id, INVALID_PARAMS, &text).await;
        };
        session.cancelled.store(false, Ordering::SeqCst);
        // why: a turn parked on a permission still needs this loop to read the answer.
        tokio::spawn(async move {
            let model = session.model();
            let turn = Turn {
                server: &self,
                session: &session,
                live_session,
                live_id: id,
                tool_call_suffix: uuid::Uuid::new_v4().to_string(),
            };
            if let Err(err) = turn.play(&model).await {
                eprintln!("acp-cassette serve: {err:#}");
            }
        });
        Ok(())
    }
}

struct Turn<'a> {
    server: &'a Server,
    session: &'a Session,
    live_session: String,
    live_id: Value,
    tool_call_suffix: String,
}

impl Turn<'_> {
    async fn play(&self, model: &str) -> anyhow::Result<()> {
        let tape = self.server.tape(model).context("the chosen tape is gone")?;
        let messages = &tape.messages;
        let is_prompt = |m: &Message| {
            m.is(Direction::ClientToAgent, Kind::Request)
                && m.method.as_deref() == Some("session/prompt")
        };
        let Some(first) = messages.iter().position(is_prompt) else {
            return self.answer("end_turn").await;
        };
        let recorded_session = session_of(&messages[first]).unwrap_or_default();
        let answer_at = (first..messages.len()).rev().find(|&idx| {
            messages[idx].is(Direction::AgentToClient, Kind::Response)
                && messages[idx]
                    .exchange
                    .and_then(|seq| messages.iter().find(|m| m.seq == seq))
                    .is_some_and(is_prompt)
        });
        let mut prev = &messages[first];
        let mut answered = false;
        for (idx, message) in messages.iter().enumerate().skip(first + 1) {
            if self.session.cancelled.load(Ordering::SeqCst) {
                break;
            }
            let lines = self.lines_for(message, idx, answer_at, &recorded_session);
            if lines.is_empty() {
                continue;
            }
            let gap = self.server.pacer.gap(Some(prev), message);
            if !gap.is_zero() {
                tokio::select! {
                    () = tokio::time::sleep(gap) => {}
                    () = self.session.cancelling.notified() => break,
                }
            }
            prev = message;
            answered |= answer_at == Some(idx);
            for line in lines {
                self.emit(message, line).await?;
            }
        }
        if answered {
            return Ok(());
        }
        let cancelled = self.session.cancelled.load(Ordering::SeqCst);
        self.answer(if cancelled { "cancelled" } else { "end_turn" })
            .await
    }

    /// Empty for what the live turn does not relay: a client message other than
    /// a later prompt, an earlier turn's end, and the tape's own config, which
    /// would replace the list of tapes in the picker.
    fn lines_for(
        &self,
        message: &Message,
        idx: usize,
        answer_at: Option<usize>,
        recorded_session: &str,
    ) -> Vec<Map<String, Value>> {
        let Payload::Json(payload) = &message.payload else {
            return Vec::new();
        };
        let lines = match (message.direction, message.kind) {
            (Direction::ClientToAgent, Kind::Request)
                if message.method.as_deref() == Some("session/prompt") =>
            {
                relayed_prompt(message)
            }
            (Direction::ClientToAgent, _) | (_, Kind::Unclassified | Kind::Raw) => Vec::new(),
            (Direction::AgentToClient, Kind::Response) if answer_at != Some(idx) => Vec::new(),
            (Direction::AgentToClient, Kind::Response) => {
                let mut answer = payload.clone();
                answer.insert("id".into(), self.live_id.clone());
                vec![answer]
            }
            (Direction::AgentToClient, _) if rewrites_config(message) => Vec::new(),
            (Direction::AgentToClient, _) => vec![payload.clone()],
        };
        lines
            .into_iter()
            .map(|line| {
                let mut value = Value::Object(line);
                rewrite_session(&mut value, recorded_session, &self.live_session);
                rewrite_tool_call_ids(&mut value, &self.tool_call_suffix);
                value
            })
            .filter_map(|value| match value {
                Value::Object(map) => Some(map),
                _ => None,
            })
            .collect()
    }

    async fn emit(&self, message: &Message, mut line: Map<String, Value>) -> anyhow::Result<()> {
        if !message.is(Direction::AgentToClient, Kind::Request) {
            return self.server.write(&Value::Object(line)).await;
        }
        let issued = json!(self.server.next_request_id.fetch_add(1, Ordering::Relaxed));
        let (answered, answer) = oneshot::channel();
        self.server
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id_key(&issued), answered);
        line.insert("id".into(), issued);
        self.server.write(&Value::Object(line)).await?;
        let _ = answer.await;
        Ok(())
    }

    async fn answer(&self, stop_reason: &str) -> anyhow::Result<()> {
        self.server
            .respond(&self.live_id, json!({"stopReason": stop_reason}))
            .await
    }
}

fn rewrites_config(message: &Message) -> bool {
    message
        .params()
        .and_then(|p| p.get("update"))
        .and_then(|u| u.get("sessionUpdate"))
        .and_then(Value::as_str)
        == Some("config_option_update")
}

fn relayed_prompt(message: &Message) -> Vec<Map<String, Value>> {
    let session = session_of(message).unwrap_or_default();
    let message_id = format!("relayed-prompt-{}", message.seq);
    message
        .params()
        .and_then(|p| p.get("prompt"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|block| {
            let line = json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {"sessionId": session, "update": {
                    "sessionUpdate": "user_message_chunk",
                    "messageId": message_id,
                    "content": block,
                }},
            });
            match line {
                Value::Object(map) => Some(map),
                _ => None,
            }
        })
        .collect()
}

fn rewrite_session(value: &mut Value, recorded: &str, live: &str) {
    match value {
        Value::String(text) if text == recorded => live.clone_into(text),
        Value::Array(items) => items
            .iter_mut()
            .for_each(|v| rewrite_session(v, recorded, live)),
        Value::Object(map) => map
            .values_mut()
            .for_each(|v| rewrite_session(v, recorded, live)),
        _ => {}
    }
}

fn rewrite_tool_call_ids(line: &mut Value, suffix: &str) {
    for field in TOOL_CALL_ID_FIELDS {
        if let Some(Value::String(id)) = line.pointer_mut(field) {
            *id = format!("{id}-{suffix}");
        }
    }
}
