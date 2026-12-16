use super::{
    build_headers, http_client, is_event_stream, truncate_error_body, Provider, ProviderError,
    SseBuffer,
};
use crate::config::{AuthStyle, ProviderConfig};
use crate::message::{
    normalize_for_api, ChatRequest, ChatResponse, Message, Role, ToolCall, Usage,
};
use anyhow::Result;
use async_trait::async_trait;
use serde_json::{json, Value};
use std::collections::BTreeMap;

pub struct AnthropicProvider {
    name: String,
    model: String,
    base_url: String,
    api_key: Option<String>,
    auth: AuthStyle,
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
            auth: cfg.auth_style(),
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
        let headers = build_headers(
            self.api_key.as_deref(),
            self.auth,
            &self.headers,
            &[("anthropic-version", "2023-06-01")],
        )?;
        let resp = self
            .client
            .post(self.endpoint())
            .headers(headers)
            .json(&body)
            .send()
            .await
            .map_err(|e| {
                ProviderError::Transport(format!(
                    "HTTP request failed: {}",
                    super::describe_transport_error(&e)
                ))
            })?;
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

    async fn complete_stream(
        &self,
        request: &ChatRequest,
        on_delta: &mut (dyn for<'a> FnMut(&'a str) + Send),
    ) -> Result<ChatResponse, ProviderError> {
        use futures::StreamExt;
        let mut body = build_body(&self.model, request);
        body["stream"] = json!(true);
        let headers = build_headers(
            self.api_key.as_deref(),
            self.auth,
            &self.headers,
            &[("anthropic-version", "2023-06-01")],
        )?;
        let resp = self
            .client
            .post(self.endpoint())
            .headers(headers)
            .json(&body)
            .send()
            .await
            .map_err(|e| {
                ProviderError::Transport(format!(
                    "HTTP request failed: {}",
                    super::describe_transport_error(&e)
                ))
            })?;
        let status = resp.status();
        if !status.is_success() && matches!(status.as_u16(), 400 | 422 | 501) {
            return self.buffered_stream(request, on_delta).await;
        }
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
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
        if !is_event_stream(&resp) {
            let text = resp
                .text()
                .await
                .map_err(|e| ProviderError::Transport(format!("reading response body: {e}")))?;
            let value: Value = serde_json::from_str(&text).map_err(|e| {
                ProviderError::fatal(format!(
                    "{} returned a non-streaming, non-JSON response: {e}",
                    self.name
                ))
            })?;
            let response = parse_anthropic_response(&value)?;
            if !response.content.is_empty() {
                on_delta(&response.content);
            }
            return Ok(response);
        }

        let mut state = AnthropicStream::default();
        let mut sse = SseBuffer::default();
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk =
                chunk.map_err(|e| ProviderError::Transport(format!("reading stream: {e}")))?;
            let text = String::from_utf8_lossy(&chunk);
            for payload in sse.push(&text) {
                consume_stream_payload(&mut state, &payload, &self.name, on_delta)?;
            }
        }
        for payload in sse.flush() {
            consume_stream_payload(&mut state, &payload, &self.name, on_delta)?;
        }
        state.finish(&self.name)
    }
}

impl AnthropicProvider {
    async fn buffered_stream(
        &self,
        request: &ChatRequest,
        on_delta: &mut (dyn for<'a> FnMut(&'a str) + Send),
    ) -> Result<ChatResponse, ProviderError> {
        let response = self.complete(request).await?;
        if !response.content.is_empty() {
            on_delta(&response.content);
        }
        Ok(response)
    }
}

/// Accumulates Anthropic Messages stream events into one `ChatResponse`.
/// Text deltas are forwarded; `input_json_delta` fragments are joined into the
/// tool-call arguments so the neutral response shape matches the buffered API.
#[derive(Default)]
struct AnthropicStream {
    blocks: BTreeMap<usize, AnthropicBlock>,
    stop_reason: Option<String>,
    usage: Usage,
}

#[derive(Default)]
struct AnthropicBlock {
    kind: String,
    text: String,
    tool_id: String,
    tool_name: String,
    json: String,
}

