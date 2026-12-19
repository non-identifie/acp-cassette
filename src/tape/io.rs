use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::{FORMAT_VERSION, Header, Message, ProtocolVersion};

#[derive(Debug, thiserror::Error)]
pub enum TapeError {
    #[error("{path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("{path}: empty file; a tape starts with a header line")]
    Empty { path: PathBuf },
    #[error("{path}:1: not a tape header: {source}")]
    Header {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
    #[error("{path}:1: header has no fidelity block; a tape states its chunking and permissions")]
    MissingFidelity { path: PathBuf },
    #[error("{path}:1: format_version {found} is newer than the supported {supported}")]
    UnsupportedFormatVersion {
        path: PathBuf,
        found: u64,
        supported: u32,
    },
    #[error("{path}:{line}: not a tape message: {source}")]
    Message {
        path: PathBuf,
        line: usize,
        #[source]
        source: serde_json::Error,
    },
    #[error("tape recorded at protocol version {recorded}, client negotiated {negotiated}")]
    ProtocolVersionMismatch {
        recorded: ProtocolVersion,
        negotiated: ProtocolVersion,
    },
}

/// A loaded tape. `truncated_tail` is set when the file ended in a partial
/// line that could not be parsed: the recorder was cut off mid-write, and
/// everything before it is intact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tape {
    pub header: Header,
    pub messages: Vec<Message>,
    pub truncated_tail: bool,
}

impl Tape {
    pub fn load(path: impl AsRef<Path>) -> Result<Self, TapeError> {
        let path = path.as_ref();
        let io = |source| TapeError::Io {
            path: path.to_path_buf(),
            source,
        };
        let mut reader = BufReader::new(File::open(path).map_err(io)?);
        let mut first = String::new();
        if reader.read_line(&mut first).map_err(io)? == 0 {
            return Err(TapeError::Empty {
                path: path.to_path_buf(),
            });
        }
        let header = parse_header(path, first.trim_end_matches(['\n', '\r']))?;

        let mut messages = Vec::new();
        let mut truncated_tail = false;
        let mut line_no = 1;
        let mut buf = String::new();
        loop {
            buf.clear();
            let read = reader.read_line(&mut buf).map_err(io)?;
            if read == 0 {
                break;
            }
            line_no += 1;
            let terminated = buf.ends_with('\n');
            let text = buf.trim_end_matches(['\n', '\r']);
            if text.is_empty() {
                continue;
            }
            match serde_json::from_str::<Message>(text) {
                Ok(message) => messages.push(message),
                // why: the writer emits each message as one write of `line\n`,
                // so a parse failure on an unterminated final line is a
                // recorder killed mid-write, not a corrupt tape. A terminated
                // line that fails to parse is corrupt and stays an error.
                Err(_) if !terminated => {
                    truncated_tail = true;
                    break;
                }
                Err(source) => {
                    return Err(TapeError::Message {
                        path: path.to_path_buf(),
                        line: line_no,
                        source,
                    });
                }
            }
        }
        Ok(Self {
            header,
            messages,
            truncated_tail,
        })
    }

    /// The canonical text of the tape: what `TapeWriter` would have written.
    #[must_use]
    pub fn to_jsonl(&self) -> String {
        let mut out = serde_json::to_string(&self.header).unwrap_or_default();
        out.push('\n');
        for message in &self.messages {
            out.push_str(&serde_json::to_string(message).unwrap_or_default());
            out.push('\n');
        }
        out
    }

    pub fn save(&self, path: impl AsRef<Path>) -> Result<(), TapeError> {
        let path = path.as_ref();
        std::fs::write(path, self.to_jsonl()).map_err(|source| TapeError::Io {
            path: path.to_path_buf(),
            source,
        })
    }
}

fn parse_header(path: &Path, text: &str) -> Result<Header, TapeError> {
    let raw: Value = serde_json::from_str(text).map_err(|source| TapeError::Header {
        path: path.to_path_buf(),
        source,
    })?;
    if let Some(found) = raw.get("format_version").and_then(Value::as_u64)
        && found > u64::from(FORMAT_VERSION)
    {
        return Err(TapeError::UnsupportedFormatVersion {
            path: path.to_path_buf(),
            found,
            supported: FORMAT_VERSION,
        });
    }
    if raw.get("fidelity").is_none() {
        return Err(TapeError::MissingFidelity {
            path: path.to_path_buf(),
        });
    }
    serde_json::from_value(raw).map_err(|source| TapeError::Header {
        path: path.to_path_buf(),
        source,
    })
}

/// Append-only writer: the header once, then one flushed line per message, so
/// a recorder killed at any point leaves a tape that still loads.
pub struct TapeWriter {
    path: PathBuf,
    out: BufWriter<File>,
}

