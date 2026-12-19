//! `import`: a Claude Code session log to a tape, lossily and explicitly so.
//!
//! The log records whole messages — one row per complete block — so chunk
//! cadence is not in the source at all. Each text block is split and spread
//! across the measured gap to the next row: plausible cadence anchored to
//! real durations, marked `chunking: synthesized` in the header so a test
//! that needs real cadence refuses the tape. Claude Code's permission flow
//! has no round trip in the log, hence `permissions: absent`.

use std::collections::BTreeMap;
use std::io::BufRead;
use std::path::{Path, PathBuf};

use anyhow::Context;
use serde_json::{Map, Value, json};

use crate::redact::Redactor;
use crate::tape::{
    Agent, Chunking, Direction, FORMAT_VERSION, Fidelity, Header, Import, Message, Permissions,
    ProtocolVersion, Redaction, TapeWriter,
};

pub const IMPORTER: &str = "claude-code";

/// Target size of one synthesized chunk, in characters, cut at word
/// boundaries. Streaming agents emit a few words per update; this lands in
/// the same range on the fixture measured for the design (2026-09-22).
const CHUNK_CHARS: usize = 32;
const TRAILING_MS_PER_UPDATE: u64 = 40;

pub struct Options {
    pub source: PathBuf,
    pub output: PathBuf,
    pub redactor: Redactor,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Summary {
    pub rows: usize,
    pub imported_rows: usize,
    /// Rows and blocks the importer did not understand, by kind. Never
    /// dropped silently: the count is in the summary line.
    pub skipped: BTreeMap<String, usize>,
    pub messages: u64,
    pub span_ms: u64,
    pub output: PathBuf,
}

impl Summary {
    #[must_use]
    pub fn line(&self) -> String {
        let skipped = if self.skipped.is_empty() {
            "nothing skipped".to_string()
        } else {
            let parts: Vec<String> = self
                .skipped
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect();
            format!("skipped {}", parts.join(", "))
        };
        format!(
            "acp-cassette import: {} rows -> {} messages over {:.1} s into {}; {skipped}",
            self.imported_rows,
            self.messages,
            f64::from(u32::try_from(self.span_ms).unwrap_or(u32::MAX)) / 1000.0,
            self.output.display()
        )
    }
}

pub fn run(options: Options) -> anyhow::Result<Summary> {
    let file = std::fs::File::open(&options.source)
        .with_context(|| format!("cannot read {}", options.source.display()))?;
    let mut skipped: BTreeMap<String, usize> = BTreeMap::new();
    let mut rows: Vec<Row> = Vec::new();
    let mut total = 0;
    for line in std::io::BufReader::new(file).lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        total += 1;
        match classify_row(&line) {
            Ok(row) => rows.push(row),
            Err(kind) => *skipped.entry(kind).or_default() += 1,
        }
    }
    if rows.is_empty() {
        anyhow::bail!(
            "{}: no conversation rows found ({total} lines, skipped {skipped:?})",
            options.source.display()
        );
    }

    let session_id = rows
        .iter()
        .find_map(|r| r.session_id.clone())
        .unwrap_or_else(|| {
            options.source.file_stem().map_or_else(
                || "imported-session".into(),
                |s| s.to_string_lossy().into_owned(),
            )
        });
    let t0 = rows[0].at_ms;
    let header = Header {
        format_version: FORMAT_VERSION,
        recorded_at: jiff::Timestamp::from_millisecond(t0)
            .map(|t| t.strftime("%Y-%m-%dT%H:%M:%SZ").to_string())
            .unwrap_or_default(),
        protocol_version: ProtocolVersion::V1,
        agent: Agent {
            command: Vec::new(),
            info: Some(json!({
                "name": "acp-cassette import",
                "version": env!("CARGO_PKG_VERSION"),
                "vendor": IMPORTER,
                "model": rows.iter().find_map(|r| r.model.clone()),
            })),
        },
        import: Some(Import {
            importer: IMPORTER.into(),
            source: options.source.display().to_string(),
        }),
        fidelity: Fidelity {
            chunking: Chunking::Synthesized,
            permissions: Permissions::Absent,
        },
        redaction: Redaction {
            rules: options.redactor.rule_ids(),
        },
        extra: Map::new(),
    };
    let writer = TapeWriter::create(&options.output, &header)?;
    let mut emitter = Emitter {
        writer,
        redactor: &options.redactor,
        seq: 0,
        client_id: 0,
        session_id,
        open_turn: None,
        last_t: 0,
    };

