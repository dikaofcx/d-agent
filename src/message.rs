use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

impl Role {
    pub fn as_str(&self) -> &'static str {
        match self {
            Role::System => "system",
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::Tool => "tool",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    /// Raw JSON string exactly as the provider emitted it. Models are more
    /// reliable when their own argument text is echoed back untouched.
    pub arguments: String,
}

impl ToolCall {
    pub fn parsed_args(&self) -> anyhow::Result<Value> {
        if self.arguments.trim().is_empty() {
            return Ok(Value::Object(Default::default()));
        }
        serde_json::from_str(&self.arguments)
            .map_err(|e| anyhow::anyhow!("invalid JSON arguments for `{}`: {e}", self.name))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    #[serde(default)]
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Extended-thinking text, stored for continuity but never injected as
    /// normal assistant prose.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
}

impl Message {
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: Role::System,
            content: content.into(),
            tool_calls: None,
            tool_call_id: None,
            name: None,
            reasoning: None,
        }
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            content: content.into(),
            tool_calls: None,
            tool_call_id: None,
            name: None,
            reasoning: None,
        }
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: Role::Assistant,
            content: content.into(),
            tool_calls: None,
            tool_call_id: None,
            name: None,
            reasoning: None,
        }
    }

    pub fn assistant_tools(content: impl Into<String>, tool_calls: Vec<ToolCall>) -> Self {
        Self {
            role: Role::Assistant,
            content: content.into(),
            tool_calls: Some(tool_calls),
            tool_call_id: None,
            name: None,
            reasoning: None,
        }
    }

    pub fn tool(call: &ToolCall, content: impl Into<String>) -> Self {
        Self {
            role: Role::Tool,
            content: content.into(),
            tool_calls: None,
            tool_call_id: Some(call.id.clone()),
            name: Some(call.name.clone()),
            reasoning: None,
        }
    }

    pub fn is_empty_assistant(&self) -> bool {
        self.role == Role::Assistant
            && self.content.trim().is_empty()
            && self
                .tool_calls
                .as_ref()
                .map(|t| t.is_empty())
                .unwrap_or(true)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolSchema {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

impl ToolSchema {
    pub fn new(name: &str, description: &str, parameters: Value) -> Self {
        Self {
            name: name.to_string(),
            description: description.to_string(),
            parameters,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Usage {
    #[serde(default)]
    pub prompt_tokens: u64,
    #[serde(default)]
    pub completion_tokens: u64,
    #[serde(default)]
    pub total_tokens: u64,
}

impl Usage {
    pub fn normalize(&mut self) {
        if self.total_tokens == 0 {
            self.total_tokens = self.prompt_tokens + self.completion_tokens;
        }
    }
}

impl std::ops::AddAssign for Usage {
    fn add_assign(&mut self, rhs: Self) {
        self.prompt_tokens += rhs.prompt_tokens;
        self.completion_tokens += rhs.completion_tokens;
        self.total_tokens += rhs.total_tokens;
    }
}

#[derive(Debug, Clone)]
pub struct ChatRequest {
    pub model: String,
    pub system: String,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolSchema>,
    pub max_tokens: u32,
    pub temperature: Option<f32>,
}

#[derive(Debug, Clone, Default)]
pub struct ChatResponse {
    pub content: String,
    pub reasoning: Option<String>,
    pub tool_calls: Vec<ToolCall>,
    pub usage: Usage,
    pub finish_reason: Option<String>,
}

impl ChatResponse {
    pub fn has_tools(&self) -> bool {
        !self.tool_calls.is_empty()
    }
}

/// Merges consecutive plain-text messages of the same role. Providers reject
/// `user,user` and `assistant,assistant` sequences; this can appear after
/// compaction, resumed sessions, or a crash mid-tool-loop.
pub fn normalize_for_api(messages: &[Message]) -> Vec<Message> {
    let mut out: Vec<Message> = Vec::with_capacity(messages.len());
    for msg in messages {
        if msg.is_empty_assistant() {
            continue;
        }
        if let Some(prev) = out.last_mut() {
            let mergeable = prev.role == msg.role
                && msg.role != Role::Tool
                && prev.tool_calls.is_none()
                && msg.tool_calls.is_none()
                && !prev.content.is_empty()
                && !msg.content.is_empty();
            if mergeable {
                prev.content.push_str("\n\n");
                prev.content.push_str(&msg.content);
                if msg.reasoning.is_some() {
                    prev.reasoning = msg.reasoning.clone();
                }
                continue;
            }
        }
        out.push(msg.clone());
    }
    // Orphaned tool results (e.g. the assistant row failed to persist) are
    // surfaced as user-visible notes instead of confusing the provider.
    // Missing results for an assistant tool call are filled with a cancellation
    // so every provider sees a valid protocol sequence.
    let mut repaired: Vec<Message> = Vec::with_capacity(out.len());
    let mut pending: Vec<ToolCall> = Vec::new();
    for msg in &out {
        if msg.role == Role::Tool {
            let matched = msg
                .tool_call_id
                .as_ref()
                .and_then(|id| pending.iter().position(|c| &c.id == id));
            match matched {
                Some(pos) => {
                    let call = pending.remove(pos);
                    repaired.push(Message::tool(&call, msg.content.clone()));
                }
                None => repaired.push(Message::user(format!(
                    "[tool result from an interrupted turn: {}]",
                    msg.content
                ))),
            }
            continue;
        }

        if !pending.is_empty() {
            for call in pending.drain(..) {
                repaired.push(Message::tool(&call, "Tool call cancelled."));
            }
        }
        repaired.push(msg.clone());
        if msg.role == Role::Assistant {
            if let Some(calls) = &msg.tool_calls {
                pending = calls.clone();
            }
        }
    }
    for call in pending {
        repaired.push(Message::tool(&call, "Tool call cancelled."));
    }
    repaired
}

pub fn estimate_request_tokens(system: &str, messages: &[Message]) -> usize {
    let mut total = super::util::estimate_tokens(system);
    for m in messages {
        total += super::util::estimate_tokens(&m.content) + 6;
        if let Some(calls) = &m.tool_calls {
            for c in calls {
                total += super::util::estimate_tokens(&c.name)
                    + super::util::estimate_tokens(&c.arguments)
                    + 8;
            }
        }
    }
    total
}

/// Compact, role-tagged transcript for the learning reviewer. Tool arguments
/// are included for skill/memory decisions; tool output is truncated.
pub fn transcript_for_review(messages: &[Message], max_chars: usize) -> String {
    let mut out = String::new();
    for msg in messages {
        let mut block = String::new();
        match msg.role {
            Role::User => block.push_str("USER: "),
            Role::Assistant => block.push_str("ASSISTANT: "),
            Role::Tool => {
                block.push_str("TOOL RESULT");
                if let Some(name) = &msg.name {
                    block.push_str(&format!(" ({name})"));
                }
                block.push_str(": ");
            }
            Role::System => block.push_str("SYSTEM: "),
        }
        if !msg.content.is_empty() {
            block.push_str(&super::util::truncate_chars(&msg.content, 4_000));
            block.push('\n');
        }
        if let Some(calls) = &msg.tool_calls {
            for call in calls {
                block.push_str(&format!(
                    "ASSISTANT TOOL CALL: {} {}\n",
                    call.name,
                    super::util::truncate_chars(&call.arguments, 2_000)
                ));
            }
        }
        if !block.trim().is_empty() {
            out.push_str(&block);
            out.push_str("\n---\n");
        }
    }
    if out.chars().count() > max_chars {
        let tail: String = out
            .chars()
            .skip(out.chars().count().saturating_sub(max_chars))
            .collect();
        format!(
            "[earlier transcript omitted — showing the most recent {} chars]\n\n{tail}",
            max_chars
        )
    } else {
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_consecutive_user_messages() {
        let msgs = vec![Message::user("one"), Message::user("two")];
        let out = normalize_for_api(&msgs);
        assert_eq!(out.len(), 1);
        assert!(out[0].content.contains("one"));
        assert!(out[0].content.contains("two"));
    }

    #[test]
    fn keeps_tool_protocol() {
        let call = ToolCall {
            id: "c1".into(),
            name: "read_file".into(),
            arguments: "{}".into(),
        };
        let msgs = vec![
            Message::user("read it"),
            Message::assistant_tools("", vec![call.clone()]),
            Message::tool(&call, "contents"),
        ];
        let out = normalize_for_api(&msgs);
        assert_eq!(out.len(), 3);
        assert_eq!(out[2].role, Role::Tool);
    }

    #[test]
    fn repairs_orphan_tool_result() {
        let call = ToolCall {
            id: "c1".into(),
            name: "read_file".into(),
            arguments: "{}".into(),
        };
        let msgs = vec![Message::user("hi"), Message::tool(&call, "data")];
        let out = normalize_for_api(&msgs);
        assert_eq!(out[1].role, Role::User);
        assert!(out[1].content.contains("interrupted"));
    }
}
