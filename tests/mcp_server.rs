//! End-to-end stdio test for `d-agent mcp serve`: initialize, list tools,
//! and call one tool over newline-delimited JSON-RPC.

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

fn d_agent_binary() -> std::path::PathBuf {
    if let Ok(path) = std::env::var("CARGO_BIN_EXE_d-agent") {
        return std::path::PathBuf::from(path);
    }
    let exe = std::env::current_exe().expect("test executable path");
    let deps = exe.parent().expect("test executable directory");
    let profile_dir = deps.parent().expect("target profile directory");
    profile_dir.join("d-agent")
}

#[test]
fn mcp_server_answers_the_stdio_protocol() {
    let home = TempDir::new().unwrap();
    let mut child = Command::new(d_agent_binary())
        .env("D_AGENT_HOME", home.path())
        .env("D_AGENT_LEARNING", "0")
        .env("NO_COLOR", "1")
        .env_remove("OPENAI_API_KEY")
        .env_remove("D_AGENT_PROVIDER")
        .env_remove("D_AGENT_MODEL")
        .args(["--provider", "ollama", "mcp", "serve"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn d-agent mcp serve");

    let mut stdin = child.stdin.take().expect("stdin");
    let stdout = child.stdout.take().expect("stdout");
    let mut reader = BufReader::new(stdout);

    let mut send = |value: Value| {
        writeln!(stdin, "{}", value).expect("write request");
        stdin.flush().expect("flush request");
    };
    let mut read = || -> Value {
        let mut line = String::new();
        let count = reader.read_line(&mut line).expect("read reply");
        assert!(count > 0, "server closed stdout before replying");
        serde_json::from_str(line.trim()).expect("valid JSON reply")
    };

    send(json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {"protocolVersion": "2024-11-05", "capabilities": {}}
    }));
    let init = read();
    assert_eq!(init["result"]["serverInfo"]["name"], "d-agent");

    send(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}));
    let list = read();
    let tools = list["result"]["tools"].as_array().unwrap();
    assert!(
        tools.iter().any(|t| t["name"] == "system_info"),
        "{tools:?}"
    );

    send(json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": {"name": "system_info", "arguments": {}}
    }));
    let call = read();
    assert_eq!(call["result"]["isError"], false, "{call}");
    let text = call["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("d-agent"), "{text}");

    drop(stdin);
    let _ = child.wait_timeout(Duration::from_secs(10));
}

/// Minimal `wait_timeout` without the crate: poll `try_wait`.
trait WaitTimeout {
    fn wait_timeout(
        &mut self,
        timeout: Duration,
    ) -> std::io::Result<Option<std::process::ExitStatus>>;
}

impl WaitTimeout for std::process::Child {
    fn wait_timeout(
        &mut self,
        timeout: Duration,
    ) -> std::io::Result<Option<std::process::ExitStatus>> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.try_wait()? {
                return Ok(Some(status));
            }
            if Instant::now() >= deadline {
                let _ = self.kill();
                return self.try_wait();
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