    emitter.handshake()?;
    for (i, row) in rows.iter().enumerate() {
        let offset = u64::try_from(row.at_ms - t0).unwrap_or(0);
        let gap = rows
            .get(i + 1)
            .map(|next| u64::try_from(next.at_ms - row.at_ms).unwrap_or(0));
        match &row.body {
            Body::Prompt(text) => emitter.prompt(offset, text)?,
            Body::Assistant(blocks) => {
                let updates = Emitter::assistant_updates(blocks, &mut skipped);
                emitter.spread(offset, gap, updates)?;
            }
            Body::ToolResults(results) => {
                let updates = results.iter().map(tool_result_update).collect();
                emitter.spread(offset, gap, updates)?;
            }
        }
    }
    emitter.close_turn(emitter.last_t)?;

    Ok(Summary {
        rows: total,
        imported_rows: rows.len(),
        skipped,
        messages: emitter.seq,
        span_ms: emitter.last_t,
        output: options.output,
    })
}

#[derive(Debug)]
struct Row {
    at_ms: i64,
    session_id: Option<String>,
    model: Option<String>,
    body: Body,
}

#[derive(Debug)]
enum Body {
    Prompt(String),
    Assistant(Vec<Value>),
    ToolResults(Vec<Value>),
}

/// why: `isMeta` rows are context Claude Code injects for itself and
/// `isSidechain` rows are subagent transcripts; replaying either as the main
/// session's traffic would interleave text the user never saw in that
/// transcript (observed on a real log, 2026-09-25).
fn classify_row(line: &str) -> Result<Row, String> {
    let value: Value = serde_json::from_str(line).map_err(|_| "unparsable".to_string())?;
    let kind = value
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("untyped");
    if kind != "user" && kind != "assistant" {
        return Err(format!("row:{kind}"));
    }
    if value.get("isSidechain") == Some(&Value::Bool(true)) {
        return Err(format!("row:{kind}:sidechain"));
    }
    if value.get("isMeta") == Some(&Value::Bool(true)) {
        return Err(format!("row:{kind}:meta"));
    }
    let at_ms = value
        .get("timestamp")
        .and_then(Value::as_str)
        .and_then(|t| t.parse::<jiff::Timestamp>().ok())
        .map(jiff::Timestamp::as_millisecond)
        .ok_or_else(|| format!("row:{kind}:untimed"))?;
    let session_id = value
        .get("sessionId")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let model = value
        .pointer("/message/model")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let content = value
        .pointer("/message/content")
        .cloned()
        .unwrap_or(Value::Null);
    let body = match (kind, content) {
        ("assistant", Value::Array(blocks)) => Body::Assistant(blocks),
        ("assistant", Value::String(text)) => {
            Body::Assistant(vec![json!({"type": "text", "text": text})])
        }
        ("user", Value::String(text)) => Body::Prompt(text),
        ("user", Value::Array(blocks)) => {
            let results: Vec<Value> = blocks
                .iter()
                .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))
                .cloned()
                .collect();
            if results.is_empty() {
                let text: Vec<&str> = blocks
                    .iter()
                    .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                    .filter_map(|b| b.get("text").and_then(Value::as_str))
                    .collect();
                if text.is_empty() {
                    return Err("row:user:no-text".into());
                }
                Body::Prompt(text.join("\n"))
            } else {
                Body::ToolResults(results)
            }
        }
        _ => return Err(format!("row:{kind}:no-content")),
    };
    Ok(Row {
        at_ms,
        session_id,
        model,
        body,
    })
}

struct Emitter<'a> {
    writer: TapeWriter,
    redactor: &'a Redactor,
    seq: u64,
    client_id: u64,
    session_id: String,
    /// The client request id and tape seq of the prompt whose turn is open.
    open_turn: Option<(u64, u64)>,
    last_t: u64,
}

