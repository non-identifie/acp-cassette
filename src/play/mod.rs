//! `play`: the tape back as an ACP agent on stdio. Recorded agent→client
//! messages are emitted in order with the recorded gaps between them; each
//! recorded client→agent request gates on the live client sending its own,
//! and a recorded agent→client request (`session/request_permission`) is
//! re-issued and blocks on the client's real answer.
//!
//! The tape splits at its first recorded `session/new`: what precedes it is
//! the connection's preamble, played once; what follows is a session's
//! script, played by one track per live `session/new`. Tracks run side by
//! side, so a session parked on a permission never holds up another.
//!
//! The player speaks JSON-RPC lines directly. A payload is edited only to
//! route it — the live request id on a response, a connection-unique id on a
//! re-issued request, the live session id — and is otherwise emitted as
//! recorded.

mod pacer;

use std::collections::{HashMap, VecDeque};
use std::ops::Range;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::Context;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

pub use pacer::{PaceMode, Pacer};

use crate::tape::{
    Chunking, Direction, Header, Kind, Message, Payload, Permissions, ProtocolVersion, Tape,
};

pub struct Options {
    pub tape: PathBuf,
    pub pacer: Pacer,
    /// A prompt or method mismatch is an error instead of a stderr report.
    pub strict: bool,
    pub keep_session_id: bool,
    pub autoplay: bool,
    pub require_chunking: Option<Chunking>,
    pub require_permissions: Option<Permissions>,
}

#[derive(Debug, thiserror::Error)]
pub enum Refusal {
    #[error("tape fidelity is chunking: {found:?}, but {required:?} is required")]
    Chunking { found: Chunking, required: Chunking },
    #[error("tape fidelity is permissions: {found:?}, but {required:?} is required")]
    Permissions {
        found: Permissions,
        required: Permissions,
    },
}

pub async fn run(options: Options) -> anyhow::Result<i32> {
    let tape = Tape::load(&options.tape)
        .with_context(|| format!("cannot play {}", options.tape.display()))?;
    if tape.truncated_tail {
        report("the tape ends in a cut-off line; playing what precedes it");
    }
    check_fidelity(&tape.header, &options)?;
    let script_start = tape
        .messages
        .iter()
        .position(|m| {
            m.is(Direction::ClientToAgent, Kind::Request)
                && m.method.as_deref() == Some("session/new")
        })
        .unwrap_or(tape.messages.len());
    let (tx, rx) = mpsc::channel(64);
    tokio::spawn(read_client(tx));
    let (exit_tx, exit_rx) = mpsc::channel(1);
    let shared = Arc::new(Shared {
        header: tape.header,
        messages: tape.messages,
        options,
        stdout: tokio::sync::Mutex::new(tokio::io::stdout()),
        routes: Mutex::new(Routes::default()),
        next_request_id: AtomicU64::new(0),
        refused: AtomicBool::new(false),
        exit: exit_tx,
    });

    let mut preamble = Track::new(Arc::clone(&shared), 0..script_start, rx, None);
    if let Flow::Exit(code) = preamble.play_to_end().await? {
        return Ok(code);
    }
    let script = script_start..shared.messages.len();
    Dispatcher {
        shared,
        inbox: preamble.inbox,
        queued: preamble.queued,
        exit: exit_rx,
        script,
    }
    .run()
    .await
}

fn check_fidelity(header: &Header, options: &Options) -> Result<(), Refusal> {
    if let Some(required) = options.require_chunking
        && header.fidelity.chunking != required
    {
        return Err(Refusal::Chunking {
            found: header.fidelity.chunking,
            required,
        });
    }
    if let Some(required) = options.require_permissions
        && header.fidelity.permissions != required
    {
        return Err(Refusal::Permissions {
            found: header.fidelity.permissions,
            required,
        });
    }
    Ok(())
}

async fn read_client(tx: mpsc::Sender<Message>) {
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if line.trim().is_empty() {
            continue;
        }
        let message = Message::classify(0, 0, Direction::ClientToAgent, &line);
        if tx.send(message).await.is_err() {
            break;
        }
    }
}

fn report(text: &str) {
    eprintln!("acp-cassette play: {text}");
}

fn id_key(id: &Value) -> String {
    id.to_string()
}

