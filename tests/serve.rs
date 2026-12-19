mod support;

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use acp_cassette::tape::{
    Agent, Chunking, Direction, FORMAT_VERSION, Fidelity, Header, Kind, Message, Permissions,
    ProtocolVersion, Redaction, TapeWriter,
};
use serde_json::{Value, json};
use support::{Client, PermissionAnswer, acp_cassette};

fn header() -> Header {
    Header {
        format_version: FORMAT_VERSION,
        recorded_at: "2026-11-05T17:00:00Z".into(),
        protocol_version: ProtocolVersion::V1,
        agent: Agent {
            command: vec!["synthetic".into()],
            info: None,
        },
        import: None,
        fidelity: Fidelity {
            chunking: Chunking::Synthesized,
            permissions: Permissions::Recorded,
        },
        redaction: Redaction::default(),
        extra: serde_json::Map::default(),
    }
}

fn update(update: &Value) -> Value {
    json!({"jsonrpc": "2.0", "method": "session/update",
        "params": {"sessionId": "recorded", "update": update}})
}

fn chunk(text: &str) -> Value {
    update(&json!({"sessionUpdate": "agent_message_chunk",
        "content": {"type": "text", "text": text}}))
}

/// `between` plays after the prompt, each from the agent unless it is a later prompt.
fn write_tape(path: &Path, between: &[Value]) {
    let mut writer = TapeWriter::create(path, &header()).unwrap();
    let mut seq = 0;
    let mut push = |direction, line: &Value| {
        let mut message = Message::classify(seq, seq, direction, &line.to_string());
        if message.kind == Kind::Response && direction == Direction::AgentToClient {
            message.exchange = Some(seq - 1);
        }
        writer.append(&message).unwrap();
        seq += 1;
    };
    push(
        Direction::ClientToAgent,
        &json!({"jsonrpc": "2.0", "id": 0, "method": "session/prompt",
            "params": {"sessionId": "recorded", "prompt": [{"type": "text", "text": "hi"}]}}),
    );
    for line in between {
        let direction = if line["method"] == "session/prompt" {
            Direction::ClientToAgent
        } else {
            Direction::AgentToClient
        };
        push(direction, line);
    }
    let mut end = Message::classify(
        seq,
        seq,
        Direction::AgentToClient,
        &json!({"jsonrpc": "2.0", "id": 0, "result": {"stopReason": "end_turn"}}).to_string(),
    );
    end.exchange = Some(0);
    writer.append(&end).unwrap();
}

fn serve(dirs: &[&Path]) -> Client {
    let mut command: Command = acp_cassette();
    command.arg("serve").args(dirs).args(["--pace", "none"]);
    Client::spawn(command)
}

fn prompt(client: &mut Client, session: &str) -> Value {
    client.prompt(session, "anything", PermissionAnswer::AllowOnce)
}

fn texts(client: &Client, session: &str) -> Vec<String> {
    client
        .updates()
        .into_iter()
        .filter(|u| u["params"]["sessionId"] == session)
        .filter_map(|u| u["params"]["update"]["content"]["text"].as_str())
        .map(str::to_owned)
        .collect()
}

fn set_model(client: &mut Client, session: &str, value: &str) -> Value {
    let id = client.request(
        "session/set_config_option",
        &json!({"sessionId": session, "configId": "model", "value": value}),
    );
    client.await_response(id, PermissionAnswer::AllowOnce)
}

