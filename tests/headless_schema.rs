//! Keeps `docs/headless-events.schema.json` honest: the events a real
//! `run --jsonl` emits, a failure stream, and the notices only the callbacks
//! reach must all validate, and the schema must know every event name.

use assert_cmd::Command;
use d_agent::agent::AgentCallbacks;
use d_agent::headless::{EventSink, JsonlCallbacks};
use serde_json::Value;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tempfile::TempDir;

const SCHEMA: &str = include_str!("../docs/headless-events.schema.json");

fn validator() -> jsonschema::Validator {
    let schema: Value = serde_json::from_str(SCHEMA).unwrap();
    jsonschema::validator_for(&schema).expect("the published schema compiles")
}

/// Validates every line and returns the event names in order.
fn validate(validator: &jsonschema::Validator, stdout: &[u8]) -> Vec<String> {
    let text = String::from_utf8(stdout.to_vec()).unwrap();
    let mut names = Vec::new();
    for line in text.lines() {
        let event: Value = serde_json::from_str(line).expect("every line is JSON");
        if let Err(error) = validator.validate(&event) {
            panic!("event does not match the published schema: {error}\n{line}");
        }
        names.push(event["event"].as_str().unwrap().to_string());
    }
    names
}

fn cli(home: &TempDir) -> Command {
    let mut cmd = Command::cargo_bin("d-agent").unwrap();
    cmd.env("D_AGENT_HOME", home.path())
        .env("D_AGENT_LEARNING", "0")
        .env("NO_COLOR", "1")
        .env_remove("D_AGENT_PROVIDER")
        .env_remove("D_AGENT_MODEL")
        .env_remove("OPENAI_API_KEY")
        .env_remove("ANTHROPIC_API_KEY");
    cmd
}

/// A real turn: one dangerous tool call that headless mode denies, then a final
/// answer. Covers `run.start`, the turn and tool pairs, `approval.denied` and a
/// full `run.end`.
#[test]
fn a_real_run_matches_the_schema() {
    let validator = validator();
    let (base_url, requests) = stub_provider();
    let home = TempDir::new().unwrap();
    let output = cli(&home)
        .args([
            "--endpoint",
            &base_url,
            "--provider-kind",
            "openai",
            "--auth-style",
            "none",
            "--model",
            "stub-model",
            "--no-learning",
            "run",
            "--jsonl",
            "check the sudo policy",
        ])
        .output()
        .unwrap();

    let stdout = output.stdout.clone();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    assert_eq!(output.status.code(), Some(3), "stderr: {stderr}");
    assert_eq!(requests.load(Ordering::SeqCst), 2, "stderr: {stderr}");

    let events = validate(&validator, &stdout);
    assert_eq!(
        events,
        [
            "run.start",
            "turn.start",
            "tool.start",
            "approval.denied",
            "tool.end",
            "turn.end",
            "turn.start",
            "turn.end",
            "run.end",
        ]
    );

    let last: Value =
        serde_json::from_str(String::from_utf8(stdout).unwrap().lines().last().unwrap()).unwrap();
    assert_eq!(last["status"], "denied");
    assert_eq!(last["approvals_denied"], 1);
    assert_eq!(last["text"], "Done.");
}

/// A failure before a session exists: one `error` and one `run.end`, without
/// `session_id`, `text` or usage.
#[test]
fn a_failure_stream_matches_the_schema() {
    let validator = validator();
    let home = TempDir::new().unwrap();
    let output = cli(&home)
        .args([
            "--provider",
            "ollama",
            "run",
            "--session",
            "ses_missing",
            "--jsonl",
            "hi",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(validate(&validator, &output.stdout), ["error", "run.end"]);
}

/// The remaining events have no cheap end-to-end trigger, so they are produced
/// through the real emitters. The union check fails when an event is added to
/// the code but not to the published schema, or the other way round.
#[test]
fn every_event_name_is_in_the_schema() {
    let validator = validator();
    let (sink, buffer) = EventSink::buffer();
    let callbacks = JsonlCallbacks::new(sink);
    callbacks.on_status("compressed 12 messages");
    callbacks.on_learning("learning review — nothing saved.");
    let bytes = buffer.lock().unwrap().clone();
    assert_eq!(validate(&validator, &bytes), ["status", "learning"]);

    let schema: Value = serde_json::from_str(SCHEMA).unwrap();
    let mut documented: Vec<String> = schema["properties"]["event"]["enum"]
        .as_array()
        .unwrap()
        .iter()
        .map(|name| name.as_str().unwrap().to_string())
        .collect();
    documented.sort();
    let mut known = vec![
        "run.start",
        "turn.start",
        "tool.start",
        "tool.end",
        "approval.denied",
        "status",
        "learning",
        "turn.end",
        "error",
        "run.end",
    ];
    known.sort();
    assert_eq!(documented, known);
}

/// A minimal OpenAI-compatible endpoint: the first request asks for a
/// dangerous `terminal` call, every later request returns a final answer.
fn stub_provider() -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let requests = Arc::new(AtomicUsize::new(0));
    let counter = requests.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let turn = counter.fetch_add(1, Ordering::SeqCst) + 1;
            read_request(&mut stream);
            let body = if turn == 1 {
                r#"{"id":"chatcmpl-1","object":"chat.completion","model":"stub-model","choices":[{"index":0,"finish_reason":"tool_calls","message":{"role":"assistant","content":"","tool_calls":[{"id":"call_1","type":"function","function":{"name":"terminal","arguments":"{\"command\":\"sudo -n true\"}"}}]}}],"usage":{"prompt_tokens":11,"completion_tokens":3,"total_tokens":14}}"#
            } else {
                r#"{"id":"chatcmpl-2","object":"chat.completion","model":"stub-model","choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":"Done."}}],"usage":{"prompt_tokens":21,"completion_tokens":4,"total_tokens":25}}"#
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        }
    });
    (base_url, requests)
}

/// Reads one HTTP request, headers and body, so the client never sees a reset.
fn read_request(stream: &mut TcpStream) {
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    let mut body_start = None;
    let mut expected = 0usize;
    loop {
        if let Some(start) = body_start {
            if raw.len() >= start + expected {
                return;
            }
        }
        let read = stream.read(&mut buf).unwrap_or(0);
        if read == 0 {
            return;
        }
        raw.extend_from_slice(&buf[..read]);
        if body_start.is_none() {
            if let Some(pos) = raw.windows(4).position(|window| window == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&raw[..pos]).to_ascii_lowercase();
                expected = head
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length:"))
                    .and_then(|value| value.trim().parse().ok())
                    .unwrap_or(0);
                body_start = Some(pos + 4);
            }
        }
    }
}
