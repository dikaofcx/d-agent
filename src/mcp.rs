//! MCP (Model Context Protocol) stdio client.
//!
//! Configured servers are started once at agent creation to run the
//! `initialize` + `tools/list` handshake, then every discovered tool becomes a
//! normal [`crate::tools::Tool`] named `mcp__<server>__<tool>`. Executing a tool
//! starts a fresh server process, performs the handshake and calls `tools/call`,
//! so a crashed or wedged server can never poison the agent: the process is
//! killed at the end of every request.
//!
//! The transport is newline-delimited JSON-RPC 2.0 over stdin/stdout, as the
//! MCP stdio transport specifies. The learning reviewer never receives MCP
//! tools, so an autonomous review cannot reach the network or a database.

use crate::config::{McpConfig, McpServerConfig};
use crate::message::ToolSchema;
use crate::tools::{Tool, ToolContext, ToolResult};
use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const PROTOCOL_VERSION: &str = "2024-11-05";
const MAX_TOOL_NAME: usize = 64;

#[derive(Debug, Clone)]
pub struct McpToolInfo {
    pub server: String,
    pub name: String,
    pub description: String,
    pub schema: Value,
    pub read_only: bool,
}

/// Provider-safe tool name: `mcp__<server>__<tool>`, ASCII only.
pub fn exposed_name(server: &str, tool: &str) -> String {
    let mut name = format!("mcp__{}__{}", sanitize(server), sanitize(tool));
    name.truncate(MAX_TOOL_NAME);
    name
}

fn sanitize(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        out.push_str("tool");
    }
    out
}

/// Discovered servers and tools for one agent lifetime.
pub struct McpManager {
    cfg: McpConfig,
    tools: Vec<McpToolInfo>,
    errors: Vec<String>,
}

impl McpManager {
    /// Starts every enabled server once and records what it advertises. A
    /// failing server is reported and skipped; it never blocks the agent.
    pub fn discover(cfg: &McpConfig) -> Self {
        let mut manager = Self {
            cfg: cfg.clone(),
            tools: Vec::new(),
            errors: Vec::new(),
        };
        if !cfg.enabled {
            return manager;
        }
        for server in cfg.servers.iter().filter(|server| server.enabled) {
            match list_tools(server, cfg.startup_timeout_secs) {
                Ok(tools) => {
                    for tool in tools.into_iter().take(cfg.max_tools_per_server.max(1)) {
                        manager.tools.push(tool);
                    }
                }
                Err(err) => manager.errors.push(format!("{}: {err:#}", server.name)),
            }
        }
        manager
    }

    pub fn tools(&self) -> &[McpToolInfo] {
        &self.tools
    }

    pub fn errors(&self) -> &[String] {
        &self.errors
    }

    pub fn has_servers(&self) -> bool {
        !self.cfg.servers.is_empty()
    }

    /// Calls one remote tool. Blocks on the child process, so callers run it on
    /// a blocking thread.
    pub fn call(&self, server: &str, tool: &str, args: Value) -> Result<String> {
        let spec = self
            .cfg
            .servers
            .iter()
            .find(|spec| spec.name == server && spec.enabled)
            .ok_or_else(|| anyhow!("MCP server '{server}' is not configured or is disabled"))?;
        call_tool(spec, tool, args, self.cfg.call_timeout_secs)
    }
}

/// Discovers the configured servers and appends their tools to `tools`,
/// honoring `agent.toolsets` and `agent.disabled_tools`. Shared by the agent and
/// by `d-agent tools` so both report the same toolset.
pub fn attach(cfg: &crate::config::Config, tools: &mut crate::tools::ToolRegistry) {
    let allowed =
        cfg.agent.toolsets.is_empty() || cfg.agent.toolsets.iter().any(|toolset| toolset == "mcp");
    if !allowed || !cfg.mcp.enabled || cfg.mcp.servers.is_empty() {
        return;
    }
    let manager = Arc::new(McpManager::discover(&cfg.mcp));
    for error in manager.errors() {
        eprintln!("mcp: {error}");
    }
    for tool in mcp_tools(manager) {
        if cfg
            .agent
            .disabled_tools
            .iter()
            .any(|disabled| *disabled == tool.schema().name)
        {
            continue;
        }
        tools.add_tool(tool);
    }
}

/// Wraps every discovered MCP tool as a registry tool.
pub fn mcp_tools(manager: Arc<McpManager>) -> Vec<Arc<dyn Tool>> {
    manager
        .tools()
        .iter()
        .map(|info| {
            Arc::new(McpTool {
                manager: manager.clone(),
                info: info.clone(),
            }) as Arc<dyn Tool>
        })
        .collect()
}

pub struct McpTool {
    manager: Arc<McpManager>,
    info: McpToolInfo,
}

