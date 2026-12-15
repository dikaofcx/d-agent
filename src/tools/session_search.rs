use super::{object_schema, Tool, ToolContext, ToolResult};
use crate::message::{ChatRequest, Message, Role, ToolSchema};
use crate::util::truncate_chars;
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use serde_json::{json, Value};

pub struct SessionSearchTool;
pub struct SessionReadTool;

#[async_trait]
impl Tool for SessionSearchTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema::new(
            "session_search",
            "Search the full history of past conversations in this profile. Use it when the user \
             references earlier work or you need cross-session context before asking them to \
             repeat themselves. Results include a session id; pass it to session_read for more \
             context.",
            object_schema(
                json!({
                    "query": {"type": "string", "description": "Words or a phrase to find."},
                    "limit": {"type": "integer", "description": "Maximum hits (default 8, max 30).", "minimum": 1},
                    "summarize": {"type": "boolean", "description": "Ask the model to summarize the hits into one answer (costs one completion)."}
                }),
                &["query"],
            ),
        )
    }

    fn toolset(&self) -> &'static str {
        "sessions"
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> ToolResult {
        match self.run(args, ctx).await {
            Ok(out) => out,
            Err(err) => ToolResult::error(format!("{err:#}")),
        }
    }
}

impl SessionSearchTool {
    async fn run(&self, args: Value, ctx: &ToolContext) -> Result<ToolResult> {
        let query = args
            .get("query")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("query is required"))?;
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(8)
            .clamp(1, 30) as usize;
        let hits = ctx.sessions.search(query, limit)?;
        if hits.is_empty() {
            return Ok(ToolResult::ok(format!(
                "No past sessions matched '{query}'. Try fewer words or a distinctive identifier."
            )));
        }
        let mut out = format!(
            "[{} hit(s) for '{query}' — full transcript history]\n",
            hits.len()
        );
        for (idx, hit) in hits.iter().enumerate() {
            out.push_str(&format!(
                "\n{}. session {} — \"{}\" ({})\n   {}: {}\n",
                idx + 1,
                hit.session_id,
                hit.title,
                hit.updated_at,
                hit.role,
                hit.snippet.replace('\n', " "),
            ));
        }
        out.push_str("\nUse session_read(session_id=..., limit=...) to load the end of a matching session.\n");
        if args
            .get("summarize")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            if let Some(chain) = &ctx.providers {
                let mut context = String::new();
                for hit in &hits {
                    context.push_str(&format!(
                        "- [{title}] ({sid}, {when}) {snippet}\n",
                        title = hit.title,
                        sid = hit.session_id,
                        when = hit.updated_at,
                        snippet = hit.snippet.replace('\n', " ")
                    ));
                }
                let request = ChatRequest {
                    model: chain.primary_model(),
                    system: "You summarize what a user discussed in past sessions. Be concrete: name decisions, preferences, files and outcomes in the excerpts. If they do not answer the question, say what is missing. No preamble.".into(),
                    messages: vec![Message::user(format!(
                        "Question: {query}\n\nExcerpts from past sessions:\n{context}"
                    ))],
                    tools: Vec::new(),
                    max_tokens: ctx.cfg.agent.max_tokens.max(1024),
                    temperature: Some(0.2),
                };
                return match chain.complete(request).await {
                    Ok(response) => Ok(ToolResult::ok(format!(
                        "{}\n\n--- raw hits ---\n{}",
                        response.response.content.trim(),
                        out
                    ))),
                    Err(err) => Ok(ToolResult::ok(format!("{out}\n[summary failed: {err:#}]"))),
                };
            }
        }
        Ok(ToolResult::ok(out))
    }
}

#[async_trait]
impl Tool for SessionReadTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema::new(
            "session_read",
            "Read the most recent messages of a past session (from session_search). Returns a \
             role-tagged transcript for recalling decisions, file paths and user preferences.",
            object_schema(
                json!({
                    "session_id": {"type": "string", "description": "Session id from session_search."},
                    "limit": {"type": "integer", "description": "Messages from the end (default 40, max 200).", "minimum": 1}
                }),
                &["session_id"],
            ),
        )
    }

    fn toolset(&self) -> &'static str {
        "sessions"
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> ToolResult {
        match self.run(args, ctx) {
            Ok(out) => out,
            Err(err) => ToolResult::error(format!("{err:#}")),
        }
    }
}

impl SessionReadTool {
    fn run(&self, args: Value, ctx: &ToolContext) -> Result<ToolResult> {
        let session_id = args
            .get("session_id")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("session_id is required"))?;
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(40)
            .clamp(1, 200) as usize;
        let session = ctx
            .sessions
            .get_session(session_id)?
            .ok_or_else(|| anyhow!("session '{session_id}' not found"))?;
        if session.platform == "review" {
            return Err(anyhow!(
                "internal review sessions are not readable through this tool"
            ));
        }
        let messages = ctx.sessions.session_tail_messages(session_id, limit)?;
        if messages.is_empty() {
            return Ok(ToolResult::ok(format!(
                "Session {} (\"{}\") has no stored messages.",
                session.id, session.title
            )));
        }
        let mut out = format!(
            "[session {} — \"{}\" — {} messages (tail)]\n",
            session.id,
            session.title,
            messages.len()
        );
        for msg in &messages {
            let role = match msg.role {
                Role::User => "USER",
                Role::Assistant => "ASSISTANT",
                Role::Tool => "TOOL",
                Role::System => "SYSTEM",
            };
            if !msg.content.trim().is_empty() {
                out.push_str(&format!(
                    "\n{role}: {}\n",
                    truncate_chars(msg.content.trim(), 4_000)
                ));
            }
            if let Some(calls) = &msg.tool_calls {
                for call in calls {
                    out.push_str(&format!(
                        "\nASSISTANT TOOL CALL: {} {}\n",
                        call.name,
                        truncate_chars(&call.arguments, 1_000)
                    ));
                }
            }
            if let Some(name) = &msg.name {
                if msg.role == Role::Tool {
                    out.push_str(&format!("(tool: {name})\n"));
                }
            }
        }
        Ok(ToolResult::ok(out))
    }
}