fn session_of(message: &Message) -> Option<String> {
    message
        .params()
        .and_then(|p| p.get("sessionId"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn note_notification(message: &Message) {
    if message.method.as_deref() == Some("session/cancel") {
        report("ignoring session/cancel: a recorded turn plays to its end");
    }
}

enum Flow {
    Continue,
    Exit(i32),
}

enum Rewind {
    To(Box<Message>, usize),
    Exit(i32),
}

/// A live prompt that `--autoplay` is answering with the rest of the script.
struct Autoplay {
    live_id: Value,
    /// The recorded prompt response that answers the live prompt; every
    /// earlier one ended a turn the client never asked for, and is dropped.
    answer_at: Option<usize>,
    cancelled: bool,
}

/// Where a live client message goes once the preamble has played: a request
/// by its `sessionId`, a response by the id of the request it answers.
#[derive(Default)]
struct Routes {
    sessions: HashMap<String, mpsc::Sender<Message>>,
    pending: HashMap<String, mpsc::Sender<Message>>,
}

struct Shared {
    header: Header,
    messages: Vec<Message>,
    options: Options,
    stdout: tokio::sync::Mutex<tokio::io::Stdout>,
    routes: Mutex<Routes>,
    next_request_id: AtomicU64,
    refused: AtomicBool,
    /// A track's refusal that ends the player, under `--strict` or on a
    /// protocol mismatch.
    exit: mpsc::Sender<i32>,
}

impl Shared {
    async fn write_line(&self, line: &str) -> anyhow::Result<()> {
        let mut stdout = self.stdout.lock().await;
        stdout.write_all(line.as_bytes()).await?;
        stdout.write_all(b"\n").await?;
        stdout.flush().await?;
        Ok(())
    }

    async fn respond_error(
        &self,
        id: Option<&Value>,
        code: i64,
        message: &str,
    ) -> anyhow::Result<()> {
        let line = json!({"jsonrpc": "2.0", "id": id.cloned().unwrap_or(Value::Null), "error": {"code": code, "message": message}});
        self.write_line(&line.to_string()).await
    }

    /// why: the client can read the refusal and hang up before the track's
    /// exit code reaches the dispatcher, so the code is recorded first.
    async fn refuse(&self, id: Option<&Value>, code: i64, message: &str) -> anyhow::Result<()> {
        self.refused.store(true, Ordering::SeqCst);
        self.respond_error(id, code, message).await
    }

    fn routes(&self) -> std::sync::MutexGuard<'_, Routes> {
        self.routes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

struct Dispatcher {
    shared: Arc<Shared>,
    inbox: mpsc::Receiver<Message>,
    queued: VecDeque<Message>,
    exit: mpsc::Receiver<i32>,
    script: Range<usize>,
}

impl Dispatcher {
    async fn run(mut self) -> anyhow::Result<i32> {
        while let Some(message) = self.queued.pop_front() {
            if let Some(code) = self.dispatch(message).await? {
                return Ok(code);
            }
        }
        loop {
            tokio::select! {
                Some(code) = self.exit.recv() => return Ok(code),
                message = self.inbox.recv() => {
                    let Some(message) = message else {
                        return Ok(i32::from(self.shared.refused.load(Ordering::SeqCst)));
                    };
                    if let Some(code) = self.dispatch(message).await? {
                        return Ok(code);
                    }
                }
            }
        }
    }

    async fn dispatch(&mut self, message: Message) -> anyhow::Result<Option<i32>> {
        match message.kind {
            Kind::Response => {
                let route = message
                    .msg_id
                    .as_ref()
                    .and_then(|id| self.shared.routes().pending.remove(&id_key(id)));
                if let Some(track) = route {
                    let _ = track.send(message).await;
                }
                Ok(None)
            }
            Kind::Notification => {
                let route = session_of(&message)
                    .and_then(|sid| self.shared.routes().sessions.get(&sid).cloned());
                match route {
                    Some(track) => {
                        let _ = track.send(message).await;
                    }
                    None => note_notification(&message),
                }
                Ok(None)
            }
            Kind::Request => self.dispatch_request(message).await,
            Kind::Unclassified | Kind::Raw => Ok(None),
        }
    }

    async fn dispatch_request(&mut self, message: Message) -> anyhow::Result<Option<i32>> {
        let sid = session_of(&message);
        let route = sid
            .as_ref()
            .and_then(|sid| self.shared.routes().sessions.get(sid).cloned());
        if let Some(track) = route {
            let _ = track.send(message).await;
            return Ok(None);
        }
        let method = message.method.clone().unwrap_or_default();
        if !self.script.is_empty() && method == "session/new" {
            let (tx, rx) = mpsc::channel(64);
            let track = Track::new(
                Arc::clone(&self.shared),
                self.script.clone(),
                rx,
                Some(tx.clone()),
            );
            let _ = tx.send(message).await;
            tokio::spawn(track.run());
            return Ok(None);
        }
        let text = match sid {
            Some(sid) => format!("the player holds no session `{sid}` to answer `{method}`"),
            None => format!("tape exhausted: the recording holds no answer to `{method}`"),
        };
        report(&text);
        self.shared
            .respond_error(message.msg_id.as_ref(), -32000, &text)
            .await?;
        Ok(self.shared.options.strict.then_some(1))
    }
}

/// One cursor over a range of the tape: the preamble, or one live session's
/// run through the script.
struct Track {
    shared: Arc<Shared>,
    range: Range<usize>,
    cursor: usize,
    prev: Option<usize>,
    inbox: mpsc::Receiver<Message>,
    /// This track's own inbox, handed to the routes it registers. The
    /// preamble has none: it reads the client directly.
    route: Option<mpsc::Sender<Message>>,
    /// Client requests that arrived while the track was waiting on
    /// something else (a permission answer), kept in arrival order.
    queued: VecDeque<Message>,
    id_map: HashMap<String, Value>,
    session_map: HashMap<String, String>,
    autoplay: Option<Autoplay>,
}

impl Track {
    fn new(
        shared: Arc<Shared>,
        range: Range<usize>,
        inbox: mpsc::Receiver<Message>,
        route: Option<mpsc::Sender<Message>>,
    ) -> Self {
        Self {
            shared,
            cursor: range.start,
            range,
            prev: None,
            inbox,
            route,
            queued: VecDeque::new(),
            id_map: HashMap::new(),
            session_map: HashMap::new(),
            autoplay: None,
        }
    }

    fn messages(&self) -> &[Message] {
        &self.shared.messages
    }

    async fn run(mut self) {
        let code = match self.play_session().await {
            Ok(code) => code,
            Err(err) => {
                report(&format!("{err:#}"));
                1
            }
        };
        if code != 0 {
            let _ = self.shared.exit.send(code).await;
        }
    }

    async fn play_session(&mut self) -> anyhow::Result<i32> {
        loop {
            if let Flow::Exit(code) = self.play_to_end().await? {
                return Ok(code);
            }
            let (live, idx) = match self.await_rewind().await? {
                Rewind::To(live, idx) => (*live, idx),
                Rewind::Exit(code) => return Ok(code),
            };
            report(&format!(
                "tape ended; rewinding to the recorded `{}`",
                self.messages()[idx].method.as_deref().unwrap_or("?")
            ));
            self.prev = None;
            if let Flow::Exit(code) = self.admit(live, idx).await? {
                return Ok(code);
            }
        }
    }

    async fn play_to_end(&mut self) -> anyhow::Result<Flow> {
        while self.cursor < self.range.end {
            if self.autoplay.is_some() {
                if let Flow::Exit(code) = self.autoplay_step().await? {
                    return Ok(Flow::Exit(code));
                }
                continue;
            }
            let idx = self.cursor;
            let (direction, kind) = (self.messages()[idx].direction, self.messages()[idx].kind);
            match (direction, kind) {
                (Direction::ClientToAgent, Kind::Request) => {
                    let Some(live) = self.next_client_request().await else {
                        return Ok(Flow::Exit(self.client_hung_up()));
                    };
                    if let Flow::Exit(code) = self.admit(live, idx).await? {
                        return Ok(Flow::Exit(code));
                    }
                }
                (Direction::ClientToAgent, _) => self.cursor += 1,
                (Direction::AgentToClient, Kind::Request) => {
                    let issued = self.play(idx).await?;
                    if !self.await_client_response(issued.as_ref()).await {
                        return Ok(Flow::Exit(self.client_hung_up()));
                    }
                }
                (Direction::AgentToClient, _) => {
                    self.play(idx).await?;
                }
            }
        }
        if self.autoplay.is_some() {
            self.answer_autoplay("end_turn").await?;
        }
        Ok(Flow::Continue)
    }

    async fn autoplay_step(&mut self) -> anyhow::Result<Flow> {
        self.poll_inbox();
        if self.autoplay.as_ref().is_some_and(|a| a.cancelled) {
            self.answer_autoplay("cancelled").await?;
            self.cursor = self.range.end;
            return Ok(Flow::Continue);
        }
        let idx = self.cursor;
        let message = &self.messages()[idx];
        match (message.direction, message.kind) {
            (Direction::ClientToAgent, Kind::Request)
                if message.method.as_deref() == Some("session/prompt") =>
            {
                self.play_prompt_as_user_message(idx).await?;
            }
            (Direction::ClientToAgent, _) => self.cursor += 1,
            (Direction::AgentToClient, Kind::Response) => {
                let answer_at = self.autoplay.as_ref().and_then(|a| a.answer_at);
                if answer_at == Some(idx) {
                    if let (Some(recorded), Some(autoplay)) =
                        (self.messages()[idx].msg_id.clone(), self.autoplay.take())
                    {
                        self.id_map.insert(id_key(&recorded), autoplay.live_id);
                    }
                    self.play(idx).await?;
                } else {
                    self.cursor += 1;
                }
            }
            (Direction::AgentToClient, Kind::Request) => {
                let issued = self.play(idx).await?;
                if !self.await_client_response(issued.as_ref()).await {
                    return Ok(Flow::Exit(self.client_hung_up()));
                }
            }
            (Direction::AgentToClient, _) => {
                self.play(idx).await?;
            }
        }
        Ok(Flow::Continue)
    }

    fn start_autoplay(&mut self, live_id: Value, from: usize) {
        let answer_at = (from..self.range.end).rev().find(|&j| {
            self.messages()[j].is(Direction::AgentToClient, Kind::Response)
                && self.messages()[j]
                    .exchange
                    .and_then(|seq| self.messages().iter().find(|m| m.seq == seq))
                    .is_some_and(|req| req.method.as_deref() == Some("session/prompt"))
        });
        self.autoplay = Some(Autoplay {
            live_id,
            answer_at,
            cancelled: false,
        });
    }

    async fn answer_autoplay(&mut self, stop_reason: &str) -> anyhow::Result<()> {
        let Some(autoplay) = self.autoplay.take() else {
            return Ok(());
        };
        let line = json!({"jsonrpc": "2.0", "id": autoplay.live_id, "result": {"stopReason": stop_reason}});
        self.shared.write_line(&line.to_string()).await
    }

    async fn play_prompt_as_user_message(&mut self, idx: usize) -> anyhow::Result<()> {
        self.pace(idx).await;
        let message = &self.messages()[idx];
        let sid = session_of(message).unwrap_or_default();
        let blocks = message
            .params()
            .and_then(|p| p.get("prompt"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        // why: a recorded turn can end with no agent output, so two relayed
        // prompts may arrive back to back; without an id a client reads the
        // second as more chunks of the first.
        let message_id = format!("relayed-prompt-{}", message.seq);
        for block in blocks {
            let mut value = json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": sid, "update": {"sessionUpdate": "user_message_chunk", "messageId": message_id, "content": block}}});
            self.rewrite_session_ids(&mut value);
            self.shared.write_line(&value.to_string()).await?;
        }
        self.prev = Some(idx);
        self.cursor = idx + 1;
        Ok(())
    }

    /// why: an autoplayed script never waits on the client between turns,
    /// so this is the only place a `session/cancel` can be seen in time.
    fn poll_inbox(&mut self) {
        while let Ok(message) = self.inbox.try_recv() {
            match message.kind {
                Kind::Request => self.queued.push_back(message),
                Kind::Notification => self.note(&message),
                _ => {}
            }
        }
    }

    fn note(&mut self, message: &Message) {
        match &mut self.autoplay {
            Some(autoplay) if message.method.as_deref() == Some("session/cancel") => {
                autoplay.cancelled = true;
            }
            _ => note_notification(message),
        }
    }

    /// Match a live client request against the recorded one at `idx`. A
    /// method mismatch skips ahead to the next recorded request with the
    /// live method when there is one, and otherwise plays the recorded turn
    /// anyway; both are reported, and both are errors under `--strict`.
    async fn admit(&mut self, live: Message, idx: usize) -> anyhow::Result<Flow> {
        let live_method = live.method.clone().unwrap_or_default();
        let mut matched = idx;
        let mut mismatch: Option<String> = None;
        if self.messages()[idx].method.as_deref() != Some(live_method.as_str()) {
            let ahead = (idx + 1..self.range.end).find(|&j| {
                self.messages()[j].is(Direction::ClientToAgent, Kind::Request)
                    && self.messages()[j].method.as_deref() == Some(live_method.as_str())
            });
            let recorded = self.messages()[idx].method.clone().unwrap_or_default();
            mismatch = Some(match ahead {
                Some(j) => {
                    matched = j;
                    format!(
                        "client sent `{live_method}` where the tape has `{recorded}`; skipped {} recorded message(s) to the next `{live_method}`",
                        j - idx
                    )
                }
                None => format!(
                    "client sent `{live_method}` where the tape has `{recorded}` and holds no later `{live_method}`; playing the recorded turn anyway"
                ),
            });
        } else if live_method == "session/prompt" {
            let recorded_prompt = self.messages()[idx].params().and_then(|p| p.get("prompt"));
            let live_prompt = live.params().and_then(|p| p.get("prompt"));
            if recorded_prompt != live_prompt {
                mismatch = Some(
                    "prompt differs from the recorded one; playing the recorded turn anyway".into(),
                );
            }
        }
        if let Some(text) = mismatch {
            if self.shared.options.strict {
                report(&format!("{text} (refused: --strict)"));
                self.shared
                    .refuse(live.msg_id.as_ref(), -32000, &text)
                    .await?;
                return Ok(Flow::Exit(1));
            }
            report(&text);
        }

        if live_method == "initialize" {
            let negotiated: Option<ProtocolVersion> = live
                .params()
                .and_then(|p| p.get("protocolVersion"))
                .and_then(|v| serde_json::from_value(v.clone()).ok());
            let check = negotiated.map_or_else(
                || Err("initialize carries no protocolVersion".to_string()),
                |v| {
                    self.shared
                        .header
                        .check_protocol_version(v)
                        .map_err(|e| e.to_string())
                },
            );
            if let Err(text) = check {
                report(&format!("{text} (refused)"));
                self.shared
                    .refuse(live.msg_id.as_ref(), -32602, &text)
                    .await?;
                return Ok(Flow::Exit(1));
            }
        }

        if let (Some(recorded), Some(live_id)) = (&self.messages()[matched].msg_id, &live.msg_id) {
            let key = id_key(recorded);
            self.id_map.insert(key, live_id.clone());
        }
        if !self.shared.options.keep_session_id
            && let (Some(recorded), Some(live_sid)) =
                (session_of(&self.messages()[matched]), session_of(&live))
        {
            self.session_map.insert(recorded, live_sid);
        }
        self.cursor = matched + 1;
        if self.shared.options.autoplay && live_method == "session/prompt" {
            self.start_autoplay(live.msg_id.clone().unwrap_or(Value::Null), self.cursor);
        }
        Ok(Flow::Continue)
    }

    async fn pace(&self, idx: usize) {
        let gap = self.shared.options.pacer.gap(
            self.prev.map(|p| &self.messages()[p]),
            &self.messages()[idx],
        );
        if !gap.is_zero() {
            tokio::time::sleep(gap).await;
        }
    }

    async fn play(&mut self, idx: usize) -> anyhow::Result<Option<Value>> {
        self.pace(idx).await;
        let mut issued = None;
        let line = match &self.messages()[idx].payload {
            Payload::Raw(text) => text.clone(),
            Payload::Json(map) => {
                let mut map = map.clone();
                match self.messages()[idx].kind {
                    Kind::Response => {
                        self.map_response_id(&mut map, idx);
                        self.learn_session_id(&map, idx);
                    }
                    Kind::Request => issued = Some(self.issue_request_id(&mut map)),
                    _ => {}
                }
                let mut value = Value::Object(map);
                self.rewrite_session_ids(&mut value);
                value.to_string()
            }
        };
        self.shared.write_line(&line).await?;
        self.prev = Some(idx);
        self.cursor = idx + 1;
        Ok(issued)
    }

    fn map_response_id(&self, map: &mut Map<String, Value>, idx: usize) {
        if let Some(recorded) = &self.messages()[idx].msg_id
            && let Some(live) = self.id_map.get(&id_key(recorded))
        {
            map.insert("id".into(), live.clone());
        }
    }

    /// why: tracks re-issue the same recorded request, so the recorded id
    /// would collide across sessions on the one connection.
    fn issue_request_id(&self, map: &mut Map<String, Value>) -> Value {
        let live = json!(self.shared.next_request_id.fetch_add(1, Ordering::Relaxed));
        map.insert("id".into(), live.clone());
        if let Some(route) = &self.route {
            self.shared
                .routes()
                .pending
                .insert(id_key(&live), route.clone());
        }
        live
    }

    fn learn_session_id(&mut self, map: &Map<String, Value>, idx: usize) {
        let answers_session_new = self.messages()[idx]
            .exchange
            .and_then(|seq| self.messages().iter().find(|m| m.seq == seq))
            .is_some_and(|req| req.method.as_deref() == Some("session/new"));
        if !answers_session_new {
            return;
        }
        let Some(recorded) = map
            .get("result")
            .and_then(|r| r.get("sessionId"))
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
            return;
        };
        let live = if self.shared.options.keep_session_id {
            recorded.clone()
        } else {
            uuid::Uuid::new_v4().to_string()
        };
        // why: registered before the response is written, so the client's
        // first request on the new session always finds its route.
        if let Some(route) = &self.route {
            self.shared
                .routes()
                .sessions
                .insert(live.clone(), route.clone());
        }
        self.session_map.insert(recorded, live);
    }

    fn rewrite_session_ids(&self, value: &mut Value) {
        if self.session_map.is_empty() {
            return;
        }
        match value {
            Value::String(s) => {
                if let Some(live) = self.session_map.get(s.as_str()) {
                    *s = live.clone();
                }
            }
            Value::Array(items) => items.iter_mut().for_each(|v| self.rewrite_session_ids(v)),
            Value::Object(map) => map.values_mut().for_each(|v| self.rewrite_session_ids(v)),
            _ => {}
        }
    }

    async fn next_client_request(&mut self) -> Option<Message> {
        if let Some(queued) = self.queued.pop_front() {
            return Some(queued);
        }
        loop {
            let message = self.inbox.recv().await?;
            match message.kind {
                Kind::Request => return Some(message),
                Kind::Notification => self.note(&message),
                _ => {}
            }
        }
    }

    async fn await_client_response(&mut self, issued: Option<&Value>) -> bool {
        let wanted = issued.map(id_key);
        loop {
            let Some(message) = self.inbox.recv().await else {
                return false;
            };
            match message.kind {
                Kind::Response if message.msg_id.as_ref().map(id_key) == wanted => return true,
                Kind::Request => self.queued.push_back(message),
                Kind::Notification => self.note(&message),
                _ => {}
            }
        }
    }

    async fn await_rewind(&mut self) -> anyhow::Result<Rewind> {
        loop {
            let Some(message) = self.next_client_request().await else {
                return Ok(Rewind::Exit(0));
            };
            let method = message.method.clone().unwrap_or_default();
            // why: a connection negotiates once; a second `initialize` is a
            // client bug, not a turn to replay.
            let recorded = (method != "initialize")
                .then(|| {
                    self.range.clone().find(|&j| {
                        self.messages()[j].is(Direction::ClientToAgent, Kind::Request)
                            && self.messages()[j].method.as_deref() == Some(method.as_str())
                    })
                })
                .flatten();
            if let Some(idx) = recorded {
                return Ok(Rewind::To(Box::new(message), idx));
            }
            let text = format!("tape exhausted: the recording holds no answer to `{method}`");
            report(&text);
            if self.shared.options.strict {
                self.shared
                    .refuse(message.msg_id.as_ref(), -32000, &text)
                    .await?;
                return Ok(Rewind::Exit(1));
            }
            self.shared
                .respond_error(message.msg_id.as_ref(), -32000, &text)
                .await?;
        }
    }

    fn client_hung_up(&self) -> i32 {
        let unplayed = self.range.end - self.cursor;
        if unplayed > 0 {
            report(&format!(
                "client closed with {unplayed} recorded message(s) unplayed"
            ));
        }
        0
    }
}