impl AnthropicStream {
    fn ingest(&mut self, value: &Value) -> Result<Option<String>, ProviderError> {
        match value.get("type").and_then(Value::as_str).unwrap_or("") {
            "error" => {
                let message = value
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or("Anthropic streamed an error event");
                return Err(ProviderError::fatal(message.to_string()));
            }
            "message_start" => {
                if let Some(usage) = value.pointer("/message/usage") {
                    self.usage.prompt_tokens = usage
                        .get("input_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                }
            }
            "content_block_start" => {
                let index = value.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                let block = value.get("content_block").unwrap_or(&Value::Null);
                let entry = self.blocks.entry(index).or_default();
                entry.kind = block
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                entry.tool_id = block
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                entry.tool_name = block
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
            }
            "content_block_delta" => {
                let index = value.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                let delta = value.get("delta").unwrap_or(&Value::Null);
                let entry = self.blocks.entry(index).or_default();
                match delta.get("type").and_then(Value::as_str) {
                    Some("text_delta") => {
                        let text = delta
                            .get("text")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        entry.text.push_str(&text);
                        return Ok(Some(text));
                    }
                    Some("thinking_delta") => {
                        entry.kind = "thinking".to_string();
                        entry
                            .text
                            .push_str(delta.get("thinking").and_then(Value::as_str).unwrap_or(""));
                    }
                    Some("input_json_delta") => {
                        entry.json.push_str(
                            delta
                                .get("partial_json")
                                .and_then(Value::as_str)
                                .unwrap_or(""),
                        );
                    }
                    _ => {}
                }
            }
            "message_delta" => {
                if let Some(reason) = value.pointer("/delta/stop_reason").and_then(Value::as_str) {
                    self.stop_reason = Some(reason.to_string());
                }
                if let Some(output) = value
                    .pointer("/usage/output_tokens")
                    .and_then(Value::as_u64)
                {
                    self.usage.completion_tokens = output;
                }
            }
            _ => {}
        }
        Ok(None)
    }

    fn finish(self, name: &str) -> Result<ChatResponse, ProviderError> {
        let mut text = String::new();
        let mut reasoning = String::new();
        let mut tool_calls = Vec::new();
        for block in self.blocks.into_values() {
            match block.kind.as_str() {
                "text" => text.push_str(&block.text),
                "thinking" => reasoning.push_str(&block.text),
                "tool_use" => {
                    if block.tool_name.is_empty() {
                        continue;
                    }
                    tool_calls.push(ToolCall {
                        id: if block.tool_id.is_empty() {
                            "call".to_string()
                        } else {
                            block.tool_id
                        },
                        name: block.tool_name,
                        arguments: if block.json.trim().is_empty() {
                            "{}".to_string()
                        } else {
                            block.json
                        },
                    });
                }
                _ => text.push_str(&block.text),
            }
        }
        if text.trim().is_empty() && tool_calls.is_empty() {
            return Err(ProviderError::fatal(format!(
                "{name} returned no text and no tool calls in the stream (stop_reason: {:?})",
                self.stop_reason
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
            usage: self.usage,
            finish_reason: self.stop_reason,
        })
    }
}

fn consume_stream_payload(
    state: &mut AnthropicStream,
    payload: &str,
    name: &str,
    on_delta: &mut (dyn for<'a> FnMut(&'a str) + Send),
) -> Result<(), ProviderError> {
    if payload == "[DONE]" {
        return Ok(());
    }
    let value: Value = serde_json::from_str(payload)
        .map_err(|e| ProviderError::fatal(format!("{name} streamed an invalid JSON chunk: {e}")))?;
    if let Some(delta) = state.ingest(&value)? {
        if !delta.is_empty() {
            on_delta(&delta);
        }
    }
    Ok(())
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
    fn endpoint_accepts_root_v1_and_full_paths() {
        let mut cfg = ProviderConfig {
            base_url: "https://anthropic.example.com".into(),
            ..Default::default()
        };
        let provider = AnthropicProvider::new("a", "m", &cfg, None).unwrap();
        assert_eq!(
            provider.endpoint(),
            "https://anthropic.example.com/v1/messages"
        );
        cfg.base_url = "https://anthropic.example.com/v1".into();
        let provider = AnthropicProvider::new("a", "m", &cfg, None).unwrap();
        assert_eq!(
            provider.endpoint(),
            "https://anthropic.example.com/v1/messages"
        );
        cfg.base_url = "https://anthropic.example.com/v1/messages".into();
        let provider = AnthropicProvider::new("a", "m", &cfg, None).unwrap();
        assert_eq!(
            provider.endpoint(),
            "https://anthropic.example.com/v1/messages"
        );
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

#[cfg(test)]
mod wire_tests {
    use super::*;
    use crate::config::{AuthStyle, ProviderKind};
    use crate::message::ChatRequest;
    use axum::{http::HeaderMap, routing::post, Json, Router};
    use std::sync::{Arc, Mutex};

    type Seen = Arc<Mutex<Option<(HeaderMap, Value)>>>;

    #[tokio::test]
    async fn sends_messages_request_with_auth_headers() {
        let seen: Seen = Arc::new(Mutex::new(None));
        let state = seen.clone();
        let app = Router::new()
            .route(
                "/v1/messages",
                post(move |headers: HeaderMap, Json(body): Json<Value>| {
                    let state = state.clone();
                    async move {
                        *state.lock().unwrap() = Some((headers, body));
                        Json(json!({
                            "content": [{"type": "text", "text": "pong"}],
                            "stop_reason": "end_turn",
                            "usage": {"input_tokens": 7, "output_tokens": 2}
                        }))
                    }
                }),
            )
            .with_state(());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let cfg = ProviderConfig {
            kind: ProviderKind::Anthropic,
            base_url: format!("http://{addr}"),
            model: Some("claude-test".into()),
            auth: AuthStyle::XApiKey,
            headers: [("X-Org".to_string(), "demo".to_string())]
                .into_iter()
                .collect(),
            context_window: 200_000,
            ..Default::default()
        };
        let provider =
            AnthropicProvider::new("mock", "claude-test", &cfg, Some("secret".into())).unwrap();
        let request = ChatRequest {
            model: "ignored".into(),
            system: "be terse".into(),
            messages: vec![Message::user("ping")],
            tools: vec![],
            max_tokens: 64,
            temperature: Some(0.0),
        };
        let response = provider.complete(&request).await.unwrap();
        assert_eq!(response.content, "pong");
        assert_eq!(response.usage.prompt_tokens, 7);

        let (headers, body) = seen.lock().unwrap().take().unwrap();
        assert_eq!(headers["x-api-key"], "secret");
        assert_eq!(headers["x-org"], "demo");
        assert_eq!(headers["anthropic-version"], "2023-06-01");
        assert_eq!(body["model"], "claude-test");
        assert_eq!(body["system"], "be terse");
        assert_eq!(body["max_tokens"], 64);
        assert_eq!(body["messages"][0]["content"], "ping");
        task.abort();
    }
}
