//! A deterministic ACP agent over stdio for the tests: answers `initialize`,
//! `session/new` and `session/prompt`, streams a few `session/update` chunks
//! with a small gap between them, raises one `session/request_permission`
//! and blocks on its answer, then ends the turn. Everything it emits is
//! fixed, so a wrapped run and an unwrapped run produce identical bytes.
//!
//! Knobs, all via environment: `FAKE_AGENT_GAP_MS` (gap between chunks,
//! default 5), `FAKE_AGENT_CRASH=1` (exit 3 after the first chunk),
//! `FAKE_AGENT_SLOW_INIT_MS` (sleep before answering `initialize`).

use std::io::{BufRead, Write};
use std::time::Duration;

use serde_json::{Value, json};

fn main() {
    let gap = Duration::from_millis(env_u64("FAKE_AGENT_GAP_MS", 5));
    let crash = std::env::var_os("FAKE_AGENT_CRASH").is_some();
    let slow_init = Duration::from_millis(env_u64("FAKE_AGENT_SLOW_INIT_MS", 0));

    let stdin = std::io::stdin();
    let mut lines = stdin.lock().lines();
    while let Some(Ok(line)) = lines.next() {
        let Ok(msg) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let method = msg.get("method").and_then(Value::as_str);
        let id = msg.get("id").cloned();
        match (method, id) {
            (Some("initialize"), Some(id)) => {
                std::thread::sleep(slow_init);
                let requested = msg["params"]["protocolVersion"].clone();
                send(&json!({"jsonrpc":"2.0","id":id,"result":{
                    "protocolVersion": requested,
                    "agentCapabilities": {"loadSession": false},
                    "agentInfo": {"name":"acp-fake-agent","version":"0.1.0"},
                    "authMethods": []
                }}));
                send(&json!({"jsonrpc":"2.0","method":"_fake/hello","params":{
                    "account": {"email":"someone@example.org","organization":"someone@example.org's Organization"},
                    "apiKey":"sk-fake-000",
                    "fake_secret_sauce":"do not tape me",
                    "knob": {"depth":[1,2,{"deeper":null}]}
                }}));
            }
            (Some("session/new"), Some(id)) => {
                send(&json!({"jsonrpc":"2.0","id":id,"result":{"sessionId":"fake-session-1"}}));
            }
            (Some("session/prompt"), Some(id)) => {
                let sid = msg["params"]["sessionId"].clone();
                chunk(&sid, "Hel");
                std::thread::sleep(gap);
                if crash {
                    std::process::exit(3);
                }
                chunk(&sid, "lo");
                std::thread::sleep(gap);
                send(
                    &json!({"jsonrpc":"2.0","id":0,"method":"session/request_permission","params":{
                        "sessionId": sid,
                        "toolCall": {"toolCallId":"call-1","title":"touch x","kind":"execute","status":"pending"},
                        "options": [
                            {"optionId":"allow-once","name":"Yes","kind":"allow_once"},
                            {"optionId":"reject","name":"No","kind":"reject_once"}
                        ]
                    }}),
                );
                let outcome = wait_for_response(&mut lines, 0);
                let picked = outcome["result"]["outcome"]["optionId"]
                    .as_str()
                    .unwrap_or("none")
                    .to_owned();
                std::thread::sleep(gap);
                chunk(&sid, &format!(" world ({picked})"));
                send(&json!({"jsonrpc":"2.0","id":id,"result":{"stopReason":"end_turn"}}));
            }
            (Some(_), Some(id)) => {
                send(
                    &json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Method not found"}}),
                );
            }
            _ => {}
        }
    }
}

fn wait_for_response(lines: &mut impl Iterator<Item = std::io::Result<String>>, id: i64) -> Value {
    for line in lines.by_ref().map_while(Result::ok) {
        if let Ok(msg) = serde_json::from_str::<Value>(&line)
            && msg.get("method").is_none()
            && msg.get("id").and_then(Value::as_i64) == Some(id)
        {
            return msg;
        }
    }
    std::process::exit(2);
}

fn chunk(session_id: &Value, text: &str) {
    send(&json!({"jsonrpc":"2.0","method":"session/update","params":{
        "sessionId": session_id,
        "update": {"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":text}}
    }}));
}

fn send(value: &Value) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{value}");
    let _ = out.flush();
}

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}
