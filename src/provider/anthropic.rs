use super::{http_client, truncate_error_body, Provider, ProviderError};
use crate::config::ProviderConfig;
use crate::message::{
    normalize_for_api, ChatRequest, ChatResponse, Message, Role, ToolCall, Usage,
};
use anyhow::Result;
use async_trait::async_trait;
use serde_json::{json, Value};

pub struct AnthropicProvider {
    name: String,
    model: String,
    base_url: String,
    api_key: Option<String>,
    headers: Vec<(String, String)>,
    context_window: usize,
    client: reqwest::Client,
}

impl AnthropicProvider {
    pub fn new(
        name: &str,
        model: &str,
        cfg: &ProviderConfig,
        api_key: Option<String>,
    ) -> Result<Self> {
        Ok(Self {
            name: name.to_string(),
            model: model.to_string(),
            base_url: normalize_base_url(&cfg.base_url),
            api_key,
            headers: cfg
                .headers
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            context_window: cfg.context_window,
            client: http_client(300)?,
        })
    }

    fn endpoint(&self) -> String {
        if self.base_url.ends_with("/messages") {
            self.base_url.clone()
        } else if self.base_url.ends_with("/v1") {
            format!("{}/messages", self.base_url)
        } else {
            format!("{}/v1/messages", self.base_url)
        }
    }
}

#[async_trait]
impl Provider for AnthropicProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn model(&self) -> &str {
        &self.model
    }

    fn context_window(&self) -> usize {
        self.context_window
    }

    async fn complete(&self, request: &ChatRequest) -> Result<ChatResponse, ProviderError> {
        let body = build_body(&self.model, request);
        let mut builder = self
            .client
            .post(self.endpoint())
            .header("anthropic-version", "2023-06-01")
            .json(&body);
        if let Some(key) = &self.api_key {
            builder = builder.header("x-api-key", key);
        }
        for (key, value) in &self.headers {
            builder = builder.header(key, value);
        }
        let resp = builder
            .send()
            .await
            .map_err(|e| ProviderError::Transport(format!("HTTP request failed: {e}")))?;
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|e| ProviderError::Transport(format!("reading response body: {e}")))?;
        if !status.is_success() {
            return Err(ProviderError::api(
                status.as_u16(),
                format!(
                    "{} returned HTTP {}: {}",
                    self.name,
                    status.as_u16(),
                    truncate_error_body(&text)
                ),
            ));
        }
        let value: Value = serde_json::from_str(&text).map_err(|e| {
            ProviderError::fatal(format!(
                "{} returned non-JSON response: {} — {e}",
                self.name,
                crate::util::truncate_chars(&text, 600)
            ))
        })?;
        parse_anthropic_response(&value)
    }
}

fn normalize_base_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        "https://api.anthropic.com".to_string()
    } else {
        trimmed.to_string()
    }
}

fn build_body(model: &str, request: &ChatRequest) -> Value {
    let messages = convert_messages(&request.messages);
    let tools: Vec<Value> = request
        .tools
        .iter()
        .map(|tool| {
            json!({
                "name": tool.name,
                "description": tool.description,
                "input_schema": tool.parameters
            })
        })
        .collect();
    let mut body = json!({
        "model": model,
        "max_tokens": request.max_tokens,
        "system": request.system,
        "messages": messages
    });
    if let Some(temp) = request.temperature {
        body["temperature"] = json!(temp);
    }
    if !tools.is_empty() {
        body["tools"] = Value::Array(tools);
    }
    body
}

fn convert_messages(messages: &[Message]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for msg in normalize_for_api(messages) {
        let (role, content) = match msg.role {
            Role::System => continue,
            Role::User => ("user", Value::String(msg.content)),
            Role::Assistant => {
                let mut blocks = Vec::new();
                if !msg.content.trim().is_empty() {
                    blocks.push(json!({"type":"text","text":msg.content}));
                }
                if let Some(calls) = &msg.tool_calls {
                    for call in calls {
                        let input = serde_json::from_str::<Value>(&call.arguments)
                            .unwrap_or_else(|_| json!({"__raw_arguments": call.arguments}));
                        blocks.push(json!({
                            "type": "tool_use",
                            "id": call.id,
                            "name": call.name,
                            "input": input
                        }));
                    }
                }
                if blocks.is_empty() {
                    continue;
                }
                ("assistant", Value::Array(blocks))
            }
            Role::Tool => {
                let block = json!({
                    "type": "tool_result",
                    "tool_use_id": msg.tool_call_id.clone().unwrap_or_default(),
                    "content": msg.content
                });
                ("user", Value::Array(vec![block]))
            }
        };
        push_or_merge(&mut out, role, content);
    }
    out
}