#[test]
fn each_directory_is_a_group_of_models() {
    let dir = tempfile::tempdir().unwrap();
    let (one, two) = (dir.path().join("streaming"), dir.path().join("catalog"));
    std::fs::create_dir_all(&one).unwrap();
    std::fs::create_dir_all(&two).unwrap();
    write_tape(&one.join("slow.jsonl"), &[]);
    write_tape(&two.join("errors.tape.jsonl"), &[]);
    std::fs::write(two.join("catalog.toml"), "").unwrap();

    let mut client = serve(&[&one, &two]);
    client.initialize(1);
    let id = client.request("session/new", &json!({"cwd": "/tmp", "mcpServers": []}));
    let response = client.await_response(id, PermissionAnswer::AllowOnce);
    let option = &response["result"]["configOptions"][0];
    assert_eq!(option["category"], "model");
    assert_eq!(option["currentValue"], "streaming/slow");
    assert_eq!(option["options"][0]["group"], "streaming");
    assert_eq!(
        option["options"][1]["options"][0]["value"],
        "catalog/errors"
    );
    assert_eq!(option["options"][1]["options"][0]["name"], "errors");
    client.kill();
}

#[test]
fn the_chosen_model_plays_on_the_next_prompt_under_the_live_session() {
    let dir = tempfile::tempdir().unwrap();
    write_tape(&dir.path().join("a.jsonl"), &[chunk("from a")]);
    write_tape(&dir.path().join("b.jsonl"), &[chunk("from b")]);
    let group = dir
        .path()
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();

    let mut client = serve(&[dir.path()]);
    client.initialize(1);
    let session = client.new_session("/tmp");
    let first = prompt(&mut client, &session);
    assert_eq!(first["result"]["stopReason"], "end_turn");
    assert_eq!(texts(&client, &session), ["from a"]);

    let set = set_model(&mut client, &session, &format!("{group}/b"));
    assert_eq!(
        set["result"]["configOptions"][0]["currentValue"],
        format!("{group}/b")
    );
    prompt(&mut client, &session);
    assert_eq!(texts(&client, &session), ["from a", "from b"]);
    client.kill();
}

#[test]
fn a_tape_that_is_not_served_is_refused_and_the_choice_stands() {
    let dir = tempfile::tempdir().unwrap();
    write_tape(&dir.path().join("a.jsonl"), &[chunk("from a")]);

    let mut client = serve(&[dir.path()]);
    client.initialize(1);
    let session = client.new_session("/tmp");
    let refused = set_model(&mut client, &session, "nowhere/none");
    assert_eq!(refused["error"]["code"], -32602);
    prompt(&mut client, &session);
    assert_eq!(texts(&client, &session), ["from a"]);
    client.kill();
}

#[test]
fn a_tapes_own_config_does_not_replace_the_picker() {
    let dir = tempfile::tempdir().unwrap();
    let config = update(&json!({"sessionUpdate": "config_option_update", "configOptions": []}));
    write_tape(&dir.path().join("a.jsonl"), &[config, chunk("said")]);

    let mut client = serve(&[dir.path()]);
    client.initialize(1);
    let session = client.new_session("/tmp");
    prompt(&mut client, &session);
    let kinds: Vec<&Value> = client
        .updates()
        .into_iter()
        .map(|u| &u["params"]["update"]["sessionUpdate"])
        .collect();
    assert_eq!(kinds, [&json!("agent_message_chunk")]);
    client.kill();
}

#[test]
fn a_recorded_permission_waits_for_the_live_answer() {
    let dir = tempfile::tempdir().unwrap();
    let ask = json!({"jsonrpc": "2.0", "id": 9, "method": "session/request_permission",
        "params": {"sessionId": "recorded", "toolCall": {"toolCallId": "c", "title": "x"},
            "options": [{"optionId": "yes", "name": "Yes", "kind": "allow_once"}]}});
    write_tape(&dir.path().join("a.jsonl"), &[ask, chunk("after")]);

    let mut client = serve(&[dir.path()]);
    client.initialize(1);
    let session = client.new_session("/tmp");
    let end = prompt(&mut client, &session);
    assert_eq!(end["result"]["stopReason"], "end_turn");
    assert_eq!(texts(&client, &session), ["after"]);
    client.kill();
}

#[test]
fn a_directory_with_no_tapes_is_refused_at_start() {
    let dir = tempfile::tempdir().unwrap();
    let status = acp_cassette()
        .arg("serve")
        .arg(dir.path())
        .status()
        .unwrap();
    assert!(!status.success());
}

