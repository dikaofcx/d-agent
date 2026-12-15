//! Session export in Markdown or JSON. The exported form is stable enough to
//! archive, diff or feed into another tool: full messages, tool calls and
//! session metadata.

use crate::message::{Message, Role};
use crate::session::Session;
use anyhow::Result;
use serde_json::json;

/// Render a session as a readable Markdown transcript.
pub fn to_markdown(session: &Session, messages: &[Message]) -> String {
    let mut out = String::new();
    out.push_str(&format!("# {}\n\n", session.title.replace('\n', " ")));
    out.push_str(&format!("- **Session:** `{}`\n", session.id));
    out.push_str(&format!(
        "- **Created:** {}\n- **Updated:** {}\n",
        session.created_at, session.updated_at
    ));
    out.push_str(&format!(
        "- **Provider / model:** `{}` / `{}`\n",
        session.provider, session.model
    ));
    out.push_str(&format!(
        "- **Platform:** `{}` · **cwd:** `{}`\n",
        session.platform, session.cwd
    ));
    if let Some(parent) = &session.parent_id {
        out.push_str(&format!("- **Parent:** `{parent}`\n"));
    }
    if let Some(summary) = &session.summary {
        out.push_str(&format!("\n> **Compacted summary:** {summary}\n"));
    }
    out.push_str("\n---\n");

    for message in messages {
        let label = match message.role {
            Role::User => "User",
            Role::Assistant => "Assistant",
            Role::Tool => "Tool",
            Role::System => "System",
        };
        out.push_str(&format!("\n## {label}\n\n"));
        if let Some(name) = &message.name {
            out.push_str(&format!("`{name}`\n\n"));
        }
        if !message.content.trim().is_empty() {
            out.push_str(message.content.trim());
            out.push('\n');
        }
        if let Some(calls) = &message.tool_calls {
            for call in calls {
                out.push_str(&format!(
                    "\n**Tool call** `{}`\n\n```json\n{}\n```\n",
                    call.name, call.arguments
                ));
            }
        }
        if let Some(id) = &message.tool_call_id {
            out.push_str(&format!("\n<sub>tool_call_id: `{id}`</sub>\n"));
        }
        if let Some(reasoning) = &message.reasoning {
            out.push_str(&format!(
                "\n<details><summary>Reasoning</summary>\n\n{}\n\n</details>\n",
                reasoning.trim()
            ));
        }
    }
    out
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// Render a session as one self-contained HTML page: no scripts, no web fonts,
/// no network requests.
pub fn to_html(session: &Session, messages: &[Message]) -> String {
    let mut out = String::new();
    out.push_str("<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n");
    out.push_str("<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n");
    out.push_str(&format!("<title>{}</title>\n", escape(&session.title)));
    out.push_str(
        "<style>\n:root{color-scheme:light dark}body{margin:0;background:#f7f7f5;color:#1c1c1a;\
         font:16px/1.55 ui-sans-serif,system-ui,-apple-system,'Segoe UI',sans-serif}\
         main{max-width:820px;margin:0 auto;padding:40px 24px 64px}\
         h1{font-size:1.7rem;margin:0 0 6px}header p{margin:2px 0;color:#5f5f5a;font-size:.9rem}\
         code{font-family:ui-monospace,SFMono-Regular,Menlo,monospace;font-size:.9em}\
         .msg{border-top:1px solid #e2e2dd;padding:18px 0}h2{font-size:.78rem;letter-spacing:.09em;\
         text-transform:uppercase;color:#6a6a64;margin:0 0 8px}h2 code{text-transform:none;letter-spacing:0}\
         pre{white-space:pre-wrap;word-break:break-word;background:#fff;border:1px solid #e6e6e1;\
         border-radius:8px;padding:12px 14px;margin:0;font-family:ui-monospace,Menlo,monospace;\
         font-size:.88rem}.user h2{color:#2563a8}.assistant h2{color:#1f7a4d}.tool h2{color:#8a5a00}\
         details{margin-top:8px;color:#5f5f5a;font-size:.9rem}\
         @media(prefers-color-scheme:dark){body{background:#161615;color:#ececea}\
         header p,.msg h2{color:#a3a39c}pre{background:#1e1e1d;border-color:#2f2f2d}\
         .msg{border-color:#2f2f2d}}</style>\n</head>\n<body>\n<main>\n<header>\n",
    );
    out.push_str(&format!("<h1>{}</h1>\n", escape(&session.title)));
    out.push_str(&format!(
        "<p><code>{}</code> · {} / {} · {}\n</p>\n",
        escape(&session.id),
        escape(&session.provider),
        escape(&session.model),
        escape(&session.created_at)
    ));
    if let Some(parent) = &session.parent_id {
        out.push_str(&format!("<p>Parent: <code>{}</code></p>\n", escape(parent)));
    }
    out.push_str("</header>\n");

    for message in messages {
        let (label, class) = match message.role {
            Role::User => ("User", "user"),
            Role::Assistant => ("Assistant", "assistant"),
            Role::Tool => ("Tool", "tool"),
            Role::System => ("System", "system"),
        };
        out.push_str(&format!("<section class=\"msg {class}\">\n<h2>{label}"));
        if let Some(name) = &message.name {
            out.push_str(&format!(" <code>{}</code>", escape(name)));
        }
        out.push_str("</h2>\n");
        if !message.content.trim().is_empty() {
            out.push_str(&format!("<pre>{}</pre>\n", escape(message.content.trim())));
        }
        if let Some(calls) = &message.tool_calls {
            for call in calls {
                out.push_str(&format!(
                    "<pre>tool call: {} {}</pre>\n",
                    escape(&call.name),
                    escape(&call.arguments)
                ));
            }
        }
        if let Some(reasoning) = &message.reasoning {
            out.push_str(&format!(
                "<details><summary>Reasoning</summary><pre>{}</pre></details>\n",
                escape(reasoning.trim())
            ));
        }
        out.push_str("</section>\n");
    }
    out.push_str("</main>\n</body>\n</html>\n");
    out
}

/// Render a session as a training-trajectory JSONL document (one JSON
/// object per line): a `meta` header line, then one line per message with
/// role, content, tool calls and tool results. Mirrors the batch
/// trajectory export Hermes uses for tool-calling training data.
pub fn to_trajectory(session: &Session, messages: &[Message]) -> Result<String> {
    let mut out = String::new();
    let meta = json!({
        "type": "meta",
        "schema": "d-agent.trajectory.v1",
        "session_id": session.id,
        "title": session.title,
        "provider": session.provider,
        "model": session.model,
        "platform": session.platform,
        "cwd": session.cwd,
        "created_at": session.created_at,
        "updated_at": session.updated_at,
    });
    out.push_str(&serde_json::to_string(&meta)?);
    out.push('\n');
    for (index, message) in messages.iter().enumerate() {
        let mut calls = Vec::new();
        if let Some(list) = &message.tool_calls {
            for call in list {
                calls.push(json!({
                    "id": call.id,
                    "name": call.name,
                    "arguments": serde_json::from_str::<serde_json::Value>(&call.arguments)
                        .unwrap_or_else(|_| json!(call.arguments)),
                }));
            }
        }
        let line = json!({
            "type": "message",
            "index": index,
            "role": message.role.as_str(),
            "content": message.content,
            "tool_calls": calls,
            "tool_call_id": message.tool_call_id,
            "name": message.name,
            "reasoning": message.reasoning,
        });
        out.push_str(&serde_json::to_string(&line)?);
        out.push('\n');
    }
    Ok(out)
}

/// Render a session as a machine-readable JSON document.
pub fn to_json(session: &Session, messages: &[Message]) -> Result<String> {
    let value = json!({
        "schema": "d-agent.session.v1",
        "session": session,
        "messages": messages,
    });
    Ok(serde_json::to_string_pretty(&value)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::ToolCall;

    fn session() -> Session {
        Session {
            id: "ses_test".into(),
            title: "Fix the parser".into(),
            created_at: "2026-01-01T00:00:00Z".into(),
            updated_at: "2026-01-01T00:10:00Z".into(),
            parent_id: None,
            model: "test-model".into(),
            provider: "test".into(),
            cwd: "/tmp/project".into(),
            platform: "cli".into(),
            summary: None,
            compacted_through: None,
        }
    }

    #[test]
    fn markdown_contains_roles_and_tool_calls() {
        let messages = vec![
            Message::user("fix it"),
            Message {
                role: Role::Assistant,
                content: "reading".into(),
                tool_calls: Some(vec![ToolCall {
                    id: "call_1".into(),
                    name: "read_file".into(),
                    arguments: r#"{"path":"src/lib.rs"}"#.into(),
                }]),
                tool_call_id: None,
                name: None,
                reasoning: None,
            },
            Message {
                role: Role::Tool,
                content: "contents".into(),
                tool_calls: None,
                tool_call_id: Some("call_1".into()),
                name: Some("read_file".into()),
                reasoning: None,
            },
        ];
        let markdown = to_markdown(&session(), &messages);
        assert!(markdown.starts_with("# Fix the parser"));
        assert!(markdown.contains("## User\n\nfix it"));
        assert!(markdown.contains("**Tool call** `read_file`"));
        assert!(markdown.contains("tool_call_id: `call_1`"));
    }

    #[test]
    fn json_is_round_trippable_and_versioned() {
        let raw = to_json(&session(), &[Message::user("hi")]).unwrap();
        let value: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(value["schema"], "d-agent.session.v1");
        assert_eq!(value["session"]["id"], "ses_test");
        assert_eq!(value["messages"][0]["content"], "hi");
    }

    #[test]
    fn html_export_is_self_contained_and_escaped() {
        let messages = vec![
            Message::user("<script>alert('x')</script>"),
            Message::assistant("fixed & tested"),
        ];
        let html = to_html(&session(), &messages);
        assert!(html.starts_with("<!DOCTYPE html>"));
        assert!(html.contains("<title>Fix the parser</title>"));
        assert!(html.contains("&lt;script&gt;alert(&#39;x&#39;)&lt;/script&gt;"));
        assert!(html.contains("fixed &amp; tested"));
        assert!(!html.contains("<script>"));
        assert!(html.contains("class=\"msg assistant\""));
    }

    #[test]
    fn trajectory_is_jsonl_with_meta_and_tool_calls() {
        let messages = vec![
            Message::user("run ls"),
            Message::assistant_tools(
                "",
                vec![ToolCall {
                    id: "c1".into(),
                    name: "terminal".into(),
                    arguments: r#"{"command":"ls"}"#.into(),
                }],
            ),
        ];
        let raw = to_trajectory(&session(), &messages).unwrap();
        let lines: Vec<serde_json::Value> = raw
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0]["type"], "meta");
        assert_eq!(lines[0]["schema"], "d-agent.trajectory.v1");
        assert_eq!(lines[2]["tool_calls"][0]["name"], "terminal");
        assert_eq!(lines[2]["tool_calls"][0]["arguments"]["command"], "ls");
    }

    #[test]
    fn empty_session_exports_cleanly() {
        let markdown = to_markdown(&session(), &[]);
        assert!(markdown.contains("**Session:** `ses_test`"));
        let raw = to_json(&session(), &[]).unwrap();
        assert!(raw.contains("\"messages\": []"));
    }
}