impl Emitter<'_> {
    fn handshake(&mut self) -> anyhow::Result<()> {
        let init_id = self.next_client_id();
        self.emit(0, Direction::ClientToAgent, &json!({"jsonrpc":"2.0","id":init_id,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}}), None)?;
        let init_seq = self.seq - 1;
        self.emit(0, Direction::AgentToClient, &json!({"jsonrpc":"2.0","id":init_id,"result":{"protocolVersion":1,"agentCapabilities":{},"agentInfo":{"name":"acp-cassette import","version":env!("CARGO_PKG_VERSION")}}}), Some(init_seq))?;
        let new_id = self.next_client_id();
        self.emit(0, Direction::ClientToAgent, &json!({"jsonrpc":"2.0","id":new_id,"method":"session/new","params":{"cwd":".","mcpServers":[]}}), None)?;
        let new_seq = self.seq - 1;
        self.emit(
            0,
            Direction::AgentToClient,
            &json!({"jsonrpc":"2.0","id":new_id,"result":{"sessionId":self.session_id}}),
            Some(new_seq),
        )?;
        Ok(())
    }

    fn prompt(&mut self, at: u64, text: &str) -> anyhow::Result<()> {
        self.close_turn(at)?;
        let id = self.next_client_id();
        self.emit(at, Direction::ClientToAgent, &json!({"jsonrpc":"2.0","id":id,"method":"session/prompt","params":{"sessionId":self.session_id,"prompt":[{"type":"text","text":text}]}}), None)?;
        self.open_turn = Some((id, self.seq - 1));
        Ok(())
    }

    fn close_turn(&mut self, at: u64) -> anyhow::Result<()> {
        if let Some((id, prompt_seq)) = self.open_turn.take() {
            self.emit(
                at,
                Direction::AgentToClient,
                &json!({"jsonrpc":"2.0","id":id,"result":{"stopReason":"end_turn"}}),
                Some(prompt_seq),
            )?;
        }
        Ok(())
    }

    /// A row's updates evenly across its gap to the next row, or across a
    /// synthetic tail when there is no next row.
    fn spread(&mut self, at: u64, gap: Option<u64>, updates: Vec<Value>) -> anyhow::Result<()> {
        if updates.is_empty() {
            return Ok(());
        }
        if self.open_turn.is_none() {
            self.prompt(at, "")?;
        }
        let n = u64::try_from(updates.len()).unwrap_or(u64::MAX);
        let window = match gap {
            Some(g) if g > 0 => g,
            _ => n * TRAILING_MS_PER_UPDATE,
        };
        for (i, update) in updates.into_iter().enumerate() {
            let i = u64::try_from(i).unwrap_or(u64::MAX);
            let t = at + (window * i) / n;
            self.emit(t, Direction::AgentToClient, &json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":self.session_id,"update":update}}), None)?;
        }
        Ok(())
    }

    fn assistant_updates(blocks: &[Value], skipped: &mut BTreeMap<String, usize>) -> Vec<Value> {
        let mut updates = Vec::new();
        for block in blocks {
            match block.get("type").and_then(Value::as_str) {
                Some("text") => {
                    for piece in chunks(
                        block
                            .get("text")
                            .and_then(Value::as_str)
                            .unwrap_or_default(),
                    ) {
                        updates.push(json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":piece}}));
                    }
                }
                Some("thinking") => {
                    for piece in chunks(
                        block
                            .get("thinking")
                            .and_then(Value::as_str)
                            .unwrap_or_default(),
                    ) {
                        updates.push(json!({"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":piece}}));
                    }
                }
                Some("tool_use") => {
                    let name = block.get("name").and_then(Value::as_str).unwrap_or("tool");
                    updates.push(json!({
                        "sessionUpdate":"tool_call",
                        "toolCallId": block.get("id").cloned().unwrap_or(Value::Null),
                        "title": name,
                        "kind": tool_kind(name),
                        "status":"pending",
                        "rawInput": block.get("input").cloned().unwrap_or(Value::Null),
                        "content": [],
                    }));
                }
                other => {
                    *skipped
                        .entry(format!("block:{}", other.unwrap_or("untyped")))
                        .or_default() += 1;
                }
            }
        }
        updates
    }

    fn emit(
        &mut self,
        at: u64,
        direction: Direction,
        payload: &Value,
        exchange: Option<u64>,
    ) -> anyhow::Result<()> {
        let at = at.max(self.last_t);
        let mut message = Message::classify(self.seq, at, direction, &payload.to_string());
        message.exchange = exchange;
        message.redacted_by = self.redactor.apply(&mut message.payload);
        self.writer.append(&message)?;
        self.seq += 1;
        self.last_t = at;
        Ok(())
    }

    fn next_client_id(&mut self) -> u64 {
        let id = self.client_id;
        self.client_id += 1;
        id
    }
}

