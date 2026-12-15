//! Headless JSONL mode.
//!
//! `d-agent run --jsonl` writes one typed JSON event per line to stdout and
//! nothing else. Agents and scripts consume the stream incrementally; the
//! final `run.end` event carries the answer, usage and outcome.
//!
//! The schema is versioned (`schema: 1`). Fields may be added inside events,
//! but an existing event name, field or exit code never changes meaning.

use crate::agent::AgentCallbacks;
use crate::tools::Approver;
use crate::util::{now_rfc3339, truncate_chars};
use serde_json::{json, Map, Value};
use std::io::{self, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// The turn finished and the final answer is in `run.end`.
pub const EXIT_OK: i32 = 0;
/// The run failed: provider error, tool failure, budget or empty answer.
pub const EXIT_ERROR: i32 = 1;
/// Invalid command line (clap's own usage errors).
pub const EXIT_USAGE: i32 = 2;
/// The turn finished, but at least one tool required approval and was denied
/// because headless mode has nobody to ask.
pub const EXIT_APPROVAL_DENIED: i32 = 3;
/// A run stopped by SIGINT (Ctrl-C): 128 + 2.
pub const EXIT_CANCELLED: i32 = 130;
/// A run stopped by SIGTERM: 128 + 15.
pub const EXIT_TERMINATED: i32 = 143;

pub const SCHEMA: u64 = 1;

/// Tool output larger than this is truncated in `tool.end` to keep streams
/// readable. The agent itself still sees the complete output.
const MAX_EVENT_OUTPUT_CHARS: usize = 64 * 1024;

/// Writes newline-delimited JSON events. Cloning the handle is cheap; the
/// writer is locked per event so interleaved tools cannot corrupt a line.
#[derive(Clone)]
pub struct EventSink {
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    session: Arc<Mutex<Option<String>>>,
    seq: Arc<AtomicUsize>,
}

impl EventSink {
    pub fn new(writer: Box<dyn Write + Send>) -> Self {
        Self {
            writer: Arc::new(Mutex::new(writer)),
            session: Arc::new(Mutex::new(None)),
            seq: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// An in-memory sink plus the buffer it writes to, for tests.
    pub fn buffer() -> (Self, Arc<Mutex<Vec<u8>>>) {
        let buffer = Arc::new(Mutex::new(Vec::new()));
        let sink = Self::new(Box::new(BufferWriter(buffer.clone())));
        (sink, buffer)
    }

    pub fn stdout() -> Self {
        Self::new(Box::new(io::stdout()))
    }

    pub fn set_session(&self, session_id: &str) {
        *self.session.lock().unwrap_or_else(|e| e.into_inner()) = Some(session_id.to_string());
    }

    /// Emits one event. `fields` must be a JSON object; `schema`, `event`,
    /// `ts`, `seq` and the session id are added here so every line agrees.
    pub fn emit(&self, event: &str, fields: Value) {
        let mut object = Map::new();
        object.insert("schema".into(), json!(SCHEMA));
        object.insert("event".into(), json!(event));
        object.insert("ts".into(), json!(now_rfc3339()));
        if let Some(session) = self
            .session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            object.insert("session_id".into(), json!(session));
        }
        for (key, value) in object_fields(fields) {
            object.insert(key, value);
        }
        // `seq` counts from 1 and is assigned under the writer lock, so line
        // order and sequence order agree even when a tool emits concurrently.
        let mut guard = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        let seq = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        object.insert("seq".into(), json!(seq));
        if serde_json::to_writer(&mut *guard, &Value::Object(object)).is_ok() {
            let _ = guard.write_all(b"\n");
            let _ = guard.flush();
        }
    }

    pub fn error(&self, kind: &str, message: impl Into<String>) {
        self.emit("error", json!({ "kind": kind, "message": message.into() }));
    }

    pub fn run_end(&self, status: &str, fields: Value) {
        let mut object = object_fields(fields);
        object.insert("status".into(), json!(status));
        self.emit("run.end", Value::Object(object));
    }
}

/// Makes `run --jsonl` end its stream on SIGINT or SIGTERM with one terminal
/// `run.cancelled` event and exit 130 or 143, instead of closing mid-line.
/// The sink writes and flushes each line under one lock, so the event is on
/// stdout before the process exits.
pub fn install_cancel_handler(sink: EventSink) {
    // Create the signal streams synchronously: registration happens now,
    // before `run.start` is emitted, so a signal arriving immediately
    // after it cannot hit the default disposition. The spawned task only
    // waits for delivery (the driver buffers into the pipe meanwhile).
    #[cfg(unix)]
    let streams = {
        use tokio::signal::unix::{signal, SignalKind};
        match (
            signal(SignalKind::interrupt()),
            signal(SignalKind::terminate()),
        ) {
            (Ok(interrupt), Ok(terminate)) => Some((interrupt, terminate)),
            _ => None,
        }
    };
    tokio::spawn(async move {
        #[cfg(unix)]
        let (signal, code) = {
            let Some((mut interrupt, mut terminate)) = streams else {
                return;
            };
            tokio::select! {
                _ = interrupt.recv() => ("SIGINT", EXIT_CANCELLED),
                _ = terminate.recv() => ("SIGTERM", EXIT_TERMINATED),
            }
        };
        #[cfg(not(unix))]
        let (signal, code) = {
            let _ = tokio::signal::ctrl_c().await;
            ("SIGINT", EXIT_CANCELLED)
        };
        sink.emit("run.cancelled", json!({ "signal": signal }));
        std::process::exit(code);
    });
}

/// Event fields are always a JSON object; anything else is a programming bug.
fn object_fields(fields: Value) -> Map<String, Value> {
    match fields {
        Value::Object(fields) => fields,
        other => {
            debug_assert!(false, "event fields must be a JSON object: {other}");
            Map::new()
        }
    }
}

struct BufferWriter(Arc<Mutex<Vec<u8>>>);

impl Write for BufferWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Tool arguments arrive as the model's JSON string. Emit parsed JSON when it
/// is valid so consumers never parse twice, and the raw string when it is not.
pub fn tool_arguments(raw: &str) -> Value {
    serde_json::from_str(raw).unwrap_or_else(|_| json!(raw))
}

/// Returns `(output, truncated)`.
pub fn truncate_output(output: &str) -> (String, bool) {
    if output.chars().count() <= MAX_EVENT_OUTPUT_CHARS {
        return (output.to_string(), false);
    }
    (truncate_chars(output, MAX_EVENT_OUTPUT_CHARS), true)
}

/// Streams agent activity as JSONL. Text deltas and reasoning are not repeated
/// here: `tool.end` and `run.end` carry what a machine needs.
pub struct JsonlCallbacks {
    sink: EventSink,
}

impl JsonlCallbacks {
    pub fn new(sink: EventSink) -> Self {
        Self { sink }
    }
}

impl AgentCallbacks for JsonlCallbacks {
    fn on_turn_start(&self, index: usize) {
        self.sink.emit("turn.start", json!({ "turn": index }));
    }

    fn on_turn_end(&self, index: usize, tool_calls: usize) {
        self.sink.emit(
            "turn.end",
            json!({ "turn": index, "tool_calls": tool_calls }),
        );
    }

    fn on_tool_start(&self, call_id: &str, name: &str, args: &str) {
        self.sink.emit(
            "tool.start",
            json!({
                "call_id": call_id,
                "name": name,
                "arguments": tool_arguments(args),
            }),
        );
    }

    fn on_tool_result(&self, call_id: &str, name: &str, output: &str, is_error: bool) {
        let (output, truncated) = truncate_output(output);
        self.sink.emit(
            "tool.end",
            json!({
                "call_id": call_id,
                "name": name,
                "is_error": is_error,
                "output": output,
                "output_truncated": truncated,
            }),
        );
    }

    fn on_status(&self, text: &str) {
        self.sink.emit("status", json!({ "text": text }));
    }

    fn on_learning(&self, text: &str) {
        self.sink.emit("learning", json!({ "text": text }));
    }
}

/// Streams tool output as `tool.output` events while a tool is still running.
pub struct JsonlToolOutput {
    sink: EventSink,
}

impl JsonlToolOutput {
    pub fn new(sink: EventSink) -> Self {
        Self { sink }
    }
}

impl crate::tools::ToolOutput for JsonlToolOutput {
    fn chunk(&self, call_id: &str, tool: &str, chunk: &str) {
        self.sink.emit(
            "tool.output",
            json!({ "call_id": call_id, "name": tool, "chunk": chunk }),
        );
    }
}

/// Headless mode cannot ask a human. Every approval request is denied and
/// recorded; `--yolo` (or `security.approval_mode = "never"`) skips the
/// approver entirely.
pub struct DenyApprover {
    sink: EventSink,
    denied: Arc<AtomicUsize>,
}

impl DenyApprover {
    pub fn new(sink: EventSink, denied: Arc<AtomicUsize>) -> Self {
        Self { sink, denied }
    }
}

impl Approver for DenyApprover {
    fn approve(&self, call_id: &str, prompt: &str) -> bool {
        self.sink.emit(
            "approval.denied",
            json!({
                "call_id": call_id,
                "prompt": prompt,
                "reason": "headless mode has no interactive approver; pass --yolo to allow",
            }),
        );
        self.denied.fetch_add(1, Ordering::Relaxed);
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn lines(buffer: &Arc<Mutex<Vec<u8>>>) -> Vec<Value> {
        let bytes = buffer.lock().unwrap().clone();
        String::from_utf8(bytes)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[test]
    fn event_lines_are_objects_with_schema_kind_and_session() {
        let (sink, buffer) = EventSink::buffer();
        sink.set_session("sess_1");
        sink.emit("tool.start", json!({ "name": "terminal" }));
        sink.emit("tool.end", json!({ "name": "terminal" }));
        let lines = lines(&buffer);
        assert_eq!(lines.len(), 2);
        let event = &lines[0];
        assert_eq!(event["schema"], json!(SCHEMA));
        assert_eq!(event["event"], json!("tool.start"));
        assert_eq!(event["session_id"], json!("sess_1"));
        assert!(event["ts"].as_str().is_some_and(|ts| ts.contains('T')));
        assert_eq!(lines[0]["seq"], json!(1));
        assert_eq!(lines[1]["seq"], json!(2));
    }

    #[test]
    fn tool_arguments_parse_json_and_keep_raw_strings() {
        assert_eq!(
            tool_arguments(r#"{"cmd":"cargo test"}"#)["cmd"],
            "cargo test"
        );
        assert_eq!(tool_arguments("not json"), json!("not json"));
    }

    #[test]
    fn large_output_is_truncated_and_flagged() {
        let big = "é".repeat(MAX_EVENT_OUTPUT_CHARS + 10);
        let (output, truncated) = truncate_output(&big);
        assert!(truncated);
        assert!(output.starts_with('é'));
        assert!(output.ends_with("… [truncated]"));
        let (small, truncated) = truncate_output("ok");
        assert_eq!((small.as_str(), truncated), ("ok", false));
    }

    #[test]
    fn deny_approver_records_denial() {
        let (sink, buffer) = EventSink::buffer();
        let denied = Arc::new(AtomicUsize::new(0));
        let approver = DenyApprover::new(sink, denied.clone());
        assert!(!approver.approve("call_1", "Run this command?"));
        assert_eq!(denied.load(Ordering::Relaxed), 1);
        let lines = lines(&buffer);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["event"], json!("approval.denied"));
        assert_eq!(lines[0]["call_id"], json!("call_1"));
        assert!(lines[0]["reason"].as_str().unwrap().contains("--yolo"));
    }

    #[test]
    fn callbacks_emit_turn_and_tool_events() {
        let (sink, buffer) = EventSink::buffer();
        let callbacks = JsonlCallbacks::new(sink);
        callbacks.on_turn_start(1);
        callbacks.on_tool_start("call_1", "terminal", r#"{"cmd":"ls"}"#);
        callbacks.on_tool_result("call_1", "terminal", "file.txt", false);
        callbacks.on_turn_end(1, 1);
        let lines = lines(&buffer);
        let names: Vec<&str> = lines
            .iter()
            .map(|event| event["event"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            vec!["turn.start", "tool.start", "tool.end", "turn.end"]
        );
        assert_eq!(lines[1]["arguments"]["cmd"], "ls");
        assert_eq!(lines[1]["call_id"], json!("call_1"));
        assert_eq!(lines[2]["call_id"], json!("call_1"));
        assert_eq!(lines[3]["tool_calls"], 1);
    }
}
