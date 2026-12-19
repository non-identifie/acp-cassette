mod support;

use std::process::Command;
use std::time::Duration;

use acp_cassette::tape::{Direction, Kind, Payload, Tape};
use serde_json::Value;
use support::{Client, PermissionAnswer, acp_cassette, drive_session, fake_agent_path};

fn record_command(tape: &std::path::Path, extra: &[&str]) -> Command {
    let mut cmd = acp_cassette();
    cmd.arg("record").arg("-o").arg(tape);
    cmd.args(extra);
    cmd.arg("--").arg(fake_agent_path());
    cmd
}

fn strip_timing(received: &[Value]) -> Vec<Value> {
    received.to_vec()
}

#[test]
fn a_wrapped_session_is_byte_identical_to_an_unwrapped_one() {
    let dir = tempfile::tempdir().unwrap();
    let tape_path = dir.path().join("tape.jsonl");

    let mut direct = Client::spawn(Command::new(fake_agent_path()));
    let (_, direct_response) = drive_session(&mut direct, "hi", PermissionAnswer::AllowOnce);
    let direct_received = strip_timing(&direct.received);
    assert!(direct.wait().success());

    let mut wrapped = Client::spawn(record_command(&tape_path, &[]));
    let (session_id, wrapped_response) =
        drive_session(&mut wrapped, "hi", PermissionAnswer::AllowOnce);
    let wrapped_received = strip_timing(&wrapped.received);
    let status = wrapped.wait();
    assert!(
        status.success(),
        "record exits with the agent's code: {status:?}"
    );

    assert_eq!(direct_response, wrapped_response);
    assert_eq!(
        direct_received, wrapped_received,
        "the wire is untouched by the wrapper"
    );
    assert_eq!(session_id, "fake-session-1");

    let tape = Tape::load(&tape_path).unwrap();
    assert!(!tape.truncated_tail);
    let seqs: Vec<u64> = tape.messages.iter().map(|m| m.seq).collect();
    assert_eq!(
        seqs,
        (0..tape.messages.len() as u64).collect::<Vec<_>>(),
        "seq is dense and gap-free"
    );
    assert!(
        tape.messages
            .windows(2)
            .all(|w| w[0].t_offset_ms <= w[1].t_offset_ms),
        "t_offset_ms is monotonically non-decreasing"
    );
    assert_eq!(
        tape.header.protocol_version,
        acp_cassette::tape::ProtocolVersion::V1
    );
    assert_eq!(
        tape.header.agent.command,
        vec![fake_agent_path().to_string()]
    );
    assert_eq!(
        tape.header
            .agent
            .info
            .as_ref()
            .and_then(|i| i["name"].as_str()),
        Some("acp-fake-agent")
    );
    assert_eq!(
        tape.header.fidelity.chunking,
        acp_cassette::tape::Chunking::Recorded
    );
    assert_eq!(
        tape.header.fidelity.permissions,
        acp_cassette::tape::Permissions::Recorded
    );

    let permission = tape
        .messages
        .iter()
        .find(|m| m.method.as_deref() == Some("session/request_permission"))
        .expect("the permission request is on the tape");
    assert!(permission.is(Direction::AgentToClient, Kind::Request));
    let answer = tape
        .messages
        .iter()
        .find(|m| m.exchange == Some(permission.seq))
        .expect("the client's answer is paired to the request");
    assert!(answer.is(Direction::ClientToAgent, Kind::Response));
    assert_eq!(
        answer.result().unwrap()["outcome"]["optionId"],
        "allow-once"
    );

    let client_requests: Vec<&str> = tape
        .messages
        .iter()
        .filter(|m| m.is(Direction::ClientToAgent, Kind::Request))
        .filter_map(|m| m.method.as_deref())
        .collect();
    assert_eq!(
        client_requests,
        ["initialize", "session/new", "session/prompt"]
    );
    let updates = tape
        .messages
        .iter()
        .filter(|m| m.method.as_deref() == Some("session/update"))
        .count();
    assert_eq!(updates, 3);
}

