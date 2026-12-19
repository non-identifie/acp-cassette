mod support;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use acp_cassette::tape::{
    Agent, Chunking, Direction, FORMAT_VERSION, Fidelity, Header, Message, Permissions,
    ProtocolVersion, Redaction, Tape, TapeWriter,
};
use serde_json::{Value, json};
use support::{Client, PermissionAnswer, acp_cassette, drive_session, fake_agent_path, fixture};

const CLAUDE_FIXTURE: &str = "claude-agent-acp-0.79.0.jsonl";

fn play_command(tape: &Path, extra: &[&str]) -> Command {
    let mut cmd = acp_cassette();
    cmd.arg("play").arg(tape).args(extra);
    cmd
}

fn header(chunking: Chunking) -> Header {
    Header {
        format_version: FORMAT_VERSION,
        recorded_at: "2026-09-25T17:00:00Z".into(),
        protocol_version: ProtocolVersion::V1,
        agent: Agent {
            command: vec!["synthetic".into()],
            info: None,
        },
        import: None,
        fidelity: Fidelity {
            chunking,
            permissions: Permissions::Recorded,
        },
        redaction: Redaction::default(),
        extra: serde_json::Map::default(),
    }
}

/// One turn: initialize, session/new, a prompt answered by `gaps.len()`
/// chunks spaced by `gaps` (ms), optionally a permission request before the
/// last chunk, then the end-of-turn response.
fn synthetic_tape(dir: &Path, gaps: &[u64], with_permission: bool, chunking: Chunking) -> PathBuf {
    let path = dir.join("synthetic.jsonl");
    let mut writer = TapeWriter::create(&path, &header(chunking)).unwrap();
    let mut seq = 0;
    let mut t = 0;
    let mut push = |dir: Direction, line: String, gap: u64| {
        t += gap;
        let mut m = Message::classify(seq, t, dir, &line);
        if m.kind == acp_cassette::tape::Kind::Response {
            m.exchange = Some(seq - 1);
        }
        writer.append(&m).unwrap();
        seq += 1;
    };
    push(
        Direction::ClientToAgent,
        json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":1}})
            .to_string(),
        0,
    );
    push(Direction::AgentToClient, json!({"jsonrpc":"2.0","id":0,"result":{"protocolVersion":1,"agentCapabilities":{},"agentInfo":{"name":"synthetic","version":"0"}}}).to_string(), 1);
    push(Direction::ClientToAgent, json!({"jsonrpc":"2.0","id":1,"method":"session/new","params":{"cwd":"/tmp","mcpServers":[]}}).to_string(), 1);
    push(
        Direction::AgentToClient,
        json!({"jsonrpc":"2.0","id":1,"result":{"sessionId":"recorded-session"}}).to_string(),
        1,
    );
    push(Direction::ClientToAgent, json!({"jsonrpc":"2.0","id":2,"method":"session/prompt","params":{"sessionId":"recorded-session","prompt":[{"type":"text","text":"hi"}]}}).to_string(), 1);
    for (i, gap) in gaps.iter().enumerate() {
        if with_permission && i + 1 == gaps.len() {
            push(Direction::AgentToClient, json!({"jsonrpc":"2.0","id":0,"method":"session/request_permission","params":{"sessionId":"recorded-session","toolCall":{"toolCallId":"c1","title":"touch x"},"options":[{"optionId":"allow-once","name":"Yes","kind":"allow_once"},{"optionId":"reject","name":"No","kind":"reject_once"}]}}).to_string(), *gap);
            push(Direction::ClientToAgent, json!({"jsonrpc":"2.0","id":0,"result":{"outcome":{"outcome":"selected","optionId":"allow-once"}}}).to_string(), 1);
        }
        push(Direction::AgentToClient, json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"recorded-session","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":format!("chunk {i}")}}}}).to_string(), if with_permission && i + 1 == gaps.len() { 1 } else { *gap });
    }
    push(
        Direction::AgentToClient,
        json!({"jsonrpc":"2.0","id":2,"result":{"stopReason":"end_turn"}}).to_string(),
        1,
    );
    path
}

