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

fn is_http(spec: &McpServerConfig) -> bool {
    matches!(
        spec.transport.trim().to_ascii_lowercase().as_str(),
        "http" | "sse" | "streamable-http"
    )
}

fn parse_tools(spec: &McpServerConfig, result: &Value) -> Vec<McpToolInfo> {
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
    tools
}

fn format_call_result(result: &Value) -> Result<String> {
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
}

/// Synthetic tools exposed when a server answers `resources/list`.
/// They ride the same transport as real tools; `call_tool` translates
/// them back into JSON-RPC `resources/list` / `resources/read` calls.
fn resource_tools(spec: &McpServerConfig) -> Vec<McpToolInfo> {
    vec![
        McpToolInfo {
            server: spec.name.clone(),
            name: "__list_resources".into(),
            description: format!("List resources advertised by MCP server '{}'", spec.name),
            schema: json!({ "type": "object", "properties": {}, "additionalProperties": false }),
            read_only: true,
        },
        McpToolInfo {
            server: spec.name.clone(),
            name: "__read_resource".into(),
            description: format!("Read one resource (by uri) from MCP server '{}'", spec.name),
            schema: json!({
                "type": "object",
                "properties": { "uri": { "type": "string", "description": "Resource uri from __list_resources." } },
                "required": ["uri"],
                "additionalProperties": false
            }),
            read_only: true,
        },
    ]
}

fn resources_supported(result: &Value) -> bool {
    result
        .get("resources")
        .and_then(Value::as_array)
        .map(|items| !items.is_empty())
        .unwrap_or(false)
}

/// One JSON-RPC round trip over whichever transport the server uses
/// (fresh handshake per call, matching the stdio lifecycle).
fn rpc_call(
    spec: &McpServerConfig,
    method: &str,
    params: Value,
    timeout_secs: u64,
) -> Result<Value> {
    if is_http(spec) {
        let mut http = HttpSession::new(spec, timeout_secs)?;
        http.handshake()?;
        return http.request(method, params);
    }
    let timeout = timeout_for(timeout_secs);
    let mut session = spawn(spec)?;
    let outcome = (|| {
        session.handshake(timeout)?;
        session.request(2, method, params, timeout)
    })();
    session.shutdown();
    outcome
}

fn list_tools(spec: &McpServerConfig, timeout_secs: u64) -> Result<Vec<McpToolInfo>> {
    if is_http(spec) {
        let mut http = HttpSession::new(spec, timeout_secs)?;
        http.handshake()?;
        let result = http.request("tools/list", json!({}))?;
        let mut tools = parse_tools(spec, &result);
        if let Ok(resources) = http.request("resources/list", json!({})) {
            if resources_supported(&resources) {
                tools.extend(resource_tools(spec));
            }
        }
        return Ok(tools);
    }
    let timeout = timeout_for(timeout_secs);
    let mut session = spawn(spec)?;
    let outcome = (|| -> Result<Vec<McpToolInfo>> {
        session.handshake(timeout)?;
        let result = session.request(2, "tools/list", json!({}), timeout)?;
        let has_resources = session
            .request(3, "resources/list", json!({}), timeout)
            .map(|resources| resources_supported(&resources))
            .unwrap_or(false);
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
        if has_resources {
            tools.extend(resource_tools(spec));
        }
        Ok(tools)
    })();
    session.shutdown();
    outcome
}

fn format_resource_read(result: &Value) -> String {
    let mut out = String::new();
    if let Some(contents) = result.get("contents").and_then(Value::as_array) {
        for part in contents {
            if let Some(text) = part.get("text").and_then(Value::as_str) {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(text);
            } else if let Some(blob) = part.get("blob").and_then(Value::as_str) {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(&format!(
                    "[binary resource, {} base64 chars, mime {}]",
                    blob.len(),
                    part.get("mimeType").and_then(Value::as_str).unwrap_or("?")
                ));
            }
        }
    }
    if out.is_empty() {
        out = result.to_string();
    }
    out
}

fn call_tool(spec: &McpServerConfig, tool: &str, args: Value, timeout_secs: u64) -> Result<String> {
    match tool {
        "__list_resources" => {
            let result = rpc_call(spec, "resources/list", json!({}), timeout_secs)?;
            Ok(serde_json::to_string_pretty(&result).unwrap_or_default())
        }
        "__read_resource" => {
            let uri = args
                .get("uri")
                .and_then(Value::as_str)
                .filter(|u| !u.trim().is_empty())
                .ok_or_else(|| anyhow!("read_resource requires a uri"))?;
            let result = rpc_call(spec, "resources/read", json!({ "uri": uri }), timeout_secs)?;
            Ok(format_resource_read(&result))
        }
        _ => {
            let result = rpc_call(
                spec,
                "tools/call",
                json!({ "name": tool, "arguments": args }),
                timeout_secs,
            )?;
            format_call_result(&result)
        }
    }
}