#[async_trait]
impl Tool for McpTool {
    fn schema(&self) -> ToolSchema {
        let description = if self.info.description.trim().is_empty() {
            format!(
                "MCP tool '{}' from server '{}'",
                self.info.name, self.info.server
            )
        } else {
            format!("[mcp:{}] {}", self.info.server, self.info.description)
        };
        ToolSchema::new(
            &exposed_name(&self.info.server, &self.info.name),
            &description,
            self.info.schema.clone(),
        )
    }

    fn toolset(&self) -> &'static str {
        "mcp"
    }

    fn read_only(&self) -> bool {
        self.info.read_only
    }

    async fn execute(&self, args: Value, _ctx: &ToolContext) -> ToolResult {
        let manager = self.manager.clone();
        let server = self.info.server.clone();
        let tool = self.info.name.clone();
        let result = tokio::task::spawn_blocking(move || manager.call(&server, &tool, args)).await;
        match result {
            Ok(Ok(output)) => ToolResult::ok(output),
            Ok(Err(err)) => ToolResult::error(format!("{err:#}")),
            Err(err) => ToolResult::error(format!("MCP call task failed: {err}")),
        }
    }
}

struct Session {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<String>,
    stderr: Arc<Mutex<String>>,
}

impl Session {
    fn send(&mut self, message: &Value) -> Result<()> {
        let line = serde_json::to_string(message)?;
        self.stdin.write_all(line.as_bytes())?;
        self.stdin.write_all(b"\n")?;
        self.stdin.flush()?;
        Ok(())
    }

    fn recv(&mut self, timeout: Duration) -> Result<Value> {
        let line = match self.lines.recv_timeout(timeout) {
            Ok(line) => line,
            Err(_) => {
                let stderr = self
                    .stderr
                    .lock()
                    .map(|buffer| buffer.clone())
                    .unwrap_or_default();
                let status = self
                    .child
                    .try_wait()
                    .ok()
                    .flatten()
                    .map(|status| format!(" (server exited: {status})"))
                    .unwrap_or_default();
                let detail = if stderr.trim().is_empty() {
                    String::new()
                } else {
                    format!(
                        "; stderr: {}",
                        crate::util::truncate_chars(stderr.trim(), 400)
                    )
                };
                bail!("timed out after {timeout:?} waiting for the MCP server{status}{detail}");
            }
        };
        serde_json::from_str(&line).with_context(|| {
            format!(
                "MCP server sent invalid JSON: {}",
                crate::util::truncate_chars(&line, 200)
            )
        })
    }

    fn request(
        &mut self,
        id: u64,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value> {
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        }))?;
        loop {
            let value = self.recv(timeout)?;
            if value.get("id").and_then(Value::as_u64) != Some(id) {
                // A notification or an unrelated response; keep waiting.
                continue;
            }
            if let Some(error) = value.get("error") {
                let message = error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown error");
                bail!("MCP {method} failed: {message}");
            }
            return Ok(value.get("result").cloned().unwrap_or(Value::Null));
        }
    }

    fn handshake(&mut self, timeout: Duration) -> Result<()> {
        self.request(
            1,
            "initialize",
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": { "name": "d-agent", "version": crate::VERSION }
            }),
            timeout,
        )?;
        self.send(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        }))
    }

    fn shutdown(mut self) {
        let _ = self.stdin.flush();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn spawn(spec: &McpServerConfig) -> Result<Session> {
    if spec.command.trim().is_empty() {
        bail!("MCP server '{}' has an empty command", spec.name);
    }
    let mut command = Command::new(spec.command.trim());
    command
        .args(&spec.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in &spec.env {
        command.env(key, value);
    }
    let mut child = command.spawn().with_context(|| {
        format!(
            "starting MCP server '{}' ({} not found or not executable)",
            spec.name,
            spec.command.trim()
        )
    })?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| anyhow!("MCP server '{}' has no stdin", spec.name))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("MCP server '{}' has no stdout", spec.name))?;
    let stderr = child.stderr.take();

    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let reader = BufReader::new(stdout);
        for line in reader.lines() {
            let Ok(line) = line else { break };
            if tx.send(line).is_err() {
                break;
            }
        }
    });

    let buffer = Arc::new(Mutex::new(String::new()));
    if let Some(stderr) = stderr {
        let buffer = buffer.clone();
        std::thread::spawn(move || {
            let reader = BufReader::new(stderr);
            for line in reader.lines().map_while(|line| line.ok()) {
                if let Ok(mut text) = buffer.lock() {
                    if text.len() < 4_000 {
                        text.push_str(&line);
                        text.push('\n');
                    }
                }
            }
        });
    }

    Ok(Session {
        child,
        stdin,
        lines: rx,
        stderr: buffer,
    })
}

fn timeout_for(seconds: u64) -> Duration {
    Duration::from_secs(seconds.max(1))
}