impl TapeWriter {
    pub fn create(path: impl AsRef<Path>, header: &Header) -> Result<Self, TapeError> {
        let path = path.as_ref().to_path_buf();
        let io = |source| TapeError::Io {
            path: path.clone(),
            source,
        };
        let file = File::create(&path).map_err(io)?;
        let mut writer = Self {
            path: path.clone(),
            out: BufWriter::new(file),
        };
        writer.write_line(&serde_json::to_string(header).unwrap_or_default())?;
        Ok(writer)
    }

    pub fn append(&mut self, message: &Message) -> Result<(), TapeError> {
        self.write_line(&serde_json::to_string(message).unwrap_or_default())
    }

    fn write_line(&mut self, line: &str) -> Result<(), TapeError> {
        let io = |source| TapeError::Io {
            path: self.path.clone(),
            source,
        };
        self.out.write_all(line.as_bytes()).map_err(io)?;
        self.out.write_all(b"\n").map_err(io)?;
        self.out.flush().map_err(io)
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::sample_header;
    use super::super::{Direction, Message};
    use super::*;

    fn write_tape(dir: &Path, messages: &[Message]) -> PathBuf {
        let path = dir.join("tape.jsonl");
        let mut writer = TapeWriter::create(&path, &sample_header(ProtocolVersion::V1)).unwrap();
        for m in messages {
            writer.append(m).unwrap();
        }
        path
    }

    #[test]
    fn loads_what_the_writer_wrote_byte_for_byte() {
        let dir = tempfile::tempdir().unwrap();
        let messages = vec![
            Message::classify(
                0,
                0,
                Direction::ClientToAgent,
                r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":1}}"#,
            ),
            Message::classify(
                1,
                12,
                Direction::AgentToClient,
                r#"{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":1}}"#,
            ),
        ];
        let path = write_tape(dir.path(), &messages);
        let tape = Tape::load(&path).unwrap();
        assert_eq!(tape.messages, messages);
        assert!(!tape.truncated_tail);
        assert_eq!(tape.to_jsonl(), std::fs::read_to_string(&path).unwrap());
    }

    #[test]
    fn truncated_final_line_is_tolerated_and_reported() {
        let dir = tempfile::tempdir().unwrap();
        let messages = vec![Message::classify(
            0,
            0,
            Direction::ClientToAgent,
            r#"{"id":0,"method":"m"}"#,
        )];
        let path = write_tape(dir.path(), &messages);
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all(br#"{"seq":1,"t_offset_ms":5,"direction":"agent_to"#)
            .unwrap();
        let tape = Tape::load(&path).unwrap();
        assert_eq!(tape.messages.len(), 1);
        assert!(tape.truncated_tail);
    }

    #[test]
    fn terminated_garbage_line_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_tape(dir.path(), &[]);
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all(b"{\"seq\":\"nope\"}\n").unwrap();
        let err = Tape::load(&path).unwrap_err();
        assert!(matches!(err, TapeError::Message { line: 2, .. }), "{err}");
    }

    #[test]
    fn missing_fidelity_is_rejected_at_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tape.jsonl");
        let mut header = serde_json::to_value(sample_header(ProtocolVersion::V1)).unwrap();
        header.as_object_mut().unwrap().remove("fidelity");
        std::fs::write(&path, format!("{header}\n")).unwrap();
        let err = Tape::load(&path).unwrap_err();
        assert!(matches!(err, TapeError::MissingFidelity { .. }), "{err}");
    }

    #[test]
    fn unknown_fidelity_value_is_rejected_at_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tape.jsonl");
        let mut header = serde_json::to_value(sample_header(ProtocolVersion::V1)).unwrap();
        header["fidelity"]["chunking"] = Value::from("probably");
        std::fs::write(&path, format!("{header}\n")).unwrap();
        let err = Tape::load(&path).unwrap_err();
        assert!(matches!(err, TapeError::Header { .. }), "{err}");
    }

    #[test]
    fn newer_format_version_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tape.jsonl");
        let mut header = serde_json::to_value(sample_header(ProtocolVersion::V1)).unwrap();
        header["format_version"] = Value::from(FORMAT_VERSION + 1);
        std::fs::write(&path, format!("{header}\n")).unwrap();
        let err = Tape::load(&path).unwrap_err();
        assert!(
            matches!(err, TapeError::UnsupportedFormatVersion { .. }),
            "{err}"
        );
    }

    #[test]
    fn empty_file_is_not_a_tape() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tape.jsonl");
        std::fs::write(&path, "").unwrap();
        assert!(matches!(
            Tape::load(&path).unwrap_err(),
            TapeError::Empty { .. }
        ));
    }
}
