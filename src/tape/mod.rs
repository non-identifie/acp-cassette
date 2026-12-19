//! The tape: one header line, then one line per message observed on the wire.
//!
//! The model is a port of mcp-cassette's cassette — field names included — with
//! two additions ACP needs: `direction`, because the interesting traffic runs
//! agent→client, and the fidelity block, so an imported tape cannot satisfy a
//! test that needs real chunk cadence. Payloads are held semi-opaquely: parsed
//! enough to route and redact, never re-encoded through a typed ACP model.

mod io;

pub use agent_client_protocol::schema::ProtocolVersion;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub use io::{Tape, TapeError, TapeWriter};

/// On-disk format version. Bumped only on a breaking change to the shape below.
pub const FORMAT_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Header {
    pub format_version: u32,
    /// RFC 3339 wall-clock time the recording started; provenance only.
    pub recorded_at: String,
    /// The version the agent answered at `initialize`. `play` refuses a client
    /// that negotiates any other.
    pub protocol_version: ProtocolVersion,
    pub agent: Agent,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub import: Option<Import>,
    pub fidelity: Fidelity,
    pub redaction: Redaction,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Where the recorded traffic came from.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Agent {
    /// The wrapped agent's argv; empty for an imported tape.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub command: Vec<String>,
    /// The `agentInfo` object from the `initialize` result, verbatim.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub info: Option<Value>,
}

/// Present only on a tape produced by `import`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Import {
    pub importer: String,
    pub source: String,
}

/// What the tape actually contains. A consumer needing more than it has must
/// fail: an absent reading fails, it never passes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fidelity {
    pub chunking: Chunking,
    pub permissions: Permissions,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum Chunking {
    /// Every `session/update` is on the tape at the instant it crossed the wire.
    Recorded,
    /// Whole messages were split and spread across a measured gap.
    Synthesized,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum Permissions {
    /// `session/request_permission` round trips are on the tape as they happened.
    Recorded,
    /// The source had no permission round trip to record.
    Absent,
}

/// What scrubbed the tape: the rule ids that were armed. Which ones fired is
/// on each message, in `redacted_by`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Redaction {
    pub rules: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    /// Ordinal on the wire, dense from 0.
    pub seq: u64,
    /// Milliseconds from recorder start on a monotonic clock. Only the gap
    /// between two messages matters, and a wall clock can go backwards.
    pub t_offset_ms: u64,
    pub direction: Direction,
    pub kind: Kind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub msg_id: Option<Value>,
    pub payload: Payload,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub redacted_by: Vec<String>,
    /// On a response, the `seq` of the request it answers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exchange: Option<u64>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    ClientToAgent,
    AgentToClient,
}

impl Direction {
    #[must_use]
    pub fn reverse(self) -> Self {
        match self {
            Self::ClientToAgent => Self::AgentToClient,
            Self::AgentToClient => Self::ClientToAgent,
        }
    }
}

/// JSON-RPC shape, read from two booleans: is `method` present, is `id` present.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Request,
    Response,
    Notification,
    /// A JSON object carrying neither `method` nor `id`; kept decoded so
    /// redaction still has keys to work with.
    Unclassified,
    /// Not a JSON object at all; the line is kept as text.
    Raw,
}

/// The message as it crossed the wire. Decoded when it was a JSON object,
/// otherwise the raw line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Payload {
    Json(Map<String, Value>),
    Raw(String),
}

impl Payload {
    #[must_use]
    pub fn as_object(&self) -> Option<&Map<String, Value>> {
        match self {
            Self::Json(map) => Some(map),
            Self::Raw(_) => None,
        }
    }

    /// The wire bytes to emit, newline excluded.
    #[must_use]
    pub fn to_wire(&self) -> String {
        match self {
            Self::Json(map) => serde_json::to_string(map).unwrap_or_default(),
            Self::Raw(text) => text.clone(),
        }
    }
}

