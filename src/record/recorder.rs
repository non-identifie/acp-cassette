use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Instant;

use serde_json::{Map, Value};

use crate::redact::Redactor;
use crate::tape::{
    Agent, Chunking, Direction, FORMAT_VERSION, Fidelity, Header, Kind, Message, Permissions,
    ProtocolVersion, Redaction, TapeError, TapeWriter,
};

/// Classifies wire lines into tape messages and writes them. Lines are
/// buffered until the agent's `initialize` response fixes `protocol_version`,
/// since that is a header field and the header is line 1; after that every
/// message is appended and flushed as it arrives.
pub struct Recorder {
    output: PathBuf,
    command: Vec<String>,
    redactor: Redactor,
    start: Instant,
    seq: u64,
    writer: Option<TapeWriter>,
    pending: Vec<Message>,
    open_requests: HashMap<(Direction, String), u64>,
    init_request_id: Option<Value>,
    requested_version: Option<ProtocolVersion>,
    negotiated: Option<(ProtocolVersion, Option<Value>)>,
    not_jsonrpc: usize,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Summary {
    pub messages: u64,
    pub not_jsonrpc: usize,
    pub written: bool,
}

impl Recorder {
    #[must_use]
    pub fn new(output: PathBuf, command: Vec<String>, redactor: Redactor) -> Self {
        Self {
            output,
            command,
            redactor,
            start: Instant::now(),
            seq: 0,
            writer: None,
            pending: Vec::new(),
            open_requests: HashMap::new(),
            init_request_id: None,
            requested_version: None,
            negotiated: None,
            not_jsonrpc: 0,
        }
    }

    pub fn on_line(&mut self, direction: Direction, line: &str) -> Result<(), TapeError> {
        let offset = u64::try_from(self.start.elapsed().as_millis()).unwrap_or(u64::MAX);
        let text = line.trim_end_matches(['\n', '\r']);
        if text.trim().is_empty() {
            return Ok(());
        }
        let mut message = Message::classify(self.seq, offset, direction, text);
        self.seq += 1;
        if matches!(message.kind, Kind::Raw | Kind::Unclassified) {
            self.not_jsonrpc += 1;
        }
        self.pair_exchange(&mut message);
        self.watch_initialize(&message);
        message.redacted_by = self.redactor.apply(&mut message.payload);

        if self.writer.is_none()
            && let Some((version, info)) = self.negotiated.take()
        {
            self.open_tape(version, info)?;
        }
        if let Some(writer) = self.writer.as_mut() {
            writer.append(&message)
        } else {
            self.pending.push(message);
            Ok(())
        }
    }

    /// Persist whatever is still buffered. Called on every exit path.
    pub fn finalize(&mut self) -> Result<Summary, TapeError> {
        if self.writer.is_none() && !self.pending.is_empty() {
            // why: a session cut off before the agent answered `initialize`
            // has no negotiated version; the client's request is the only
            // version on the wire, and a tape is worth more than no tape.
            if let Some(version) = self.requested_version {
                self.open_tape(version, None)?;
            }
        }
        Ok(Summary {
            messages: self.seq,
            not_jsonrpc: self.not_jsonrpc,
            written: self.writer.is_some(),
        })
    }

    #[must_use]
    pub fn output(&self) -> &PathBuf {
        &self.output
    }

    fn open_tape(
        &mut self,
        version: ProtocolVersion,
        info: Option<Value>,
    ) -> Result<(), TapeError> {
        let header = Header {
            format_version: FORMAT_VERSION,
            recorded_at: jiff::Timestamp::now()
                .strftime("%Y-%m-%dT%H:%M:%SZ")
                .to_string(),
            protocol_version: version,
            agent: Agent {
                command: self.command.clone(),
                info,
            },
            import: None,
            fidelity: Fidelity {
                chunking: Chunking::Recorded,
                permissions: Permissions::Recorded,
            },
            redaction: Redaction {
                rules: self.redactor.rule_ids(),
            },
            extra: Map::new(),
        };
        let mut writer = TapeWriter::create(&self.output, &header)?;
        for message in self.pending.drain(..) {
            writer.append(&message)?;
        }
        self.writer = Some(writer);
        Ok(())
    }