#[test]
fn a_later_prompt_relays_every_block_and_an_empty_one_none() {
    let dir = tempfile::tempdir().unwrap();
    let later = |id, blocks: Value| {
        json!({"jsonrpc": "2.0", "id": id, "method": "session/prompt",
            "params": {"sessionId": "recorded", "prompt": blocks}})
    };
    let two = json!([{"type": "text", "text": "one"}, {"type": "text", "text": "two"}]);
    write_tape(
        &dir.path().join("a.jsonl"),
        &[later(1, two), later(2, json!([]))],
    );

    let mut client = serve(&[dir.path()]);
    client.initialize(1);
    let session = client.new_session("/tmp");
    prompt(&mut client, &session);
    assert_eq!(texts(&client, &session), ["one", "two"]);
    assert_eq!(client.updates().len(), 2);
    client.kill();
}

#[test]
fn a_cancel_during_a_gap_ends_the_turn_as_cancelled() {
    let dir = tempfile::tempdir().unwrap();
    write_tape(&dir.path().join("a.jsonl"), &[chunk("never")]);

    let mut command = acp_cassette();
    command
        .arg("serve")
        .arg(dir.path())
        .args(["--scale", "600000", "--cap-ms", "0"]);
    let mut client = Client::spawn(command);
    client.initialize(1);
    let session = client.new_session("/tmp");
    let id = client.request(
        "session/prompt",
        &json!({"sessionId": session, "prompt": [{"type": "text", "text": "go"}]}),
    );
    client.notify("session/cancel", &json!({"sessionId": session}));
    let end = client.await_response(id, PermissionAnswer::AllowOnce);
    assert_eq!(end["result"]["stopReason"], "cancelled");
    assert_eq!(texts(&client, &session), Vec::<String>::new());
    client.kill();
}

#[test]
fn two_tapes_served_under_one_name_are_refused_at_start() {
    let dir = tempfile::tempdir().unwrap();
    write_tape(&dir.path().join("demo.jsonl"), &[]);
    write_tape(&dir.path().join("demo.tape.jsonl"), &[]);
    let status = acp_cassette()
        .arg("serve")
        .arg(dir.path())
        .status()
        .unwrap();
    assert!(!status.success());
}

const TOOL_CALL_ID_FIELDS: [&str; 3] = [
    "/params/update/toolCallId",
    "/params/toolCall/toolCallId",
    "/params/toolCallId",
];

fn tool_call(id: &str) -> Value {
    update(&json!({"sessionUpdate": "tool_call", "toolCallId": id, "title": "x"}))
}

fn tool_call_update(id: &str) -> Value {
    update(&json!({"sessionUpdate": "tool_call_update", "toolCallId": id, "status": "completed"}))
}

fn permission(id: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": 9, "method": "session/request_permission",
        "params": {"sessionId": "recorded", "toolCall": {"toolCallId": id, "title": "x"},
            "options": [{"optionId": "yes", "name": "Yes", "kind": "allow_once"}]}})
}

fn elicitation(id: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": 10, "method": "elicitation/create",
        "params": {"sessionId": "recorded", "toolCallId": id, "mode": "form", "message": "?"}})
}

fn played(client: &Client) -> Vec<Value> {
    client
        .received
        .iter()
        .filter(|line| line.get("method").is_some())
        .cloned()
        .collect()
}

fn tool_call_ids(lines: &[Value]) -> Vec<(&'static str, &str)> {
    lines
        .iter()
        .flat_map(|line| {
            TOOL_CALL_ID_FIELDS
                .into_iter()
                .filter_map(|field| Some((field, line.pointer(field)?.as_str()?)))
        })
        .collect()
}