fn list_tools(spec: &McpServerConfig, timeout_secs: u64) -> Result<Vec<McpToolInfo>> {
    let timeout = timeout_for(timeout_secs);
    let mut session = spawn(spec)?;
    let outcome = (|| -> Result<Vec<McpToolInfo>> {
        session.handshake(timeout)?;
        let result = session.request(2, "tools/list", json!({}), timeout)?;
        let mut tools = Vec::new();
        for tool in result
            .get("tools")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
        {
            let name = tool
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            if name.is_empty() {
                continue;
            }
            let description = tool
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let schema = tool
                .get("inputSchema")
                .filter(|schema| schema.is_object())
                .cloned()
                .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
            let read_only = tool
                .pointer("/annotations/readOnlyHint")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            tools.push(McpToolInfo {
                server: spec.name.clone(),
                name,
                description,
                schema,
                read_only,
            });
        }
        Ok(tools)
    })();
    session.shutdown();
    outcome
}

fn call_tool(spec: &McpServerConfig, tool: &str, args: Value, timeout_secs: u64) -> Result<String> {
    let timeout = timeout_for(timeout_secs);
    let mut session = spawn(spec)?;
    let outcome = (|| -> Result<String> {
        session.handshake(timeout)?;
        let result = session.request(
            2,
            "tools/call",
            json!({ "name": tool, "arguments": args }),
            timeout,
        )?;
        let is_error = result
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mut text = String::new();
        for part in result
            .get("content")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
        {
            match part.get("type").and_then(Value::as_str) {
                Some("text") => {
                    if let Some(chunk) = part.get("text").and_then(Value::as_str) {
                        if !text.is_empty() {
                            text.push('\n');
                        }
                        text.push_str(chunk);
                    }
                }
                Some(other) => {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(&format!(
                        "[{other}] {}",
                        part.get("uri").and_then(Value::as_str).unwrap_or("")
                    ));
                }
                None => {}
            }
        }
        if text.trim().is_empty() {
            text = result.to_string();
        }
        if is_error {
            bail!("{text}");
        }
        Ok(text)
    })();
    session.shutdown();
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exposed_names_are_provider_safe() {
        assert_eq!(exposed_name("fs", "read file"), "mcp__fs__read_file");
        assert_eq!(
            exposed_name("github/server", "list:repos"),
            "mcp__github_server__list_repos"
        );
        let long = exposed_name("s", &"x".repeat(200));
        assert_eq!(long.len(), MAX_TOOL_NAME);
        assert!(long.is_ascii());
    }

    #[test]
    fn empty_names_still_produce_a_tool_name() {
        assert_eq!(exposed_name("", ""), "mcp__tool__tool");
    }

    #[cfg(unix)]
    fn fake_server(dir: &std::path::Path) -> McpServerConfig {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("fake-mcp.sh");
        std::fs::write(
            &path,
            r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"initialize"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2024-11-05","capabilities":{"tools":{}},"serverInfo":{"name":"fake","version":"0"}}}\n' "$id" ;;
    *'"tools/list"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"echo","description":"Echo text back","inputSchema":{"type":"object","properties":{"text":{"type":"string"}}},"annotations":{"readOnlyHint":true}}]}}\n' "$id" ;;
    *'"tools/call"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"pong"}]}}\n' "$id" ;;
  esac
done
"#,
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        McpServerConfig {
            name: "fake".into(),
            command: path.display().to_string(),
            args: vec![],
            env: Default::default(),
            enabled: true,
        }
    }

    #[cfg(unix)]
    #[test]
    fn discovers_tools_and_calls_them() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = McpConfig {
            enabled: true,
            startup_timeout_secs: 10,
            call_timeout_secs: 10,
            max_tools_per_server: 16,
            servers: vec![fake_server(tmp.path())],
        };
        let manager = McpManager::discover(&config);
        assert!(manager.errors().is_empty(), "{:?}", manager.errors());
        assert_eq!(manager.tools().len(), 1);
        let tool = &manager.tools()[0];
        assert_eq!(tool.name, "echo");
        assert_eq!(tool.server, "fake");
        assert!(tool.read_only);

        let output = manager
            .call("fake", "echo", json!({ "text": "ping" }))
            .unwrap();
        assert_eq!(output, "pong");
    }

    #[cfg(unix)]
    #[test]
    fn a_missing_binary_is_reported_not_fatal() {
        let config = McpConfig {
            enabled: true,
            startup_timeout_secs: 2,
            call_timeout_secs: 2,
            max_tools_per_server: 16,
            servers: vec![McpServerConfig {
                name: "missing".into(),
                command: "/nonexistent/mcp-server-binary".into(),
                args: vec![],
                env: Default::default(),
                enabled: true,
            }],
        };
        let manager = McpManager::discover(&config);
        assert!(manager.tools().is_empty());
        assert_eq!(manager.errors().len(), 1);
        assert!(manager.errors()[0].contains("missing"));
    }

    #[test]
    fn disabled_config_discovers_nothing() {
        let config = McpConfig {
            enabled: false,
            servers: vec![McpServerConfig {
                name: "fake".into(),
                command: "/bin/true".into(),
                args: vec![],
                env: Default::default(),
                enabled: true,
            }],
            ..Default::default()
        };
        let manager = McpManager::discover(&config);
        assert!(manager.tools().is_empty());
        assert!(manager.errors().is_empty());
    }
}
