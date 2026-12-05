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
            out.push_str("\n");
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
    fn empty_session_exports_cleanly() {
        let markdown = to_markdown(&session(), &[]);
        assert!(markdown.contains("**Session:** `ses_test`"));
        let raw = to_json(&session(), &[]).unwrap();
        assert!(raw.contains("\"messages\": []"));
    }
}