fn push_or_merge(out: &mut Vec<Value>, role: &str, content: Value) {
    if let Some(last) = out.last_mut() {
        if last.get("role").and_then(Value::as_str) == Some(role) {
            let previous = last.get_mut("content").expect("content exists");
            let mut blocks = match previous.take() {
                Value::Array(blocks) => blocks,
                Value::String(text) => vec![json!({"type":"text","text":text})],
                other => vec![other],
            };
            match content {
                Value::Array(mut new_blocks) => blocks.append(&mut new_blocks),
                Value::String(text) => blocks.push(json!({"type":"text","text":text})),
                other => blocks.push(other),
            }
            *previous = Value::Array(blocks);
            return;
        }
    }
    out.push(json!({"role": role, "content": content}));
}

pub(crate) fn parse_anthropic_response(value: &Value) -> Result<ChatResponse, ProviderError> {
    if let Some(error) = value.get("error") {
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("Anthropic returned an error");
        return Err(ProviderError::fatal(message.to_string()));
    }
    let blocks = value
        .get("content")
        .and_then(Value::as_array)
        .ok_or_else(|| ProviderError::fatal("response is missing content[]"))?;
    let mut text = String::new();
    let mut reasoning = String::new();
    let mut tool_calls = Vec::new();
    for block in blocks {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(t) = block.get("text").and_then(Value::as_str) {
                    text.push_str(t);
                }
            }
            Some("thinking") => {
                if let Some(t) = block.get("thinking").and_then(Value::as_str) {
                    reasoning.push_str(t);
                }
            }
            Some("tool_use") => {
                let id = block
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("call")
                    .to_string();
                let name = block
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if name.is_empty() {
                    continue;
                }
                let arguments = block
                    .get("input")
                    .map(Value::to_string)
                    .unwrap_or_else(|| "{}".into());
                tool_calls.push(ToolCall {
                    id,
                    name,
                    arguments,
                });
            }
            _ => {}
        }
    }
    let usage = value
        .get("usage")
        .map(|usage| Usage {
            prompt_tokens: usage
                .get("input_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            completion_tokens: usage
                .get("output_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            total_tokens: 0,
        })
        .unwrap_or_default();
    if text.trim().is_empty() && tool_calls.is_empty() {
        return Err(ProviderError::fatal(format!(
            "Anthropic returned no text and no tool calls (stop_reason: {:?})",
            value.get("stop_reason").and_then(Value::as_str)
        )));
    }
    Ok(ChatResponse {
        content: text,
        reasoning: if reasoning.is_empty() {
            None
        } else {
            Some(reasoning)
        },
        tool_calls,
        usage,
        finish_reason: value
            .get("stop_reason")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_consecutive_tool_results() {
        let call = ToolCall {
            id: "toolu_1".into(),
            name: "read".into(),
            arguments: "{}".into(),
        };
        let msgs = vec![
            Message::user("go"),
            Message::assistant_tools("", vec![call.clone()]),
            Message::tool(&call, "one"),
            Message::tool(&call, "two"),
        ];
        let converted = convert_messages(&msgs);
        assert_eq!(converted.len(), 3);
        let last = converted.last().unwrap();
        assert_eq!(last["content"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn parses_text_tool_use() {
        let value = json!({
            "content": [
                {"type":"text","text":"I'll read it."},
                {"type":"tool_use","id":"toolu_1","name":"read_file","input":{"path":"a"}}
            ],
            "stop_reason":"tool_use",
            "usage":{"input_tokens":20,"output_tokens":5}
        });
        let out = parse_anthropic_response(&value).unwrap();
        assert_eq!(out.content, "I'll read it.");
        assert_eq!(out.tool_calls[0].name, "read_file");
        assert_eq!(out.usage.prompt_tokens, 20);
    }
}
