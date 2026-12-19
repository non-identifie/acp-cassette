mod support;

use std::path::Path;
use std::time::{Duration, Instant};

use acp_cassette::import;
use acp_cassette::redact::Redactor;
use acp_cassette::tape::{Chunking, Direction, Kind, Permissions, Tape};
use serde_json::Value;
use support::{Client, PermissionAnswer, acp_cassette, drive_session, fixture};

const LOG: &str = "claude-code-session.jsonl";
/// First-to-last timestamp span of the fixture log.
const SOURCE_SPAN_MS: u64 = 2400;

fn import_fixture(dir: &Path) -> (std::path::PathBuf, import::Summary) {
    let output = dir.join("imported.jsonl");
    let summary = import::run(import::Options {
        source: fixture(LOG),
        output: output.clone(),
        redactor: Redactor::defaults(),
    })
    .unwrap();
    (output, summary)
}

fn update_kinds(messages: &[Value]) -> Vec<String> {
    messages
        .iter()
        .filter_map(|m| {
            m["params"]["update"]["sessionUpdate"]
                .as_str()
                .map(str::to_owned)
        })
        .collect()
}

#[test]
fn an_imported_tape_states_its_lossiness_unconditionally() {
    let dir = tempfile::tempdir().unwrap();
    let (output, summary) = import_fixture(dir.path());
    let tape = Tape::load(&output).unwrap();
    assert_eq!(tape.header.fidelity.chunking, Chunking::Synthesized);
    assert_eq!(tape.header.fidelity.permissions, Permissions::Absent);
    let import = tape.header.import.as_ref().expect("import block");
    assert_eq!(import.importer, "claude-code");
    assert!(import.source.ends_with(LOG));
    assert_eq!(tape.header.agent.command, Vec::<String>::new());
    assert_eq!(summary.messages, tape.messages.len() as u64);
    assert!(
        tape.messages
            .windows(2)
            .all(|w| w[0].t_offset_ms <= w[1].t_offset_ms)
    );
}

#[test]
fn skipped_rows_are_counted_by_kind_never_dropped_silently() {
    let dir = tempfile::tempdir().unwrap();
    let (_, summary) = import_fixture(dir.path());
    assert_eq!(summary.skipped.get("unparsable"), Some(&1));
    assert_eq!(summary.skipped.get("row:attachment"), Some(&1));
    assert_eq!(summary.skipped.get("row:file-history-snapshot"), Some(&1));
    assert_eq!(summary.skipped.get("row:last-prompt"), Some(&1));
    assert_eq!(summary.skipped.get("row:user:meta"), Some(&1));
    assert_eq!(summary.imported_rows, 6);
    assert_eq!(summary.rows, 11);
    let line = summary.line();
    for needle in ["unparsable=1", "row:attachment=1", "row:user:meta=1"] {
        assert!(line.contains(needle), "{line}");
    }
}

#[test]
fn the_cli_reports_the_summary_and_defaults_the_output_name() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("session.jsonl");
    std::fs::copy(fixture(LOG), &log).unwrap();
    let output = acp_cassette()
        .arg("import")
        .arg(&log)
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("rows -> ") && stderr.contains("skipped"),
        "{stderr}"
    );
    assert!(dir.path().join("session.tape.jsonl").exists());
}

#[test]
fn tool_calls_thinking_and_text_arrive_as_their_acp_shapes() {
    let dir = tempfile::tempdir().unwrap();
    let (output, _) = import_fixture(dir.path());
    let mut client = Client::spawn({
        let mut cmd = acp_cassette();
        cmd.arg("play").arg(&output).arg("--pace").arg("none");
        cmd
    });
    let (sid, response) = drive_session(&mut client, "anything", PermissionAnswer::AllowOnce);
    assert_eq!(response["result"]["stopReason"], "end_turn");
    let received = client.received.clone();
    assert!(client.wait().success());

    let kinds = update_kinds(&received);
    assert!(
        kinds.iter().any(|k| k == "agent_thought_chunk"),
        "{kinds:?}"
    );
    assert!(
        kinds.iter().any(|k| k == "agent_message_chunk"),
        "{kinds:?}"
    );
    let thought: String = received
        .iter()
        .filter(|m| m["params"]["update"]["sessionUpdate"] == "agent_thought_chunk")
        .filter_map(|m| m["params"]["update"]["content"]["text"].as_str())
        .collect();
    assert!(
        thought.starts_with("The user wants a file listing."),
        "{thought}"
    );
    let text: String = received
        .iter()
        .filter(|m| m["params"]["update"]["sessionUpdate"] == "agent_message_chunk")
        .filter_map(|m| m["params"]["update"]["content"]["text"].as_str())
        .collect();
    assert!(text.starts_with("There are three files"), "{text}");
    assert!(
        !text.contains("The user wants"),
        "thinking is not message text"
    );
    assert!(
        text.contains("[REDACTED:EMAIL]"),
        "defaults redact on import too: {text}"
    );
    let message_chunks = kinds.iter().filter(|k| *k == "agent_message_chunk").count();
    assert!(
        message_chunks >= 4,
        "a long text is split, got {message_chunks}"
    );

    let calls: Vec<&Value> = received
        .iter()
        .filter(|m| m["params"]["update"]["sessionUpdate"] == "tool_call")
        .collect();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0]["params"]["update"]["toolCallId"], "toolu_01");
    assert_eq!(calls[0]["params"]["update"]["title"], "Bash");
    assert_eq!(calls[0]["params"]["update"]["kind"], "execute");
    assert_eq!(
        calls[0]["params"]["update"]["rawInput"]["command"],
        "ls -1 | wc -l"
    );
    assert_eq!(calls[1]["params"]["update"]["kind"], "read");

    let results: Vec<&Value> = received
        .iter()
        .filter(|m| m["params"]["update"]["sessionUpdate"] == "tool_call_update")
        .collect();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0]["params"]["update"]["toolCallId"], "toolu_01");
    assert_eq!(results[0]["params"]["update"]["status"], "completed");
    assert_eq!(
        results[0]["params"]["update"]["content"][0]["content"]["text"],
        "3"
    );
    assert_eq!(results[1]["params"]["update"]["status"], "failed");
    assert_eq!(
        results[1]["params"]["update"]["content"][0]["content"]["text"],
        "File does not exist."
    );
    assert!(
        received
            .iter()
            .all(|m| m["params"]["sessionId"].is_null() || m["params"]["sessionId"] == sid)
    );
}

