use crate::config::McpServerConfig;
use crate::message::ToolSchema;
use crate::tools::{Tool, ToolContext, ToolResult};
use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

#[derive(Debug, Clone)]
pub struct McpTool {
    pub server_name: String,
    pub remote_name: String,
    pub command: String,
    pub args: Vec<String>,
    pub env: std::collections::BTreeMap<String, String>,
    pub description: String,
    pub parameters: Value,
    pub read_only_hint: bool,
}

impl McpTool {
    fn namespaced_name(server: &str, remote: &str) -> String {
        let mut name = format!("mcp_{}_{}", slug(server), slug(remote));
        name.truncate(64);
        name
    }

    pub fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: Self::namespaced_name(&self.server_name, &self.remote_name),
            description: self.description.clone(),
            parameters: self.parameters.clone(),
        }
    }
}

fn slug(value: &str) -> String {
    let mut out = String::new();
    for c in value.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('_') {
            out.push('_');
        }
    }
    let out = out.trim_matches('_');
    if out.is_empty() {
        "server".to_string()
    } else {
        out.to_string()
    }
}

fn spawn_server(server: &McpServerConfig) -> Result<std::process::Child> {
    let mut command = Command::new(&server.command);
    command.args(&server.args);
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .envs(&server.env);
    command
        .spawn()
        .with_context(|| format!("starting MCP server command '{}'", server.command))
}

fn write_json_line(stdin: &mut impl Write, value: &Value) -> Result<()> {
    serde_json::to_writer(&mut *stdin, value)?;
    stdin.write_all(b"\n")?;
    stdin.flush()?;
    Ok(())
}

fn read_response(stdout: &mut impl BufRead, expected_id: u64) -> Result<Value> {
    for _ in 0..1_000 {
        let mut line = String::new();
        if stdout.read_line(&mut line)? == 0 {
            return Err(anyhow!("MCP server closed stdout before replying"));
        }
        if line.trim().is_empty() {
            continue;
        }
        let value: Value = match serde_json::from_str(&line) {
            Ok(value) => value,
            Err(_) => continue,
        };
        if value.get("id").and_then(Value::as_u64) == Some(expected_id) {
            if let Some(error) = value.get("error") {
                return Err(anyhow!("MCP error: {}", error));
            }
            return Ok(value.get("result").cloned().unwrap_or(Value::Null));
        }
    }
    Err(anyhow!("MCP server did not reply to request {expected_id}"))
}

fn initialize(stdin: &mut impl Write, stdout: &mut impl BufRead) -> Result<()> {
    write_json_line(
        stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {"name": "d-agent", "version": env!("CARGO_PKG_VERSION")}
            }
        }),
    )?;
    read_response(stdout, 1)?;
    write_json_line(
        stdin,
        &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
    )?;
    Ok(())
}

pub fn discover(server_name: &str, server: &McpServerConfig) -> Vec<McpTool> {
    if !server.enabled {
        return Vec::new();
    }
    let mut child = match spawn_server(server) {
        Ok(child) => child,
        Err(err) => {
            eprintln!("d-agent: MCP server '{server_name}' unavailable: {err:#}");
            return Vec::new();
        }
    };
    let mut stdin = match child.stdin.take() {
        Some(stdin) => stdin,
        None => return Vec::new(),
    };
    let stdout = match child.stdout.take() {
        Some(stdout) => stdout,
        None => return Vec::new(),
    };
    let mut reader = BufReader::new(stdout);
    if let Err(err) = initialize(&mut stdin, &mut reader) {
        eprintln!("d-agent: MCP server '{server_name}' initialize failed: {err:#}");
        let _ = child.kill();
        return Vec::new();
    }
    if let Err(err) = write_json_line(
        &mut stdin,
        &json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{"cursor":null}}),
    ) {
        eprintln!("d-agent: MCP server '{server_name}' tools/list failed: {err:#}");
        let _ = child.kill();
        return Vec::new();
    }
    let result = match read_response(&mut reader, 2) {
        Ok(result) => result,
        Err(err) => {
            eprintln!("d-agent: MCP server '{server_name}' tools/list failed: {err:#}");
            let _ = child.kill();
            return Vec::new();
        }
    };
    let _ = child.kill();

    let mut tools = Vec::new();
    let mut names = HashSet::new();
    if let Some(items) = result.get("tools").and_then(Value::as_array) {
        for item in items {
            let Some(remote_name) = item.get("name").and_then(Value::as_str) else {
                continue;
            };
            if remote_name.trim().is_empty() {
                continue;
            }
            let namespaced = McpTool::namespaced_name(server_name, remote_name);
            if !names.insert(namespaced.clone()) {
                continue;
            }
            let description = item
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("MCP-provided tool")
                .to_string();
            let parameters = item
                .get("inputSchema")
                .cloned()
                .unwrap_or_else(|| json!({"type":"object","properties":{}}));
            let read_only_hint = item
                .get("annotations")
                .and_then(|annotations| annotations.get("readOnlyHint"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            tools.push(McpTool {
                server_name: server_name.to_string(),
                remote_name: remote_name.to_string(),
                command: server.command.clone(),
                args: server.args.clone(),
                env: server.env.clone(),
                description,
                parameters,
                read_only_hint,
            });
        }
    }
    tools
}

#[async_trait]
impl Tool for McpTool {
    fn schema(&self) -> ToolSchema {
        McpTool::schema(self)
    }

    fn toolset(&self) -> &'static str {
        "mcp"
    }

    fn read_only(&self) -> bool {
        self.read_only_hint
    }

    async fn execute(&self, args: Value, _ctx: &ToolContext) -> ToolResult {
        let tool = self.clone();
        let result = tokio::task::spawn_blocking(move || call_mcp_tool(&tool, args)).await;
        match result {
            Ok(Ok(output)) => output,
            Ok(Err(err)) => ToolResult::error(err.to_string()),
            Err(err) => ToolResult::error(format!("MCP task failed: {err}")),
        }
    }
}