#[test]
fn default_redaction_scrubs_the_tape_but_not_the_wire() {
    let dir = tempfile::tempdir().unwrap();
    let tape_path = dir.path().join("tape.jsonl");
    let mut client = Client::spawn(record_command(&tape_path, &[]));
    drive_session(&mut client, "hi", PermissionAnswer::AllowOnce);
    let on_wire = client
        .received
        .iter()
        .find(|m| m["method"] == "_fake/hello")
        .cloned()
        .unwrap();
    assert_eq!(
        on_wire["params"]["account"]["email"], "someone@example.org",
        "the wire is verbatim"
    );
    client.wait();

    let tape = Tape::load(&tape_path).unwrap();
    assert!(
        tape.header
            .redaction
            .rules
            .contains(&"key:*email*".to_string())
    );
    assert!(
        tape.header
            .redaction
            .rules
            .contains(&"regex:email".to_string())
    );
    let hello = tape
        .messages
        .iter()
        .find(|m| m.method.as_deref() == Some("_fake/hello"))
        .expect("a method the tool does not know is still recorded");
    let Payload::Json(payload) = &hello.payload else {
        panic!("decoded payload")
    };
    assert_eq!(payload["params"]["account"]["email"], "[REDACTED]");
    assert_eq!(
        payload["params"]["account"]["organization"],
        "[REDACTED:EMAIL]'s Organization"
    );
    assert_eq!(payload["params"]["apiKey"], "[REDACTED]");
    assert_eq!(
        payload["params"]["fake_secret_sauce"], "[REDACTED]",
        "*secret* is a default"
    );
    assert_eq!(
        payload["params"]["knob"]["depth"],
        serde_json::json!([1, 2, {"deeper": null}])
    );
    for id in ["key:*email*", "regex:email", "key:*apikey*", "key:*secret*"] {
        assert!(
            hello.redacted_by.contains(&id.to_string()),
            "{id} fired: {:?}",
            hello.redacted_by
        );
    }
    let untouched = tape
        .messages
        .iter()
        .find(|m| m.method.as_deref() == Some("session/new"))
        .unwrap();
    assert_eq!(untouched.redacted_by, Vec::<String>::new());
}

#[test]
fn a_configured_rule_removes_its_target_and_is_named_in_the_header() {
    let dir = tempfile::tempdir().unwrap();
    let tape_path = dir.path().join("tape.jsonl");
    let mut client = Client::spawn(record_command(
        &tape_path,
        &[
            "--no-default-redactions",
            "--redact-key",
            "*sauce*",
            "--redact-regex",
            "knobword=deeper",
        ],
    ));
    drive_session(&mut client, "hi", PermissionAnswer::AllowOnce);
    client.wait();

    let tape = Tape::load(&tape_path).unwrap();
    assert_eq!(
        tape.header.redaction.rules,
        vec!["key:*sauce*", "regex:knobword"]
    );
    let hello = tape
        .messages
        .iter()
        .find(|m| m.method.as_deref() == Some("_fake/hello"))
        .unwrap();
    let Payload::Json(payload) = &hello.payload else {
        panic!("decoded payload")
    };
    assert_eq!(payload["params"]["fake_secret_sauce"], "[REDACTED]");
    assert_eq!(
        payload["params"]["account"]["email"], "someone@example.org",
        "defaults are off"
    );
    assert_eq!(
        hello.redacted_by,
        vec!["key:*sauce*"],
        "the regex matched a key, not a string value"
    );
}

#[test]
fn killing_the_agent_mid_session_leaves_a_tape_that_parses() {
    let dir = tempfile::tempdir().unwrap();
    let tape_path = dir.path().join("tape.jsonl");
    let mut cmd = record_command(&tape_path, &[]);
    cmd.env("FAKE_AGENT_CRASH", "1");
    let mut client = Client::spawn(cmd);
    client.initialize(1);
    let session_id = client.new_session("/tmp");
    let id = client.request(
        "session/prompt",
        &serde_json::json!({"sessionId": session_id, "prompt": [{"type": "text", "text": "hi"}]}),
    );
    let first = client.recv(Duration::from_secs(10)).expect("first chunk");
    assert_eq!(first["method"], "session/update");
    assert!(
        client.recv(Duration::from_secs(5)).is_none(),
        "the agent died after the first chunk"
    );
    let status = client.wait();
    assert_eq!(
        status.code(),
        Some(3),
        "record exits with the dead agent's code"
    );

    let tape = Tape::load(&tape_path).unwrap();
    let last = tape.messages.last().unwrap();
    assert_eq!(last.method.as_deref(), Some("session/update"));
    let prompt = tape
        .messages
        .iter()
        .find(|m| m.method.as_deref() == Some("session/prompt"))
        .unwrap();
    assert_eq!(prompt.msg_id, Some(Value::from(id)));
    assert!(
        !tape.messages.iter().any(|m| m.exchange == Some(prompt.seq)),
        "the prompt was never answered"
    );
}

#[test]
fn a_session_that_never_starts_writes_no_tape() {
    let dir = tempfile::tempdir().unwrap();
    let tape_path = dir.path().join("tape.jsonl");
    let client = Client::spawn(record_command(&tape_path, &[]));
    assert!(client.wait().success());
    assert!(!tape_path.exists());
}
