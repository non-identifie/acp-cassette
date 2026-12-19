use std::path::PathBuf;

use acp_cassette::tape::{Direction, Kind, Payload, Tape};

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

#[test]
fn fixture_round_trips_byte_identical() {
    let path = fixture("minimal.jsonl");
    let original = std::fs::read_to_string(&path).unwrap();
    let tape = Tape::load(&path).unwrap();
    assert!(!tape.truncated_tail);
    assert_eq!(tape.to_jsonl(), original);

    let dir = tempfile::tempdir().unwrap();
    let copy = dir.path().join("copy.jsonl");
    tape.save(&copy).unwrap();
    assert_eq!(std::fs::read_to_string(&copy).unwrap(), original);
    assert_eq!(Tape::load(&copy).unwrap(), tape);
}

#[test]
fn unknown_method_and_unknown_fields_survive_unaltered() {
    let tape = Tape::load(fixture("minimal.jsonl")).unwrap();
    let odd = tape
        .messages
        .iter()
        .find(|m| m.method.as_deref() == Some("_vendor/frobnicate"))
        .expect("a method the tool has never heard of is neither dropped nor rewritten");
    assert!(odd.is(Direction::AgentToClient, Kind::Notification));
    assert_eq!(
        odd.extra.get("vendor_flag"),
        Some(&serde_json::Value::Bool(true))
    );
    let Payload::Json(payload) = &odd.payload else {
        panic!("decoded object expected");
    };
    assert_eq!(
        payload["params"]["knob"]["depth"],
        serde_json::json!([1, 2, { "deeper": null }])
    );
    assert_eq!(
        tape.header
            .extra
            .get("vendor_note")
            .and_then(|v| v.as_str()),
        Some("an unknown header field")
    );
}

#[test]
fn raw_lines_keep_their_text() {
    let tape = Tape::load(fixture("minimal.jsonl")).unwrap();
    let raw = tape.messages.iter().find(|m| m.kind == Kind::Raw).unwrap();
    assert_eq!(raw.payload, Payload::Raw("not json at all".into()));
    assert_eq!(raw.payload.to_wire(), "not json at all");
}
