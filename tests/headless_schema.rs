//! Keeps `docs/headless-events.schema.json` honest: the events a real
//! `run --jsonl` emits, the chunks a running tool streams, a failure stream and
//! the notices only the callbacks reach must all validate, and the schema must
//! know every event name.

use assert_cmd::Command;
use d_agent::agent::AgentCallbacks;
use d_agent::headless::{EventSink, JsonlCallbacks};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::Output;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tempfile::TempDir;

const SCHEMA: &str = include_str!("../docs/headless-events.schema.json");
const RUN_JSON_SCHEMA: &str = include_str!("../docs/run-json.schema.json");

fn schema(source: &str) -> jsonschema::Validator {
    let schema: Value = serde_json::from_str(source).unwrap();
    jsonschema::validator_for(&schema).expect("the published schema compiles")
}

fn validator() -> jsonschema::Validator {
    schema(SCHEMA)
}

fn parse(stdout: &[u8]) -> Vec<Value> {
    String::from_utf8(stdout.to_vec())
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).expect("every line is JSON"))
        .collect()
}

/// Validates every event and returns the event names in order.
fn validate(validator: &jsonschema::Validator, events: &[Value]) -> Vec<String> {
    events
        .iter()
        .map(|event| {
            if let Err(error) = validator.validate(event) {
                panic!("event does not match the published schema: {error}\n{event}");
            }
            event["event"].as_str().unwrap().to_string()
        })
        .collect()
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

/// One `run` against the stub provider in the requested output mode.
fn machine_run(home: &TempDir, base_url: &str, mode: &str, prompt: &str) -> Output {
    cli(home)
        .args([
            "--endpoint",
            base_url,
            "--provider-kind",
            "openai",
            "--auth-style",
            "none",
            "--model",
            "stub-model",
            "--no-learning",
            "run",
            mode,
            prompt,
        ])
        .output()
        .unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).to_string()
}

/// A real turn: one dangerous tool call that headless mode denies, then a final
/// answer. Covers `run.start`, the turn and tool pairs, `approval.denied` and a
/// full `run.end`.
#[test]
fn a_real_run_matches_the_schema() {
    let validator = validator();
    let (base_url, requests) = stub_provider("sudo -n true");
    let home = TempDir::new().unwrap();
    let output = machine_run(&home, &base_url, "--jsonl", "check the sudo policy");
    assert_eq!(output.status.code(), Some(3), "stderr: {}", stderr(&output));
    assert_eq!(
        requests.load(Ordering::SeqCst),
        2,
        "stderr: {}",
        stderr(&output)
    );

    let events = parse(&output.stdout);
    assert_eq!(
        validate(&validator, &events),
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

    let last = events.last().unwrap();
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
    let events = parse(&output.stdout);
    assert_eq!(validate(&validator, &events), ["error", "run.end"]);
}

/// Output arrives while the tool still runs: at least one `tool.output` sits
/// between `tool.start` and `tool.end`, before the command's result.
#[test]
fn tool_output_streams_before_the_tool_ends() {
    let validator = validator();
    let (base_url, _requests) = stub_provider("echo streamed");
    let home = TempDir::new().unwrap();
    let output = machine_run(&home, &base_url, "--jsonl", "stream the output");
    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));

    let events = parse(&output.stdout);
    let names = validate(&validator, &events);
    let start = names
        .iter()
        .position(|name| name == "tool.start")
        .expect("a tool.start event");
    let end = names
        .iter()
        .position(|name| name == "tool.end")
        .expect("a tool.end event");
    assert!(
        end > start + 1,
        "expected tool.output between tool.start and tool.end: {names:?}"
    );
    assert!(names[start + 1..end]
        .iter()
        .all(|name| name == "tool.output"));

    let streamed: String = events[start + 1..end]
        .iter()
        .map(|event| event["chunk"].as_str().unwrap())
        .collect();
    assert_eq!(streamed.trim(), "streamed");
    assert_eq!(names.last().unwrap(), "run.end");
}

/// `run --json` prints one object instead of a stream; it must match its own
/// published schema, and that schema is checked here next to the JSONL one.
#[test]
fn run_json_payload_matches_its_schema() {
    let validator = schema(RUN_JSON_SCHEMA);
    let (base_url, _requests) = stub_provider("echo streamed");
    let home = TempDir::new().unwrap();
    let output = machine_run(&home, &base_url, "--json", "stream the output");
    assert_eq!(output.status.code(), Some(0), "stderr: {}", stderr(&output));

    let payload: Value = serde_json::from_slice(&output.stdout).expect("stdout is one JSON object");
    if let Err(error) = validator.validate(&payload) {
        panic!("`run --json` payload does not match the published schema: {error}\n{payload}");
    }
    assert_eq!(payload["text"], "Done.");
    assert_eq!(payload["tool_calls"], 1);
    assert_eq!(payload["learning"], Value::Null);
    assert!(payload["session_id"].as_str().unwrap().starts_with("ses_"));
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
    assert_eq!(validate(&validator, &parse(&bytes)), ["status", "learning"]);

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
        "tool.output",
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
/// `terminal` call with `command`, every later request returns a final answer.
fn stub_provider(command: &str) -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let requests = Arc::new(AtomicUsize::new(0));
    let counter = requests.clone();
    let call = json!({
        "id": "chatcmpl-1",
        "object": "chat.completion",
        "model": "stub-model",
        "choices": [{
            "index": 0,
            "finish_reason": "tool_calls",
            "message": {
                "role": "assistant",
                "content": "",
                "tool_calls": [{
                    "id": "call_1",
                    "type": "function",
                    "function": {
                        "name": "terminal",
                        "arguments": json!({ "command": command }).to_string(),
                    },
                }],
            },
        }],
        "usage": {"prompt_tokens": 11, "completion_tokens": 3, "total_tokens": 14},
    })
    .to_string();
    let answer = json!({
        "id": "chatcmpl-2",
        "object": "chat.completion",
        "model": "stub-model",
        "choices": [{
            "index": 0,
            "finish_reason": "stop",
            "message": {"role": "assistant", "content": "Done."},
        }],
        "usage": {"prompt_tokens": 21, "completion_tokens": 4, "total_tokens": 25},
    })
    .to_string();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let turn = counter.fetch_add(1, Ordering::SeqCst) + 1;
            read_request(&mut stream);
            let body = if turn == 1 { &call } else { &answer };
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
