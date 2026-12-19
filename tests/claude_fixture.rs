//! The real recorded tape: one short session against
//! `@agentclientprotocol/claude-agent-acp@0.79.0`, recorded through the
//! wrapper with the default redactions plus the agent's advertised command
//! catalog blanked (it is the recording user's private skill list, not part of
//! the protocol exchange under test).
//!
//! `record_the_claude_fixture` is ignored: it needs a logged-in Claude and
//! network, and is run by `just record-fixture`. Everything else here runs in
//! `just check` against the committed file.

mod support;

use acp_cassette::tape::{Chunking, Direction, Kind, Permissions, ProtocolVersion, Tape};
use serde_json::json;
use support::{Client, PermissionAnswer, acp_cassette, fixture};

pub const FIXTURE: &str = "claude-agent-acp-0.79.0.jsonl";
pub const AGENT: [&str; 3] = ["npx", "-y", "@agentclientprotocol/claude-agent-acp@0.79.0"];
const PROMPT: &str = "Create an empty file named probe.txt, delete it with `rm probe.txt`, then describe what you did in three short sentences.";

#[test]
#[ignore = "records against a live claude-agent-acp: run `just record-fixture`"]
fn record_the_claude_fixture() {
    let cwd = tempfile::tempdir().unwrap();
    // why: the recording machine's user settings put Claude in
    // bypassPermissions, under which no session/request_permission is ever
    // raised; a project-level settings file wins over user settings and puts
    // the session back in the mode that asks.
    std::fs::create_dir(cwd.path().join(".claude")).unwrap();
    std::fs::write(
        cwd.path().join(".claude/settings.json"),
        json!({"permissions": {"defaultMode": "default"}}).to_string(),
    )
    .unwrap();

    let tape_path = fixture(FIXTURE);
    let mut cmd = acp_cassette();
    cmd.arg("record")
        .arg("-o")
        .arg(&tape_path)
        .args(["--redact-key", "availableCommands"])
        .arg("--")
        .args(AGENT)
        .current_dir(cwd.path());
    let mut client = Client::spawn(cmd);
    client.initialize(1);
    let session_id = client.new_session(cwd.path().to_str().unwrap());
    let id = client.request(
        "session/set_mode",
        &json!({"sessionId": session_id, "modeId": "default"}),
    );
    client.await_response(id, PermissionAnswer::AllowOnce);
    let response = client.prompt(&session_id, PROMPT, PermissionAnswer::AllowOnce);
    assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
    assert!(client.wait().success());

    let tape = Tape::load(&tape_path).unwrap();
    assert!(
        tape.messages
            .iter()
            .any(|m| m.method.as_deref() == Some("session/request_permission")),
        "the recorded session did not ask for a permission; re-run with a prompt that does"
    );
}

#[test]
fn the_fixture_is_a_real_recording_of_the_pinned_agent() {
    let tape = Tape::load(fixture(FIXTURE)).unwrap();
    assert!(!tape.truncated_tail);
    assert_eq!(tape.header.protocol_version, ProtocolVersion::V1);
    assert_eq!(tape.header.agent.command, AGENT);
    let info = tape.header.agent.info.as_ref().expect("agentInfo");
    assert_eq!(info["name"], "@agentclientprotocol/claude-agent-acp");
    assert_eq!(info["version"], "0.79.0");
    assert_eq!(tape.header.fidelity.chunking, Chunking::Recorded);
    assert_eq!(tape.header.fidelity.permissions, Permissions::Recorded);

    let seqs: Vec<u64> = tape.messages.iter().map(|m| m.seq).collect();
    assert_eq!(seqs, (0..tape.messages.len() as u64).collect::<Vec<_>>());
    assert!(
        tape.messages
            .windows(2)
            .all(|w| w[0].t_offset_ms <= w[1].t_offset_ms)
    );

    let updates = tape
        .messages
        .iter()
        .filter(|m| m.method.as_deref() == Some("session/update"))
        .count();
    assert!(
        updates >= 10,
        "a real turn streams many updates, got {updates}"
    );
    let chunks = tape
        .messages
        .iter()
        .filter(|m| {
            m.params()
                .and_then(|p| p["update"]["sessionUpdate"].as_str())
                == Some("agent_message_chunk")
        })
        .count();
    assert!(chunks >= 2, "message text arrives chunked, got {chunks}");

    let permission = tape
        .messages
        .iter()
        .find(|m| m.method.as_deref() == Some("session/request_permission"))
        .expect("the session asked for a permission");
    assert!(permission.is(Direction::AgentToClient, Kind::Request));
    let answer = tape
        .messages
        .iter()
        .find(|m| m.exchange == Some(permission.seq))
        .expect("its answer is paired");
    assert!(answer.is(Direction::ClientToAgent, Kind::Response));
}

#[test]
fn the_fixture_carries_no_account_identity() {
    let text = std::fs::read_to_string(fixture(FIXTURE)).unwrap();
    let tape = Tape::load(fixture(FIXTURE)).unwrap();
    for id in [
        "key:*email*",
        "regex:email",
        "key:availableCommands",
        "home-dir",
    ] {
        assert!(
            tape.header.redaction.rules.contains(&id.to_string()),
            "{id} armed"
        );
    }
    assert!(
        !text.contains('@') || !text.contains(".com\""),
        "no e-mail address survives"
    );
    assert!(!text.contains("/Users/"), "home paths are rewritten to ~");
    let status = tape
        .messages
        .iter()
        .find(|m| m.method.as_deref() == Some("_auth/status_update"))
        .expect("the agent announces its auth status");
    assert!(status.redacted_by.contains(&"key:*email*".to_string()));
    assert_eq!(
        status.params().unwrap()["authStatus"]["account"]["email"],
        "[REDACTED]"
    );
    let commands = tape
        .messages
        .iter()
        .find(|m| m.redacted_by.contains(&"key:availableCommands".to_string()))
        .expect("the command catalog was blanked");
    assert_eq!(
        commands.params().unwrap()["update"]["availableCommands"],
        json!([])
    );
}
