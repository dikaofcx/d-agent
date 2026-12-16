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
const PINNED_EVENTS_SCHEMA: &str = include_str!("../docs/schema/1/headless-events.schema.json");
const PINNED_RUN_JSON_SCHEMA: &str = include_str!("../docs/schema/1/run-json.schema.json");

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
        .enumerate()
        .map(|(index, event)| {
            if let Err(error) = validator.validate(event) {
                panic!("event does not match the published schema: {error}\n{event}");
            }
            assert_eq!(
                event["seq"],
                json!(index + 1),
                "seq must count from 1 in line order: {event}"
            );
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

    for event in &events {
        if matches!(
            event["event"].as_str(),
            Some("tool.start" | "tool.output" | "tool.end" | "approval.denied")
        ) {
            assert_eq!(event["call_id"], json!("call_1"), "{event}");
        }
    }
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
    let call_id = &events[start]["call_id"];
    assert_eq!(*call_id, json!("call_1"));
    assert!(events[start + 1..end]
        .iter()
        .all(|event| &event["call_id"] == call_id));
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

/// The pinned copies under `docs/schema/1/` are the URLs consumers rely on,
/// so they must stay byte-identical to the latest files and carry that URL.
#[test]
fn pinned_schemas_match_the_latest_ones() {
    assert_eq!(SCHEMA, PINNED_EVENTS_SCHEMA);
    assert_eq!(RUN_JSON_SCHEMA, PINNED_RUN_JSON_SCHEMA);
    for source in [PINNED_EVENTS_SCHEMA, PINNED_RUN_JSON_SCHEMA] {
        let schema: Value = serde_json::from_str(source).unwrap();
        assert!(
            schema["$id"].as_str().unwrap().contains("/docs/schema/1/"),
            "$id must name the immutable versioned URL: {}",
            schema["$id"]
        );
    }
}

/// SIGINT stops a blocked run with one terminal `run.cancelled` event, exit
/// 130 and no `run.end`, so the stream still validates end to end.
#[cfg(unix)]
fn d_agent_binary() -> std::path::PathBuf {
    if let Ok(path) = std::env::var("CARGO_BIN_EXE_d-agent") {
        return std::path::PathBuf::from(path);
    }
    // Fallback when tests are built outside cargo's env: derive from the
    // test executable (target/<profile>/deps/<test> -> target/<profile>/d-agent).
    let exe = std::env::current_exe().expect("test executable path");
    let deps = exe.parent().expect("test executable directory");
    let profile_dir = deps.parent().expect("target profile directory");
    profile_dir.join("d-agent")
}

#[cfg(unix)]
#[test]
fn a_cancelled_run_ends_with_one_terminal_event() {
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;

    let validator = validator();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        // Accept the provider request and never answer, so the run blocks.
        let held: Vec<TcpStream> = listener.incoming().flatten().collect();
        drop(held);
    });
    let home = TempDir::new().unwrap();
    let mut child = std::process::Command::new(d_agent_binary())
        .env("D_AGENT_HOME", home.path())
        .env("D_AGENT_LEARNING", "0")
        .env("NO_COLOR", "1")
        .env_remove("D_AGENT_PROVIDER")
        .env_remove("D_AGENT_MODEL")
        .env_remove("OPENAI_API_KEY")
        .env_remove("ANTHROPIC_API_KEY")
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
            "wait forever",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let mut reader = BufReader::new(child.stdout.take().unwrap());
    let mut events = Vec::new();
    let mut line = String::new();
    loop {
        line.clear();
        assert!(
            reader.read_line(&mut line).unwrap() > 0,
            "stream ended before run.start"
        );
        let event: Value = serde_json::from_str(line.trim()).unwrap();
        let is_start = event["event"] == "run.start";
        events.push(event);
        if is_start {
            break;
        }
    }

    let killed = std::process::Command::new("kill")
        .arg("-INT")
        .arg(child.id().to_string())
        .status()
        .unwrap();
    assert!(killed.success(), "could not send SIGINT");
    let code = child.wait().unwrap().code();
    loop {
        line.clear();
        if reader.read_line(&mut line).unwrap() == 0 {
            break;
        }
        events.push(serde_json::from_str(line.trim()).unwrap());
    }

    assert_eq!(code, Some(130));
    let names = validate(&validator, &events);
    assert_eq!(names.first().map(String::as_str), Some("run.start"));
    assert_eq!(names.last().map(String::as_str), Some("run.cancelled"));
    assert_eq!(
        names
            .iter()
            .filter(|name| *name == "run.cancelled" || *name == "run.end")
            .count(),
        1,
        "exactly one terminal event: {names:?}"
    );
    assert_eq!(events.last().unwrap()["signal"], json!("SIGINT"));
}

/// The notice events have no cheap end-to-end trigger, so they are produced
/// through the real emitters. Every other event is covered by the streams
/// above, and an event missing from the schema fails validation there.
#[test]
fn notice_events_match_the_schema() {
    let validator = validator();
    let (sink, buffer) = EventSink::buffer();
    let callbacks = JsonlCallbacks::new(sink);
    callbacks.on_status("compressed 12 messages");
    callbacks.on_learning("learning review — nothing saved.");
    let bytes = buffer.lock().unwrap().clone();
    assert_eq!(validate(&validator, &parse(&bytes)), ["status", "learning"]);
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