    fn pair_exchange(&mut self, message: &mut Message) {
        let Some(id) = message.msg_id.as_ref().map(Value::to_string) else {
            return;
        };
        match message.kind {
            Kind::Request => {
                self.open_requests
                    .insert((message.direction, id), message.seq);
            }
            Kind::Response => {
                message.exchange = self
                    .open_requests
                    .remove(&(message.direction.reverse(), id));
            }
            _ => {}
        }
    }

    fn watch_initialize(&mut self, message: &Message) {
        if message.is(Direction::ClientToAgent, Kind::Request)
            && message.method.as_deref() == Some("initialize")
        {
            self.init_request_id.clone_from(&message.msg_id);
            self.requested_version = message
                .params()
                .and_then(|p| p.get("protocolVersion"))
                .and_then(|v| serde_json::from_value(v.clone()).ok());
        } else if message.is(Direction::AgentToClient, Kind::Response)
            && self.init_request_id.is_some()
            && message.msg_id == self.init_request_id
            && let Some(result) = message.result()
            && let Some(version) = result
                .get("protocolVersion")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
        {
            self.negotiated = Some((version, result.get("agentInfo").cloned()));
            self.init_request_id = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tape::Tape;

    fn recorder(dir: &std::path::Path) -> Recorder {
        Recorder::new(dir.join("t.jsonl"), vec!["fake".into()], Redactor::none())
    }

    #[test]
    fn header_lands_once_initialize_is_answered_and_pairs_exchanges() {
        let dir = tempfile::tempdir().unwrap();
        let mut rec = recorder(dir.path());
        rec.on_line(
            Direction::ClientToAgent,
            r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":1}}"#,
        )
        .unwrap();
        assert!(!rec.output().exists(), "no header before the answer");
        rec.on_line(
            Direction::AgentToClient,
            r#"{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":1,"agentInfo":{"name":"fake"}}}"#,
        )
        .unwrap();
        rec.on_line(
            Direction::AgentToClient,
            r#"{"jsonrpc":"2.0","id":0,"method":"session/request_permission","params":{}}"#,
        )
        .unwrap();
        rec.on_line(
            Direction::ClientToAgent,
            r#"{"jsonrpc":"2.0","id":0,"result":{}}"#,
        )
        .unwrap();
        let summary = rec.finalize().unwrap();
        assert_eq!(summary.messages, 4);
        assert!(summary.written);

        let tape = Tape::load(rec.output()).unwrap();
        assert_eq!(tape.header.protocol_version, ProtocolVersion::V1);
        assert_eq!(
            tape.header.agent.info,
            Some(serde_json::json!({"name":"fake"}))
        );
        assert_eq!(tape.messages[1].exchange, Some(0));
        assert_eq!(
            tape.messages[3].exchange,
            Some(2),
            "agent ids and client ids are separate spaces"
        );
        assert!(
            tape.messages
                .iter()
                .all(|m| m.seq == tape.messages.iter().position(|x| x == m).unwrap() as u64)
        );
    }

    #[test]
    fn cut_off_before_the_answer_writes_the_requested_version() {
        let dir = tempfile::tempdir().unwrap();
        let mut rec = recorder(dir.path());
        rec.on_line(
            Direction::ClientToAgent,
            r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":1}}"#,
        )
        .unwrap();
        let summary = rec.finalize().unwrap();
        assert!(summary.written);
        assert_eq!(Tape::load(rec.output()).unwrap().messages.len(), 1);
    }

    #[test]
    fn nothing_on_the_wire_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let mut rec = recorder(dir.path());
        rec.on_line(Direction::ClientToAgent, "\n").unwrap();
        let summary = rec.finalize().unwrap();
        assert!(!summary.written);
        assert!(!rec.output().exists());
    }
}