fn tool_result_update(block: &Value) -> Value {
    let text = match block.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|i| i.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    };
    let failed = block.get("is_error") == Some(&Value::Bool(true));
    json!({
        "sessionUpdate":"tool_call_update",
        "toolCallId": block.get("tool_use_id").cloned().unwrap_or(Value::Null),
        "status": if failed { "failed" } else { "completed" },
        "content": [{"type":"content","content":{"type":"text","text":text}}],
        "rawOutput": block.get("content").cloned().unwrap_or(Value::Null),
    })
}

fn tool_kind(name: &str) -> &'static str {
    match name {
        "Read" | "Glob" | "Grep" | "LS" | "NotebookRead" => "read",
        "Edit" | "Write" | "MultiEdit" | "NotebookEdit" => "edit",
        "Bash" => "execute",
        "WebFetch" | "WebSearch" => "fetch",
        "Task" | "Agent" => "think",
        _ => "other",
    }
}

/// Word-boundary pieces of about `CHUNK_CHARS` characters; the whole text
/// as one piece when it is short.
fn chunks(text: &str) -> Vec<String> {
    let mut pieces = Vec::new();
    let mut current = String::new();
    for word in text.split_inclusive(char::is_whitespace) {
        if current.chars().count() >= CHUNK_CHARS && !current.is_empty() {
            pieces.push(std::mem::take(&mut current));
        }
        current.push_str(word);
    }
    if !current.is_empty() {
        pieces.push(current);
    }
    pieces
}

#[must_use]
pub fn output_name_for(source: &Path) -> PathBuf {
    let stem = source
        .file_stem()
        .map_or_else(|| "tape".into(), |s| s.to_string_lossy().into_owned());
    PathBuf::from(format!("{stem}.tape.jsonl"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunks_cut_at_words_and_reassemble() {
        let text = "one two three four five six seven eight nine ten eleven twelve thirteen";
        let pieces = chunks(text);
        assert!(pieces.len() >= 2, "{pieces:?}");
        assert_eq!(pieces.concat(), text);
        assert!(
            pieces
                .iter()
                .all(|p| p.ends_with(' ') || *p == *pieces.last().unwrap())
        );
        assert_eq!(chunks("short"), vec!["short".to_string()]);
        assert_eq!(chunks(""), Vec::<String>::new());
    }

    #[test]
    fn rows_are_classified_or_named_when_skipped() {
        assert_eq!(classify_row("not json").unwrap_err(), "unparsable");
        assert_eq!(
            classify_row(r#"{"type":"attachment"}"#).unwrap_err(),
            "row:attachment"
        );
        assert_eq!(
            classify_row(r#"{"type":"user","isMeta":true,"timestamp":"2026-09-06T05:32:04.813Z","message":{"content":"x"}}"#).unwrap_err(),
            "row:user:meta"
        );
        assert_eq!(
            classify_row(r#"{"type":"user","message":{"content":"x"}}"#).unwrap_err(),
            "row:user:untimed"
        );
        let row = classify_row(r#"{"type":"user","timestamp":"2026-09-06T05:32:04.813Z","sessionId":"s","message":{"role":"user","content":"hello"}}"#).unwrap();
        assert!(matches!(row.body, Body::Prompt(ref t) if t == "hello"));
        assert_eq!(row.session_id.as_deref(), Some("s"));
    }

    #[test]
    fn tool_kinds_follow_claude_code_names() {
        assert_eq!(tool_kind("Bash"), "execute");
        assert_eq!(tool_kind("Read"), "read");
        assert_eq!(tool_kind("Frobnicate"), "other");
    }
}
