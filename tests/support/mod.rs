//! Test support: a minimal ACP client over a child's stdio, plus the paths
//! of the binaries under test. Every test binary includes this module, so
//! helpers unused by one of them are expected.
#![allow(dead_code)]

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

pub const RECV_TIMEOUT: Duration = Duration::from_secs(30);

pub fn acp_cassette() -> Command {
    Command::new(env!("CARGO_BIN_EXE_acp-cassette"))
}

#[cfg(feature = "fake-agent")]
pub fn fake_agent_path() -> &'static str {
    env!("CARGO_BIN_EXE_acp-fake-agent")
}

pub fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

/// The client side of an ACP stdio connection to a spawned process.
pub struct Client {
    child: Child,
    stdin: Option<ChildStdin>,
    rx: Receiver<String>,
    next_id: i64,
    /// Every line the agent side sent, in order, as received.
    pub received: Vec<Value>,
}

impl Client {
    pub fn spawn(mut command: Command) -> Self {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn");
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().expect("stdout");
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            stdin,
            rx,
            next_id: 0,
            received: Vec::new(),
        }
    }

    pub fn send(&mut self, value: &Value) {
        let stdin = self.stdin.as_mut().expect("stdin still open");
        writeln!(stdin, "{value}").expect("write");
        stdin.flush().expect("flush");
    }

    pub fn request(&mut self, method: &str, params: &Value) -> i64 {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}));
        id
    }

    pub fn notify(&mut self, method: &str, params: &Value) {
        self.send(&json!({"jsonrpc":"2.0","method":method,"params":params}));
    }

    /// Next agent→client line, or `None` on timeout / EOF.
    pub fn recv(&mut self, timeout: Duration) -> Option<Value> {
        match self.rx.recv_timeout(timeout) {
            Ok(line) => {
                let value = serde_json::from_str(&line).unwrap_or(Value::String(line));
                self.received.push(value.clone());
                Some(value)
            }
            Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => None,
        }
    }

    /// Read until the response to `id` arrives, answering any permission
    /// request on the way with `answer`, and return the response.
    pub fn await_response(&mut self, id: i64, answer: PermissionAnswer) -> Value {
        let deadline = Instant::now() + RECV_TIMEOUT;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let msg = self.recv(remaining).unwrap_or_else(|| {
                panic!(
                    "no response to request {id} before timeout; received so far: {:#?}",
                    self.received
                )
            });
            if msg.get("method").and_then(Value::as_str) == Some("session/request_permission") {
                let answer = answer.reply_to(&msg);
                self.send(&answer);
                continue;
            }
            if msg.get("method").is_none() && msg.get("id").and_then(Value::as_i64) == Some(id) {
                return msg;
            }
        }
    }

    pub fn initialize(&mut self, protocol_version: u16) -> Value {
        let id = self.request(
            "initialize",
            &json!({"protocolVersion": protocol_version, "clientCapabilities": {"fs": {"readTextFile": false, "writeTextFile": false}, "terminal": false}}),
        );
        self.await_response(id, PermissionAnswer::AllowOnce)
    }

    pub fn new_session(&mut self, cwd: &str) -> String {
        let id = self.request("session/new", &json!({"cwd": cwd, "mcpServers": []}));
        let response = self.await_response(id, PermissionAnswer::AllowOnce);
        response["result"]["sessionId"]
            .as_str()
            .unwrap_or_else(|| panic!("session/new response without sessionId: {response}"))
            .to_owned()
    }

    pub fn prompt(&mut self, session_id: &str, text: &str, answer: PermissionAnswer) -> Value {
        let id = self.request(
            "session/prompt",
            &json!({"sessionId": session_id, "prompt": [{"type": "text", "text": text}]}),
        );
        self.await_response(id, answer)
    }

    /// The `session/update` notifications received so far, in order.
    pub fn updates(&self) -> Vec<&Value> {
        self.received
            .iter()
            .filter(|m| m.get("method").and_then(Value::as_str) == Some("session/update"))
            .collect()
    }

    pub fn close_stdin(&mut self) {
        self.stdin.take();
    }

    pub fn wait(mut self) -> ExitStatus {
        self.close_stdin();
        self.child.wait().expect("wait")
    }

    pub fn kill(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Debug, Clone, Copy)]
pub enum PermissionAnswer {
    AllowOnce,
    Reject,
}

impl PermissionAnswer {
    pub fn reply_to(self, request: &Value) -> Value {
        let wanted = match self {
            Self::AllowOnce => "allow_once",
            Self::Reject => "reject_once",
        };
        let options = request["params"]["options"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let option = options
            .iter()
            .find(|o| o["kind"] == wanted)
            .or_else(|| options.first())
            .cloned()
            .unwrap_or(json!({"optionId": "allow-once"}));
        json!({"jsonrpc":"2.0","id":request["id"],"result":{"outcome":{"outcome":"selected","optionId":option["optionId"]}}})
    }
}

/// Drive one whole session: initialize, new session, one prompt. Returns the
/// session id and the prompt response; everything received is in `received`.
pub fn drive_session(
    client: &mut Client,
    prompt: &str,
    answer: PermissionAnswer,
) -> (String, Value) {
    client.initialize(1);
    let session_id = client.new_session("/tmp");
    let response = client.prompt(&session_id, prompt, answer);
    (session_id, response)
}