impl Message {
    /// Classify one decoded wire line. `exchange` is the caller's to pair.
    #[must_use]
    pub fn classify(seq: u64, t_offset_ms: u64, direction: Direction, line: &str) -> Self {
        let (kind, method, msg_id, payload) = match serde_json::from_str::<Value>(line) {
            Ok(Value::Object(map)) => {
                let method = map.get("method").and_then(Value::as_str).map(str::to_owned);
                let msg_id = map.get("id").cloned();
                let kind = match (method.is_some(), msg_id.is_some()) {
                    (true, true) => Kind::Request,
                    (true, false) => Kind::Notification,
                    (false, true) => Kind::Response,
                    (false, false) => Kind::Unclassified,
                };
                (kind, method, msg_id, Payload::Json(map))
            }
            _ => (Kind::Raw, None, None, Payload::Raw(line.to_owned())),
        };
        Self {
            seq,
            t_offset_ms,
            direction,
            kind,
            method,
            msg_id,
            payload,
            redacted_by: Vec::new(),
            exchange: None,
            extra: Map::new(),
        }
    }

    #[must_use]
    pub fn is(&self, direction: Direction, kind: Kind) -> bool {
        self.direction == direction && self.kind == kind
    }

    #[must_use]
    pub fn params(&self) -> Option<&Value> {
        self.payload.as_object()?.get("params")
    }

    #[must_use]
    pub fn result(&self) -> Option<&Value> {
        self.payload.as_object()?.get("result")
    }
}

impl Header {
    /// `play`'s refusal: a tape recorded at one version replayed to a client
    /// expecting another produces a plausible-looking wrong result, which is
    /// worse than an error.
    pub fn check_protocol_version(&self, negotiated: ProtocolVersion) -> Result<(), TapeError> {
        if self.protocol_version == negotiated {
            Ok(())
        } else {
            Err(TapeError::ProtocolVersionMismatch {
                recorded: self.protocol_version,
                negotiated,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_by_jsonrpc_shape() {
        let req = Message::classify(0, 0, Direction::ClientToAgent, r#"{"id":1,"method":"m"}"#);
        assert_eq!(req.kind, Kind::Request);
        assert_eq!(req.method.as_deref(), Some("m"));
        assert_eq!(req.msg_id, Some(Value::from(1)));

        let notif = Message::classify(1, 0, Direction::AgentToClient, r#"{"method":"n"}"#);
        assert_eq!(notif.kind, Kind::Notification);

        let resp = Message::classify(2, 0, Direction::AgentToClient, r#"{"id":"a","result":{}}"#);
        assert_eq!(resp.kind, Kind::Response);
        assert_eq!(resp.msg_id, Some(Value::from("a")));

        let unclassified = Message::classify(3, 0, Direction::AgentToClient, r#"{"x":1}"#);
        assert_eq!(unclassified.kind, Kind::Unclassified);

        let raw = Message::classify(4, 0, Direction::AgentToClient, "not json");
        assert_eq!(raw.kind, Kind::Raw);
        assert_eq!(raw.payload, Payload::Raw("not json".into()));
    }

    #[test]
    fn protocol_version_mismatch_is_a_typed_error_naming_both() {
        let header = sample_header(ProtocolVersion::V1);
        let err = header
            .check_protocol_version(ProtocolVersion::V0)
            .expect_err("a mismatch must refuse");
        assert!(matches!(
            err,
            TapeError::ProtocolVersionMismatch { recorded, negotiated }
                if recorded == ProtocolVersion::V1 && negotiated == ProtocolVersion::V0
        ));
        let text = err.to_string();
        assert!(text.contains("recorded at protocol version 1"), "{text}");
        assert!(text.contains("negotiated 0"), "{text}");
        assert!(header.check_protocol_version(ProtocolVersion::V1).is_ok());
    }

    pub(crate) fn sample_header(protocol_version: ProtocolVersion) -> Header {
        Header {
            format_version: FORMAT_VERSION,
            recorded_at: "2026-09-25T17:00:00Z".into(),
            protocol_version,
            agent: Agent {
                command: vec!["fake-agent".into()],
                info: None,
            },
            import: None,
            fidelity: Fidelity {
                chunking: Chunking::Recorded,
                permissions: Permissions::Recorded,
            },
            redaction: Redaction::default(),
            extra: Map::new(),
        }
    }
}