#[test]
fn replayed_duration_at_scale_one_matches_the_source_span() {
    let dir = tempfile::tempdir().unwrap();
    let (output, summary) = import_fixture(dir.path());
    assert!(
        summary.span_ms >= SOURCE_SPAN_MS && summary.span_ms <= SOURCE_SPAN_MS + 1000,
        "tape span {} ms vs source {SOURCE_SPAN_MS} ms",
        summary.span_ms
    );
    let mut client = Client::spawn({
        let mut cmd = acp_cassette();
        cmd.arg("play").arg(&output).arg("--cap-ms").arg("0");
        cmd
    });
    client.initialize(1);
    let sid = client.new_session("/tmp");
    let started = Instant::now();
    client.prompt(&sid, "anything", PermissionAnswer::AllowOnce);
    let elapsed = started.elapsed();
    assert!(client.wait().success());
    let span = Duration::from_millis(summary.span_ms);
    assert!(
        elapsed >= span.saturating_sub(Duration::from_millis(300)),
        "{elapsed:?} vs {span:?}"
    );
    assert!(
        elapsed <= span + Duration::from_millis(1500),
        "{elapsed:?} vs {span:?}"
    );
}

#[test]
fn play_refuses_an_imported_tape_when_real_chunking_is_required() {
    let dir = tempfile::tempdir().unwrap();
    let (output, _) = import_fixture(dir.path());
    let refused = acp_cassette()
        .arg("play")
        .arg(&output)
        .args(["--require-chunking", "recorded"])
        .output()
        .unwrap();
    assert_eq!(refused.status.code(), Some(1));
    assert_eq!(refused.stdout, b"");
    let tape = Tape::load(&output).unwrap();
    assert!(
        tape.messages
            .iter()
            .all(|m| !m.is(Direction::AgentToClient, Kind::Request)),
        "no permission round trip can come from the log"
    );
}

/// The corpus check the task asks for: fifty real logs, every tape loads,
/// failures named. Needs `~/.claude/projects`, so it is ignored and run by
/// `just import-corpus`.
#[test]
#[ignore = "reads ~/.claude/projects: run `just import-corpus`"]
fn fifty_real_logs_import_and_load() {
    let home = std::env::var("HOME").unwrap();
    let projects = Path::new(&home).join(".claude/projects");
    let mut logs: Vec<(std::time::SystemTime, std::path::PathBuf)> = std::fs::read_dir(&projects)
        .expect("~/.claude/projects")
        .flatten()
        .filter(|d| d.path().is_dir())
        .flat_map(|d| std::fs::read_dir(d.path()).into_iter().flatten().flatten())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "jsonl"))
        .filter(|p| std::fs::metadata(p).is_ok_and(|m| m.len() > 20_000))
        .map(|p| (std::fs::metadata(&p).and_then(|m| m.modified()).unwrap(), p))
        .collect();
    logs.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));
    let logs: Vec<_> = logs.into_iter().take(50).map(|(_, p)| p).collect();
    assert_eq!(logs.len(), 50, "not enough logs on this machine");

    let dir = tempfile::tempdir().unwrap();
    let started = Instant::now();
    let mut failures = Vec::new();
    let mut messages = 0;
    for log in &logs {
        let output = dir.path().join(import::output_name_for(log));
        let result = import::run(import::Options {
            source: log.clone(),
            output: output.clone(),
            redactor: Redactor::defaults(),
        })
        .map_err(|e| e.to_string())
        .and_then(|summary| {
            Tape::load(&output)
                .map(|t| (summary, t))
                .map_err(|e| e.to_string())
        });
        match result {
            Ok((summary, tape)) => {
                assert_eq!(summary.messages, tape.messages.len() as u64);
                messages += tape.messages.len();
            }
            Err(e) => failures.push(format!("{}: {e}", log.display())),
        }
    }
    eprintln!(
        "imported {} logs into {messages} messages in {:.1} s",
        logs.len() - failures.len(),
        started.elapsed().as_secs_f64()
    );
    assert!(
        failures.is_empty(),
        "failed imports:\n{}",
        failures.join("\n")
    );
    assert!(started.elapsed() < Duration::from_secs(120), "CI-ish time");
}