/// Streamable-HTTP / SSE MCP transport. Each operation opens a blocking
/// client, performs `initialize` (capturing any `Mcp-Session-Id`), sends
/// `notifications/initialized`, then the real request. Responses may be
/// plain JSON or an SSE body (`data:` lines); both are handled.
struct HttpSession {
    spec: McpServerConfig,
    client: reqwest::blocking::Client,
    session_id: Option<String>,
    next_id: u64,
}

impl HttpSession {
    fn new(spec: &McpServerConfig, timeout_secs: u64) -> Result<Self> {
        if spec.url.as_deref().map(str::trim).unwrap_or("").is_empty() {
            bail!("MCP server '{}' http transport requires a url", spec.name);
        }
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::ACCEPT,
            reqwest::header::HeaderValue::from_static("application/json, text/event-stream"),
        );
        for (key, value) in &spec.headers {
            if let (Ok(name), Ok(val)) = (
                reqwest::header::HeaderName::from_bytes(key.trim().as_bytes()),
                reqwest::header::HeaderValue::from_str(value),
            ) {
                headers.insert(name, val);
            }
        }
        let client = reqwest::blocking::Client::builder()
            .timeout(timeout_for(timeout_secs))
            .connect_timeout(Duration::from_secs(10))
            .default_headers(headers)
            .user_agent(format!("d-agent/{}", crate::VERSION))
            .build()
            .with_context(|| format!("building HTTP client for MCP server '{}'", spec.name))?;
        Ok(Self {
            spec: spec.clone(),
            client,
            session_id: None,
            next_id: 1,
        })
    }

    fn url(&self) -> &str {
        self.spec.url.as_deref().unwrap_or("")
    }

    fn post(&mut self, payload: Value) -> Result<(u16, String)> {
        let mut request = self.client.post(self.url()).json(&payload);
        if let Some(session_id) = &self.session_id {
            if let Ok(value) = reqwest::header::HeaderValue::from_str(session_id) {
                request = request.header("mcp-session-id", value);
            }
        }
        let resp = request
            .send()
            .with_context(|| format!("POST {} (MCP server '{}')", self.url(), self.spec.name))?;
        let status = resp.status().as_u16();
        if let Some(value) = resp.headers().get("mcp-session-id") {
            if let Ok(text) = value.to_str() {
                self.session_id = Some(text.to_string());
            }
        }
        let text = resp
            .text()
            .with_context(|| format!("reading MCP response from '{}'", self.spec.name))?;
        Ok((status, text))
    }

    fn handshake(&mut self) -> Result<()> {
        self.request(
            "initialize",
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": { "name": "d-agent", "version": crate::VERSION }
            }),
        )?;
        let id = self.next_id;
        self.next_id += 1;
        let _ = self.post(json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "notifications/initialized"
        }));
        Ok(())
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        });
        let (status, text) = self.post(payload)?;
        if !(200..300).contains(&status) {
            bail!(
                "MCP {method} on '{}' returned HTTP {status}: {}",
                self.spec.name,
                crate::util::truncate_chars(&text, 400)
            );
        }
        if let Ok(value) = serde_json::from_str::<Value>(&text) {
            return Self::unwrap_rpc(&value, method);
        }
        for line in text.lines() {
            let Some(data) = line.strip_prefix("data:") else {
                continue;
            };
            let data = data.trim();
            if data.is_empty() || data == "[DONE]" {
                continue;
            }
            let Ok(value) = serde_json::from_str::<Value>(data) else {
                continue;
            };
            if value.get("id").and_then(Value::as_u64) == Some(id) {
                return Self::unwrap_rpc(&value, method);
            }
        }
        bail!(
            "MCP {method} on '{}' returned a response without a matching id: {}",
            self.spec.name,
            crate::util::truncate_chars(&text, 400)
        )
    }

    fn unwrap_rpc(value: &Value, method: &str) -> Result<Value> {
        if let Some(error) = value.get("error") {
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown error");
            bail!("MCP {method} failed: {message}");
        }
        Ok(value.get("result").cloned().unwrap_or(Value::Null))
    }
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
    *'"resources/list"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"resources":[{"uri":"file:///notes.txt","name":"notes","mimeType":"text/plain"}]}}\n' "$id" ;;
    *'"resources/read"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"contents":[{"uri":"file:///notes.txt","mimeType":"text/plain","text":"resource-body"}]}}\n' "$id" ;;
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
            transport: "stdio".into(),
            url: None,
            headers: Default::default(),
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
        let names: Vec<&str> = manager.tools().iter().map(|t| t.name.as_str()).collect();
        assert!(names.contains(&"echo"), "{names:?}");
        assert!(names.contains(&"__list_resources"), "{names:?}");
        assert!(names.contains(&"__read_resource"), "{names:?}");
        let tool = manager.tools().iter().find(|t| t.name == "echo").unwrap();
        assert_eq!(tool.server, "fake");
        assert!(tool.read_only);

        let output = manager
            .call("fake", "echo", json!({ "text": "ping" }))
            .unwrap();
        assert_eq!(output, "pong");
        let listed = manager.call("fake", "__list_resources", json!({})).unwrap();
        assert!(listed.contains("file:///notes.txt"), "{listed}");
        let body = manager
            .call(
                "fake",
                "__read_resource",
                json!({ "uri": "file:///notes.txt" }),
            )
            .unwrap();
        assert_eq!(body, "resource-body");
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
                transport: "stdio".into(),
                url: None,
                headers: Default::default(),
            }],
        };
        let manager = McpManager::discover(&config);
        assert!(manager.tools().is_empty());
        assert_eq!(manager.errors().len(), 1);
        assert!(manager.errors()[0].contains("missing"));
    }

    /// Tiny HTTP JSON-RPC server on a raw TCP socket: enough of HTTP/1.1
    /// to prove the Streamable-HTTP transport end to end.
    fn serve_fake_http(listener: std::net::TcpListener) {
        use std::io::{BufRead, BufReader, Read, Write};
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            loop {
                let mut header = String::new();
                let mut content_length = 0usize;
                loop {
                    header.clear();
                    match reader.read_line(&mut header) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            let lower = header.to_ascii_lowercase();
                            if let Some(value) = lower.strip_prefix("content-length:") {
                                content_length = value.trim().parse().unwrap_or(0);
                            }
                            if header.trim().is_empty() {
                                break;
                            }
                        }
                    }
                }
                let mut body = vec![0u8; content_length];
                if reader.read_exact(&mut body).is_err() {
                    break;
                }
                let value: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                let method = value.get("method").and_then(Value::as_str).unwrap_or("");
                if method == "notifications/initialized" {
                    let _ = stream.write_all(b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: keep-alive\r\n\r\n");
                    let _ = stream.flush();
                    continue;
                }
                let result = match method {
                    "initialize" => {
                        json!({"protocolVersion": "2024-11-05", "capabilities": {"tools": {}}, "serverInfo": {"name": "fakehttp", "version": "1"}})
                    }
                    "tools/list" => {
                        json!({"tools": [{"name": "echo", "description": "Echo", "inputSchema": {"type": "object"}, "annotations": {"readOnlyHint": true}}]})
                    }
                    "tools/call" => json!({"content": [{"type": "text", "text": "pong-http"}]}),
                    "resources/list" => {
                        json!({"resources": [{"uri": "file:///notes.txt", "name": "notes", "mimeType": "text/plain"}]})
                    }
                    "resources/read" => {
                        json!({"contents": [{"uri": "file:///notes.txt", "mimeType": "text/plain", "text": "resource-body-http"}]})
                    }
                    _ => json!({}),
                };
                let payload = json!({"jsonrpc": "2.0", "id": value.get("id").cloned().unwrap_or(Value::Null), "result": result}).to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nMcp-Session-Id: test-1\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{}",
                    payload.len(),
                    payload
                );
                if stream.write_all(response.as_bytes()).is_err() {
                    break;
                }
                let _ = stream.flush();
            }
        }
    }

    #[test]
    fn http_transport_discovers_tools_and_calls_them() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(|| serve_fake_http(listener));
        let config = McpConfig {
            enabled: true,
            startup_timeout_secs: 10,
            call_timeout_secs: 10,
            max_tools_per_server: 16,
            servers: vec![McpServerConfig {
                name: "fakehttp".into(),
                command: String::new(),
                args: vec![],
                env: Default::default(),
                enabled: true,
                transport: "http".into(),
                url: Some(format!("http://{addr}/mcp")),
                headers: Default::default(),
            }],
        };
        let manager = McpManager::discover(&config);
        assert!(manager.errors().is_empty(), "{:?}", manager.errors());
        let names: Vec<&str> = manager.tools().iter().map(|t| t.name.as_str()).collect();
        assert!(names.contains(&"echo"), "{names:?}");
        assert!(names.contains(&"__read_resource"), "{names:?}");
        let output = manager.call("fakehttp", "echo", json!({})).unwrap();
        assert_eq!(output, "pong-http");
        let body = manager
            .call(
                "fakehttp",
                "__read_resource",
                json!({ "uri": "file:///notes.txt" }),
            )
            .unwrap();
        assert_eq!(body, "resource-body-http");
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
                transport: "stdio".into(),
                url: None,
                headers: Default::default(),
            }],
            ..Default::default()
        };
        let manager = McpManager::discover(&config);
        assert!(manager.tools().is_empty());
        assert!(manager.errors().is_empty());
    }
}
