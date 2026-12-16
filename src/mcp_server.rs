//! MCP server mode: exposes D Agent's tools to other MCP clients over
//! stdio (newline-delimited JSON-RPC 2.0). One server process owns a
//! dedicated session so tool calls keep their todos and audit trail.
//!
//! Supported methods: `initialize`, `notifications/initialized`,
//! `tools/list`, `tools/call`. Dangerous tools follow the normal approval
//! policy; `d-agent mcp serve --yolo` disables approvals for trusted
//! integrations.

use crate::config::{ApprovalMode, Config};
use crate::message::{ToolCall, ToolSchema};
use crate::paths::Paths;
use crate::session::SessionStore;
use crate::tools::{ToolContext, ToolRegistry};
use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const SERVER_NAME: &str = "d-agent";
const PROTOCOL_VERSION: &str = "2024-11-05";

fn tool_descriptor(schema: &ToolSchema) -> Value {
    json!({
        "name": schema.name,
        "description": schema.description,
        "inputSchema": schema.parameters,
    })
}

fn rpc_result(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {"code": code, "message": message}
    })
}

/// Handles one JSON-RPC message. `None` means "notification, no reply".
async fn handle_message(
    message: &Value,
    registry: &ToolRegistry,
    ctx: &ToolContext,
) -> Option<Value> {
    let id = message.get("id").cloned().unwrap_or(Value::Null);
    let method = message.get("method").and_then(Value::as_str).unwrap_or("");
    let is_notification = message.get("id").is_none();
    match method {
        "initialize" => Some(rpc_result(
            id,
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {"tools": {}},
                "serverInfo": {"name": SERVER_NAME, "version": crate::VERSION},
            }),
        )),
        "notifications/initialized" => None,
        "ping" => Some(rpc_result(id, json!({}))),
        "tools/list" => {
            let tools: Vec<Value> = registry.schemas().iter().map(tool_descriptor).collect();
            Some(rpc_result(id, json!({"tools": tools})))
        }
        "tools/call" => {
            let params = message.get("params").cloned().unwrap_or(Value::Null);
            let name = params
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if name.is_empty() {
                return Some(rpc_error(id, -32602, "tools/call requires a tool name"));
            }
            let arguments = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let call = ToolCall {
                id: format!(
                    "mcp_{}",
                    crate::util::new_id("call").trim_start_matches("call_")
                ),
                name: name.to_string(),
                arguments: arguments.to_string(),
            };
            let result = registry.execute(&call, ctx).await;
            Some(rpc_result(
                id,
                json!({
                    "content": [{"type": "text", "text": result.output}],
                    "isError": result.is_error,
                }),
            ))
        }
        "" if is_notification => None,
        other => Some(rpc_error(id, -32601, &format!("method not found: {other}"))),
    }
}

/// Runs the stdio server until stdin closes.
pub async fn serve(cfg: Config, paths: Paths, yolo: bool) -> Result<()> {
    let mut cfg = cfg;
    if yolo {
        cfg.security.approval_mode = ApprovalMode::Never;
    }
    let cfg = Arc::new(cfg);
    let sessions = Arc::new(SessionStore::open(&paths.state_db())?);
    let cwd = std::env::current_dir().unwrap_or_else(|_| paths.root.clone());
    let session = sessions
        .create_session(
            "MCP server",
            &cfg.agent.model,
            &cfg.agent.provider,
            &cwd,
            "mcp",
            None,
        )
        .context("creating the MCP server session")?;
    let memory = Arc::new(Mutex::new(crate::memory::MemoryStore::load(
        paths.clone(),
        cfg.memory.clone(),
    )));
    let skills = Arc::new(crate::skills::SkillsStore::new(
        paths.clone(),
        cfg.skills.clone(),
    ));
    skills.seed_bundled().ok();
    let mut registry = ToolRegistry::standard(&cfg);
    crate::mcp::attach(&cfg, &mut registry);
    let ctx = ToolContext {
        paths: paths.clone(),
        cwd,
        session_id: session.id.clone(),
        cfg: cfg.clone(),
        viewed_skills: Arc::new(Mutex::new(Default::default())),
        sessions,
        memory,
        skills,
        todos: Arc::new(Mutex::new(Vec::new())),
        autonomous: false,
        interactive: false,
        approver: None,
        delegate: None,
        output: None,
        call_id: None,
        providers: crate::provider::build_chain(&cfg, None).ok().map(Arc::new),
    };

    eprintln!(
        "{SERVER_NAME} MCP server {} ready on stdio ({} tools, approval mode {:?})",
        crate::VERSION,
        registry.names().len(),
        cfg.security.approval_mode
    );
    let stdin = tokio::io::stdin();
    let mut lines = BufReader::new(stdin).lines();
    let mut stdout = tokio::io::stdout();
    while let Some(line) = lines.next_line().await.context("reading stdin")? {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let value: Value = match serde_json::from_str(line) {
            Ok(value) => value,
            Err(err) => {
                let reply = rpc_error(Value::Null, -32700, &format!("invalid JSON: {err}"));
                write_reply(&mut stdout, &reply).await?;
                continue;
            }
        };
        if let Some(reply) = handle_message(&value, &registry, &ctx).await {
            write_reply(&mut stdout, &reply).await?;
        }
    }
    Ok(())
}