fn without_session_ids(messages: &[Value]) -> Vec<Value> {
    fn scrub(v: &mut Value) {
        match v {
            Value::Object(map) => {
                if let Some(sid) = map.get_mut("sessionId") {
                    *sid = Value::String("<session>".into());
                }
                map.values_mut().for_each(scrub);
            }
            Value::Array(items) => items.iter_mut().for_each(scrub),
            _ => {}
        }
    }
    messages
        .iter()
        .cloned()
        .map(|mut v| {
            scrub(&mut v);
            v
        })
        .collect()
}

#[test]
fn a_recorded_tape_replays_the_same_transcript() {
    let dir = tempfile::tempdir().unwrap();
    let tape = dir.path().join("fake.jsonl");
    let mut record = acp_cassette();
    record
        .arg("record")
        .arg("-o")
        .arg(&tape)
        .arg("--no-default-redactions")
        .arg("--")
        .arg(fake_agent_path());
    let mut recorded = Client::spawn(record);
    let (recorded_sid, recorded_response) =
        drive_session(&mut recorded, "hi", PermissionAnswer::AllowOnce);
    let recorded_received = recorded.received.clone();
    assert!(recorded.wait().success());

    let mut replayed = Client::spawn(play_command(&tape, &["--pace", "none"]));
    let (replayed_sid, replayed_response) =
        drive_session(&mut replayed, "hi", PermissionAnswer::AllowOnce);
    let replayed_received = replayed.received.clone();
    assert!(replayed.wait().success());

    assert_ne!(replayed_sid, recorded_sid, "a fresh session id by default");
    assert_eq!(replayed_response, recorded_response);
    assert_eq!(
        without_session_ids(&replayed_received),
        without_session_ids(&recorded_received),
        "entry for entry, modulo the session id"
    );
    assert!(
        replayed_received
            .iter()
            .all(|m| !m.to_string().contains(&recorded_sid)),
        "the recorded id never leaks"
    );
}

#[test]
fn keep_session_id_replays_the_recorded_one() {
    let dir = tempfile::tempdir().unwrap();
    let tape = synthetic_tape(dir.path(), &[1, 1], false, Chunking::Recorded);
    let mut client = Client::spawn(play_command(
        &tape,
        &["--pace", "none", "--keep-session-id"],
    ));
    let (sid, _) = drive_session(&mut client, "hi", PermissionAnswer::AllowOnce);
    assert_eq!(sid, "recorded-session");
    assert!(client.wait().success());
}

fn timed_turn(tape: &Path, extra: &[&str]) -> (Duration, usize) {
    let mut client = Client::spawn(play_command(tape, extra));
    client.initialize(1);
    let sid = client.new_session("/tmp");
    let started = Instant::now();
    client.prompt(&sid, "hi", PermissionAnswer::AllowOnce);
    let elapsed = started.elapsed();
    let chunks = client.updates().len();
    assert!(client.wait().success());
    (elapsed, chunks)
}

#[test]
fn scale_of_a_quarter_takes_about_a_quarter_of_the_recorded_time() {
    let dir = tempfile::tempdir().unwrap();
    let tape = synthetic_tape(dir.path(), &[200, 200, 200, 200], false, Chunking::Recorded);
    let (elapsed, chunks) = timed_turn(&tape, &["--scale", "0.25"]);
    assert_eq!(chunks, 4);
    assert!(
        elapsed >= Duration::from_millis(150),
        "too fast: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_millis(600),
        "too slow for a quarter of 800 ms: {elapsed:?}"
    );
}

#[test]
fn recorded_pace_takes_the_recorded_time() {
    let dir = tempfile::tempdir().unwrap();
    let tape = synthetic_tape(dir.path(), &[150, 150, 150], false, Chunking::Recorded);
    let (elapsed, _) = timed_turn(&tape, &[]);
    assert!(elapsed >= Duration::from_millis(400), "{elapsed:?}");
    assert!(elapsed < Duration::from_millis(1200), "{elapsed:?}");
}