fn prompt_answering_every_request(client: &mut Client, session: &str) {
    let id = client.request(
        "session/prompt",
        &json!({"sessionId": session, "prompt": [{"type": "text", "text": "go"}]}),
    );
    loop {
        let line = client.recv(Duration::from_secs(10)).expect("a line");
        match (line.get("method"), line.get("id")) {
            (Some(_), Some(request)) => {
                client.send(&json!({"jsonrpc": "2.0", "id": request, "result": {}}));
            }
            (None, Some(response)) if *response == id => return,
            _ => {}
        }
    }
}

#[test]
fn a_second_prompt_of_a_tape_sends_fresh_tool_call_ids() {
    let dir = tempfile::tempdir().unwrap();
    let lines = [tool_call("a"), permission("a"), tool_call("b")];
    write_tape(&dir.path().join("a.jsonl"), &lines);

    let mut client = serve(&[dir.path()]);
    client.initialize(1);
    let session = client.new_session("/tmp");
    prompt(&mut client, &session);
    prompt(&mut client, &session);

    let played = played(&client);
    let (first, second) = played.split_at(lines.len());
    let (first, second) = (tool_call_ids(first), tool_call_ids(second));
    assert_eq!((first.len(), second.len()), (3, 3));
    for (_, id) in second {
        assert!(first.iter().all(|(_, earlier)| *earlier != id), "{id}");
    }
    client.kill();
}

#[test]
fn a_call_and_every_line_naming_it_share_one_id_within_a_turn() {
    let dir = tempfile::tempdir().unwrap();
    let lines = [
        tool_call("a"),
        tool_call("b"),
        permission("a"),
        tool_call_update("a"),
        tool_call_update("b"),
        elicitation("a"),
    ];
    write_tape(&dir.path().join("a.jsonl"), &lines);

    let mut client = serve(&[dir.path()]);
    client.initialize(1);
    let session = client.new_session("/tmp");
    prompt_answering_every_request(&mut client, &session);
    prompt_answering_every_request(&mut client, &session);

    let [update, permission, elicitation] = TOOL_CALL_ID_FIELDS;
    let played = played(&client);
    assert_eq!(played.len(), 2 * lines.len());
    for turn in played.chunks(lines.len()) {
        let ids = tool_call_ids(turn);
        let (a, b) = (ids[0].1, ids[1].1);
        assert_ne!(a, b);
        let expected = [
            (update, a),
            (update, b),
            (permission, a),
            (update, a),
            (update, b),
            (elicitation, a),
        ];
        assert_eq!(ids, expected);
    }
    client.kill();
}

#[test]
fn only_the_fields_naming_a_tool_call_change() {
    let dir = tempfile::tempdir().unwrap();
    let call = update(&json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "a",
        "title": "a",
        "rawInput": {"toolCallId": "a", "command": "a"},
        "content": [
            {"type": "terminal", "terminalId": "a"},
            {"type": "content", "content": {"type": "text", "text": "a"}},
        ],
        "_meta": {"claudeCode": {"parentToolUseId": "a"}},
    }));
    let mut ask = permission("a");
    ask["params"]["toolCall"]["title"] = json!("a");
    ask["params"]["options"][0]["optionId"] = json!("a");
    let unnamed = update(&json!({"sessionUpdate": "tool_call", "toolCallId": null, "title": "a"}));
    let lines = [call, ask, chunk("a"), unnamed];
    write_tape(&dir.path().join("a.jsonl"), &lines);

    let mut client = serve(&[dir.path()]);
    client.initialize(1);
    let session = client.new_session("/tmp");
    prompt(&mut client, &session);

    let mut played = played(&client);
    for line in &mut played {
        assert_eq!(line["params"]["sessionId"], session.as_str());
        line["params"]["sessionId"] = json!("recorded");
        for field in TOOL_CALL_ID_FIELDS {
            if let Some(Value::String(id)) = line.pointer_mut(field) {
                assert_ne!(id, "a");
                "a".clone_into(id);
            }
        }
        if let Some(id) = line.get_mut("id") {
            *id = json!(9);
        }
    }
    assert_eq!(played, lines);
    client.kill();
}