fn call_mcp_tool(tool: &McpTool, args: Value) -> Result<ToolResult> {
    let server = McpServerConfig {
        enabled: true,
        command: tool.command.clone(),
        args: tool.args.clone(),
        env: tool.env.clone(),
    };
    let mut child = spawn_server(&server)?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| anyhow!("MCP stdin unavailable"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("MCP stdout unavailable"))?;
    let mut reader = BufReader::new(stdout);
    initialize(&mut stdin, &mut reader)?;
    write_json_line(
        &mut stdin,
        &json!({
            "jsonrpc":"2.0",
            "id":2,
            "method":"tools/call",
            "params":{"name":tool.remote_name,"arguments":args}
        }),
    )?;
    let result = read_response(&mut reader, 2)?;
    let _ = child.kill();
    let is_error = result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut text = Vec::new();
    if let Some(content) = result.get("content").and_then(Value::as_array) {
        for item in content {
            if let Some(part) = item.get("text").and_then(Value::as_str) {
                text.push(part.to_string());
            }
        }
    }
    let output = if text.is_empty() {
        serde_json::to_string_pretty(&result).unwrap_or_else(|_| result.to_string())
    } else {
        text.join("\n")
    };
    if is_error {
        Ok(ToolResult::error(output))
    } else {
        Ok(ToolResult::ok(output))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn mock_server() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mock-mcp.sh");
        std::fs::write(
            &path,
            r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2024-11-05","capabilities":{"tools":{}},"serverInfo":{"name":"mock","version":"1"}}}'
      ;;
    *'"method":"tools/list"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"lookup","description":"Look up a value","inputSchema":{"type":"object","properties":{"key":{"type":"string"}},"required":["key"],"additionalProperties":false},"annotations":{"readOnlyHint":true}}]}}'
      ;;
    *'"method":"tools/call"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"content":[{"type":"text","text":"mock-result"}],"isError":false}}'
      ;;
  esac
done
"#,
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&path).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&path, permissions).unwrap();
        (dir, path)
    }

    #[test]
    fn discovers_namespaced_read_only_mcp_tool() {
        let (_dir, path) = mock_server();
        let server = McpServerConfig {
            enabled: true,
            command: path.display().to_string(),
            args: Vec::new(),
            env: Default::default(),
        };
        let tools = discover("docs", &server);
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].remote_name, "lookup");
        assert_eq!(tools[0].schema().name, "mcp_docs_lookup");
        assert!(tools[0].read_only_hint);
    }

    #[test]
    fn calls_mcp_tool_over_stdio() {
        let (_dir, path) = mock_server();
        let tool = McpTool {
            server_name: "docs".into(),
            remote_name: "lookup".into(),
            command: path.display().to_string(),
            args: Vec::new(),
            env: Default::default(),
            description: "Look up a value".into(),
            parameters: json!({"type":"object"}),
            read_only_hint: true,
        };
        let result = call_mcp_tool(&tool, json!({"key":"answer"})).unwrap();
        assert!(!result.is_error);
        assert_eq!(result.output, "mock-result");
    }
}