#[test]
fn pace_none_completes_without_sleeping() {
    let dir = tempfile::tempdir().unwrap();
    let tape = synthetic_tape(dir.path(), &[500, 500, 500, 500], false, Chunking::Recorded);
    let (elapsed, chunks) = timed_turn(&tape, &["--pace", "none"]);
    assert_eq!(chunks, 4);
    assert!(elapsed < Duration::from_millis(300), "{elapsed:?}");
}

#[test]
fn a_gap_longer_than_the_cap_is_clamped() {
    let dir = tempfile::tempdir().unwrap();
    let tape = synthetic_tape(dir.path(), &[10, 10_000, 10], false, Chunking::Recorded);
    let (elapsed, chunks) = timed_turn(&tape, &["--cap-ms", "100"]);
    assert_eq!(chunks, 3);
    assert!(
        elapsed < Duration::from_millis(1000),
        "the 10 s gap was not waited out: {elapsed:?}"
    );
}

#[test]
fn a_protocol_version_mismatch_is_refused_naming_both() {
    let dir = tempfile::tempdir().unwrap();
    let tape = synthetic_tape(dir.path(), &[1], false, Chunking::Recorded);
    let mut client = Client::spawn(play_command(&tape, &["--pace", "none"]));
    let response = client.initialize(2);
    let message = response["error"]["message"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    assert!(message.contains("protocol version 1"), "{message}");
    assert!(message.contains("negotiated 2"), "{message}");
    let status = client.wait();
    assert_eq!(status.code(), Some(1));
}

#[test]
fn a_permission_request_reaches_the_client_and_blocks_on_its_answer() {
    let dir = tempfile::tempdir().unwrap();
    let tape = synthetic_tape(dir.path(), &[1, 1, 1], true, Chunking::Recorded);
    let mut client = Client::spawn(play_command(&tape, &["--pace", "none"]));
    client.initialize(1);
    let sid = client.new_session("/tmp");
    let id = client.request(
        "session/prompt",
        &json!({"sessionId": sid, "prompt": [{"type": "text", "text": "hi"}]}),
    );
    let mut request = None;
    while let Some(msg) = client.recv(Duration::from_secs(10)) {
        if msg["method"] == "session/request_permission" {
            request = Some(msg);
            break;
        }
    }
    let request = request.expect("the recorded permission request is re-issued");
    assert_eq!(request["params"]["sessionId"], sid, "on the live session");
    assert!(
        client.recv(Duration::from_millis(400)).is_none(),
        "nothing follows until the client answers"
    );
    client.send(&PermissionAnswer::Reject.reply_to(&request));
    let response = client.await_response(id, PermissionAnswer::Reject);
    assert_eq!(response["result"]["stopReason"], "end_turn");
    assert_eq!(client.updates().len(), 3);
    assert!(client.wait().success());
}

#[test]
fn the_fidelity_block_is_honoured() {
    let dir = tempfile::tempdir().unwrap();
    let synthesized = synthetic_tape(dir.path(), &[1], false, Chunking::Synthesized);
    let output = play_command(&synthesized, &["--require-chunking", "recorded"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty(), "nothing is served");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Synthesized") && stderr.contains("Recorded"),
        "{stderr}"
    );

    let mut client = Client::spawn(play_command(
        &synthesized,
        &["--pace", "none", "--require-chunking", "synthesized"],
    ));
    drive_session(&mut client, "hi", PermissionAnswer::AllowOnce);
    assert!(client.wait().success(), "a matching requirement serves");

    let output = play_command(&synthesized, &["--require-permissions", "absent"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
}

#[test]
fn a_different_prompt_plays_the_recorded_turn_and_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let tape = synthetic_tape(dir.path(), &[1, 1], false, Chunking::Recorded);
    let mut cmd = play_command(&tape, &["--pace", "none"]);
    cmd.stderr(std::process::Stdio::piped());
    let mut client = Client::spawn(cmd);
    let (_, response) = drive_session(
        &mut client,
        "something else entirely",
        PermissionAnswer::AllowOnce,
    );
    assert_eq!(response["result"]["stopReason"], "end_turn");
    assert_eq!(client.updates().len(), 2);
    assert!(client.wait().success());
}

#[test]
fn strict_refuses_a_different_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let tape = synthetic_tape(dir.path(), &[1, 1], false, Chunking::Recorded);
    let mut client = Client::spawn(play_command(&tape, &["--pace", "none", "--strict"]));
    client.initialize(1);
    let sid = client.new_session("/tmp");
    let response = client.prompt(&sid, "something else entirely", PermissionAnswer::AllowOnce);
    assert!(
        response["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("prompt differs"),
        "{response}"
    );
    assert_eq!(client.wait().code(), Some(1));
}

#[test]
fn a_prompt_past_the_end_replays_the_recorded_turn() {
    let dir = tempfile::tempdir().unwrap();
    let tape = synthetic_tape(dir.path(), &[1], false, Chunking::Recorded);
    let mut client = Client::spawn(play_command(&tape, &["--pace", "none"]));
    let (sid, _) = drive_session(&mut client, "hi", PermissionAnswer::AllowOnce);
    let again = client.prompt(&sid, "hi", PermissionAnswer::AllowOnce);
    assert_eq!(again["result"]["stopReason"], "end_turn", "{again}");
    assert_eq!(client.updates().len(), 2);
    assert!(client.wait().success());
}

#[test]
fn a_second_session_on_one_connection_gets_its_own_id_and_turn() {
    let dir = tempfile::tempdir().unwrap();
    let tape = synthetic_tape(dir.path(), &[1], false, Chunking::Recorded);
    let mut client = Client::spawn(play_command(&tape, &["--pace", "none"]));
    let (first, _) = drive_session(&mut client, "hi", PermissionAnswer::AllowOnce);
    let second = client.new_session("/tmp");
    assert_ne!(second, first);
    let response = client.prompt(&second, "hi", PermissionAnswer::AllowOnce);
    assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
    let sessions: Vec<&str> = client
        .updates()
        .iter()
        .filter_map(|u| u["params"]["sessionId"].as_str())
        .collect();
    assert_eq!(sessions, [first.as_str(), second.as_str()]);

    let back = client.prompt(&first, "hi", PermissionAnswer::AllowOnce);
    assert_eq!(back["result"]["stopReason"], "end_turn", "{back}");
    assert_eq!(
        client.updates().last().unwrap()["params"]["sessionId"],
        first.as_str(),
        "a replayed turn goes to the session that asked for it"
    );
    assert!(client.wait().success());
}

#[test]
fn a_session_parked_on_a_permission_does_not_hold_up_another() {
    let dir = tempfile::tempdir().unwrap();
    let tape = synthetic_tape(dir.path(), &[1, 1], true, Chunking::Recorded);
    let mut client = Client::spawn(play_command(&tape, &["--pace", "none"]));
    client.initialize(1);
    let parked = client.new_session("/tmp");
    let parked_prompt = client.request(
        "session/prompt",
        &json!({"sessionId": parked, "prompt": [{"type": "text", "text": "hi"}]}),
    );
    let permission = loop {
        let message = client
            .recv(Duration::from_secs(5))
            .expect("a permission request");
        if message["method"] == "session/request_permission" {
            break message;
        }
    };

    let other = client.new_session("/tmp");
    let response = client.prompt(&other, "hi", PermissionAnswer::AllowOnce);
    assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");

    client.send(&PermissionAnswer::AllowOnce.reply_to(&permission));
    let parked_response = client.await_response(parked_prompt, PermissionAnswer::AllowOnce);
    assert_eq!(
        parked_response["result"]["stopReason"], "end_turn",
        "{parked_response}"
    );
    assert!(client.wait().success());
}

#[test]
fn a_method_the_tape_never_holds_answers_with_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let tape = synthetic_tape(dir.path(), &[1], false, Chunking::Recorded);
    let mut client = Client::spawn(play_command(&tape, &["--pace", "none"]));
    let (sid, _) = drive_session(&mut client, "hi", PermissionAnswer::AllowOnce);
    let id = client.request(
        "session/set_mode",
        &json!({"sessionId": sid, "modeId": "x"}),
    );
    let response = client.await_response(id, PermissionAnswer::AllowOnce);
    assert!(
        response["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("tape exhausted"),
        "{response}"
    );
    assert!(client.wait().success(), "not an error unless --strict");
}

#[test]
fn the_real_fixture_replays_and_skips_what_the_client_does_not_send() {
    let tape = fixture(CLAUDE_FIXTURE);
    let recorded = Tape::load(&tape).unwrap();
    let recorded_sid = recorded
        .messages
        .iter()
        .find_map(|m| {
            m.result()
                .and_then(|r| r.get("sessionId"))
                .and_then(Value::as_str)
        })
        .unwrap()
        .to_owned();
    let recorded_chunks = recorded
        .messages
        .iter()
        .filter(|m| {
            m.params()
                .and_then(|p| p["update"]["sessionUpdate"].as_str())
                == Some("agent_message_chunk")
        })
        .count();

    let mut client = Client::spawn(play_command(&tape, &["--pace", "none"]));
    // The recording client sent session/set_mode before its prompt; this one
    // does not, which is the skip-ahead path.
    let (sid, response) = drive_session(&mut client, "anything", PermissionAnswer::AllowOnce);
    assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
    assert_ne!(sid, recorded_sid);
    let chunks = client
        .received
        .iter()
        .filter(|m| m["params"]["update"]["sessionUpdate"] == "agent_message_chunk")
        .count();
    assert_eq!(chunks, recorded_chunks);
    assert!(
        client
            .received
            .iter()
            .any(|m| m["method"] == "session/request_permission" && m["params"]["sessionId"] == sid),
        "the real permission request was re-issued on the live session"
    );
    assert!(
        client
            .updates()
            .iter()
            .all(|u| u["params"]["sessionId"] == sid)
    );
    assert!(client.wait().success());
}

#[test]
fn twelve_concurrent_players_all_complete() {
    let tape = fixture(CLAUDE_FIXTURE);
    let expected_chunks = Tape::load(&tape)
        .unwrap()
        .messages
        .iter()
        .filter(|m| {
            m.params()
                .and_then(|p| p["update"]["sessionUpdate"].as_str())
                == Some("agent_message_chunk")
        })
        .count();
    let handles: Vec<_> = (0..12)
        .map(|_| {
            let tape = tape.clone();
            std::thread::spawn(move || {
                let mut client = Client::spawn(play_command(&tape, &["--pace", "none"]));
                let (sid, response) =
                    drive_session(&mut client, "anything", PermissionAnswer::AllowOnce);
                assert_eq!(response["result"]["stopReason"], "end_turn");
                let chunks = client
                    .received
                    .iter()
                    .filter(|m| m["params"]["update"]["sessionUpdate"] == "agent_message_chunk")
                    .count();
                assert!(client.wait().success());
                (sid, chunks)
            })
        })
        .collect();
    let results: Vec<(String, usize)> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    assert!(results.iter().all(|(_, chunks)| *chunks == expected_chunks));
    let mut sids: Vec<&String> = results.iter().map(|(sid, _)| sid).collect();
    sids.sort();
    sids.dedup();
    assert_eq!(sids.len(), 12, "every player announces its own session id");
}

/// Two turns, "first" answered by chunk "a" and "second" by chunk "b", each
/// agent message `gap_ms` after the one before it.
fn two_turn_tape(dir: &Path, gap_ms: u64) -> PathBuf {
    let path = dir.join("two-turns.jsonl");
    let mut writer = TapeWriter::create(&path, &header(Chunking::Recorded)).unwrap();
    let lines = [
        (
            Direction::ClientToAgent,
            json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":1}}),
        ),
        (
            Direction::AgentToClient,
            json!({"jsonrpc":"2.0","id":0,"result":{"protocolVersion":1,"agentCapabilities":{}}}),
        ),
        (
            Direction::ClientToAgent,
            json!({"jsonrpc":"2.0","id":1,"method":"session/new","params":{"cwd":"/tmp","mcpServers":[]}}),
        ),
        (
            Direction::AgentToClient,
            json!({"jsonrpc":"2.0","id":1,"result":{"sessionId":"recorded-session"}}),
        ),
        (
            Direction::ClientToAgent,
            json!({"jsonrpc":"2.0","id":2,"method":"session/prompt","params":{"sessionId":"recorded-session","prompt":[{"type":"text","text":"first"}]}}),
        ),
        (
            Direction::AgentToClient,
            json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"recorded-session","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"a"}}}}),
        ),
        (
            Direction::AgentToClient,
            json!({"jsonrpc":"2.0","id":2,"result":{"stopReason":"end_turn"}}),
        ),
        (
            Direction::ClientToAgent,
            json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":"recorded-session","prompt":[{"type":"text","text":"second"}]}}),
        ),
        (
            Direction::AgentToClient,
            json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"recorded-session","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"b"}}}}),
        ),
        (
            Direction::AgentToClient,
            json!({"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}),
        ),
    ];
    let mut request_seq = 0;
    for (seq, (direction, value)) in lines.into_iter().enumerate() {
        let seq = seq as u64;
        let mut m = Message::classify(seq, seq * gap_ms, direction, &value.to_string());
        if m.kind == acp_cassette::tape::Kind::Request {
            request_seq = seq;
        }
        if m.kind == acp_cassette::tape::Kind::Response {
            m.exchange = Some(request_seq);
        }
        writer.append(&m).unwrap();
    }
    path
}

fn update_texts(client: &Client) -> Vec<(String, String)> {
    client
        .updates()
        .iter()
        .map(|u| {
            let update = &u["params"]["update"];
            (
                update["sessionUpdate"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                update["content"]["text"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
            )
        })
        .collect()
}

#[test]
fn autoplay_answers_the_first_prompt_with_every_recorded_turn() {
    let dir = tempfile::tempdir().unwrap();
    let tape = two_turn_tape(dir.path(), 1);
    let mut client = Client::spawn(play_command(&tape, &["--pace", "none", "--autoplay"]));
    client.initialize(1);
    let sid = client.new_session("/tmp");
    let response = client.prompt(&sid, "anything", PermissionAnswer::AllowOnce);
    assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
    assert_eq!(
        update_texts(&client),
        [
            ("agent_message_chunk".into(), "a".into()),
            ("user_message_chunk".into(), "second".into()),
            ("agent_message_chunk".into(), "b".into()),
        ]
    );
    assert!(
        client
            .updates()
            .iter()
            .all(|u| u["params"]["sessionId"] == sid.as_str()),
        "relayed prompts carry the live session id"
    );
    let relayed = client
        .updates()
        .into_iter()
        .find(|u| u["params"]["update"]["sessionUpdate"] == "user_message_chunk")
        .unwrap();
    assert!(
        relayed["params"]["update"]["messageId"].is_string(),
        "each relayed prompt is its own message: {relayed}"
    );
    let responses = client
        .received
        .iter()
        .filter(|m| m.get("method").is_none())
        .count();
    assert_eq!(
        responses, 3,
        "initialize, session/new, and the one live prompt"
    );
    assert!(client.wait().success());
}

#[test]
fn a_cancel_stops_an_autoplayed_session() {
    let dir = tempfile::tempdir().unwrap();
    let tape = two_turn_tape(dir.path(), 400);
    let mut client = Client::spawn(play_command(&tape, &["--autoplay"]));
    client.initialize(1);
    let sid = client.new_session("/tmp");
    let id = client.request(
        "session/prompt",
        &json!({"sessionId": sid, "prompt": [{"type": "text", "text": "go"}]}),
    );
    client.notify("session/cancel", &json!({"sessionId": sid}));
    let response = client.await_response(id, PermissionAnswer::AllowOnce);
    assert_eq!(response["result"]["stopReason"], "cancelled", "{response}");
    assert!(
        !update_texts(&client).iter().any(|(_, text)| text == "b"),
        "nothing after the cancel plays"
    );
    assert!(client.wait().success());
}