async fn write_reply(stdout: &mut tokio::io::Stdout, reply: &Value) -> Result<()> {
    let line = serde_json::to_string(reply)?;
    stdout
        .write_all(line.as_bytes())
        .await
        .context("writing stdout")?;
    stdout.write_all(b"\n").await.context("writing newline")?;
    stdout.flush().await.context("flushing stdout")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn context(home: &TempDir) -> ToolContext {
        let paths = Paths::discover(Some(home.path().to_path_buf()), None).unwrap();
        let cfg = Arc::new(Config::defaults());
        let sessions = Arc::new(SessionStore::open(&paths.state_db()).unwrap());
        let session = sessions
            .create_session("t", "m", "p", home.path(), "mcp", None)
            .unwrap();
        let memory = Arc::new(Mutex::new(crate::memory::MemoryStore::load(
            paths.clone(),
            cfg.memory.clone(),
        )));
        let skills = Arc::new(crate::skills::SkillsStore::new(
            paths.clone(),
            cfg.skills.clone(),
        ));
        ToolContext {
            paths,
            cwd: home.path().to_path_buf(),
            session_id: session.id,
            cfg,
            viewed_skills: Arc::new(Mutex::new(Default::default())),
            sessions,
            memory,
            skills,
            todos: Arc::new(Mutex::new(Vec::new())),
            autonomous: false,
            interactive: false,
            approver: None,
            delegate: None,
            output: None,
            call_id: None,
            providers: None,
        }
    }

    #[tokio::test]
    async fn initialize_and_list_tools() {
        let home = TempDir::new().unwrap();
        let ctx = context(&home);
        let registry = ToolRegistry::standard(&ctx.cfg);
        let init = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {"protocolVersion": PROTOCOL_VERSION, "capabilities": {}}
        });
        let reply = handle_message(&init, &registry, &ctx).await.unwrap();
        assert_eq!(reply["result"]["serverInfo"]["name"], "d-agent");
        assert_eq!(reply["result"]["protocolVersion"], PROTOCOL_VERSION);

        let list = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"});
        let reply = handle_message(&list, &registry, &ctx).await.unwrap();
        let tools = reply["result"]["tools"].as_array().unwrap();
        assert!(
            tools.iter().any(|t| t["name"] == "system_info"),
            "{tools:?}"
        );
        assert!(tools.iter().any(|t| t["name"] == "read_file"));
    }

    #[tokio::test]
    async fn calls_a_tool_and_reports_errors() {
        let home = TempDir::new().unwrap();
        let ctx = context(&home);
        let registry = ToolRegistry::standard(&ctx.cfg);
        let call = json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {"name": "system_info", "arguments": {}}
        });
        let reply = handle_message(&call, &registry, &ctx).await.unwrap();
        assert_eq!(reply["result"]["isError"], false);
        let text = reply["result"]["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("Rust") || text.contains(crate::VERSION),
            "{text}"
        );

        let missing = json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {"name": "nope", "arguments": {}}
        });
        let reply = handle_message(&missing, &registry, &ctx).await.unwrap();
        assert_eq!(reply["result"]["isError"], true);

        let unknown = json!({"jsonrpc": "2.0", "id": 5, "method": "wat"});
        let reply = handle_message(&unknown, &registry, &ctx).await.unwrap();
        assert_eq!(reply["error"]["code"], -32601);
    }
}
