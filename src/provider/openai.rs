use super::{
    build_headers, http_client, is_event_stream, truncate_error_body, Provider, ProviderError,
    SseBuffer,
};
use crate::config::{AuthStyle, ProviderConfig};
use crate::message::{
    normalize_for_api, ChatRequest, ChatResponse, Role, ToolCall, ToolSchema, Usage,
};
use crate::util::new_id;
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::collections::BTreeMap;

pub struct OpenAiProvider {
    name: String,
    model: String,
    base_url: String,
    api_key: Option<String>,
    auth: AuthStyle,
    headers: Vec<(String, String)>,
    context_window: usize,
    client: reqwest::Client,
}

impl OpenAiProvider {
    pub fn new(
        name: &str,
        model: &str,
        cfg: &ProviderConfig,
        api_key: Option<String>,
    ) -> Result<Self> {
        let client = http_client(300)?;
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
            client,
        })
    }

    fn endpoint(&self) -> String {
        if self.base_url.ends_with("/chat/completions") {
            self.base_url.clone()
        } else {
            format!("{}/chat/completions", self.base_url)
        }
    }
}

#[async_trait]
impl Provider for OpenAiProvider {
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
        let body = build_request_body(&self.model, request)?;
        let headers = build_headers(self.api_key.as_deref(), self.auth, &self.headers, &[])?;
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
                "{} returned non-JSON response ({} bytes): {} — {}",
                self.name,
                text.len(),
                crate::util::truncate_chars(&text, 600),
                e
            ))
        })?;
        parse_openai_response(&value)
    }

    async fn complete_stream(
        &self,
        request: &ChatRequest,
        on_delta: &mut (dyn for<'a> FnMut(&'a str) + Send),
    ) -> Result<ChatResponse, ProviderError> {
        use futures::StreamExt;
        let mut body = build_request_body(&self.model, request)?;
        body["stream"] = json!(true);
        body["stream_options"] = json!({ "include_usage": true });
        let headers = build_headers(self.api_key.as_deref(), self.auth, &self.headers, &[])?;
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
        if !status.is_success() {
            // Some gateways reject `stream` (or `stream_options`). Fall back to
            // the buffered path rather than failing the turn.
            if matches!(status.as_u16(), 400 | 422 | 501) {
                return self.buffered_stream(request, on_delta).await;
            }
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
            let response = parse_openai_response(&value)?;
            if !response.content.is_empty() {
                on_delta(&response.content);
            }
            return Ok(response);
        }

        let mut state = OpenAiStream::default();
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

impl OpenAiProvider {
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

/// Accumulates OpenAI-compatible `chat.completion.chunk` events into one
/// `ChatResponse` while forwarding text deltas.
#[derive(Default)]
struct OpenAiStream {
    content: String,
    reasoning: String,
    calls: BTreeMap<usize, PartialCall>,
    finish_reason: Option<String>,
    usage: Usage,
}

#[derive(Default)]
struct PartialCall {
    id: String,
    name: String,
    arguments: String,
}

impl OpenAiStream {
    fn ingest(&mut self, value: &Value) -> Result<Option<String>, ProviderError> {
        if let Some(error) = value.get("error") {
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("provider returned an error object");
            return Err(ProviderError::fatal(message.to_string()));
        }
        if let Some(usage) = value.get("usage").filter(|usage| !usage.is_null()) {
            self.usage = parse_usage(usage);
        }
        let Some(choice) = value
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|choices| choices.first())
        else {
            return Ok(None);
        };
        if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
            self.finish_reason = Some(reason.to_string());
        }
        let delta = choice.get("delta").unwrap_or(&Value::Null);
        if let Some(reasoning) = delta
            .get("reasoning_content")
            .or_else(|| delta.get("reasoning"))
        {
            let text = content_to_text(reasoning);
            if !text.is_empty() {
                self.reasoning.push_str(&text);
            }
        }
        let mut emitted = None;
        if let Some(content) = delta.get("content").filter(|value| !value.is_null()) {
            let text = content_to_text(content);
            if !text.is_empty() {
                self.content.push_str(&text);
                emitted = Some(text);
            }
        }
        if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
            for (position, call) in calls.iter().enumerate() {
                let index = call
                    .get("index")
                    .and_then(Value::as_u64)
                    .unwrap_or(position as u64) as usize;
                let entry = self.calls.entry(index).or_default();
                if let Some(id) = call
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                {
                    entry.id = id.to_string();
                }
                if let Some(function) = call.get("function") {
                    if let Some(name) = function
                        .get("name")
                        .and_then(Value::as_str)
                        .filter(|name| !name.is_empty())
                    {
                        entry.name.push_str(name);
                    }
                    match function.get("arguments") {
                        Some(Value::String(fragment)) => entry.arguments.push_str(fragment),
                        Some(other) if !other.is_null() => {
                            entry.arguments.push_str(&other.to_string())
                        }
                        _ => {}
                    }
                }
            }
        }
        Ok(emitted)
    }

    fn finish(self, name: &str) -> Result<ChatResponse, ProviderError> {
        let tool_calls: Vec<ToolCall> = self
            .calls
            .into_values()
            .filter(|call| !call.name.is_empty())
            .map(|call| ToolCall {
                id: if call.id.is_empty() {
                    new_id("call")
                } else {
                    call.id
                },
                name: call.name,
                arguments: if call.arguments.trim().is_empty() {
                    "{}".to_string()
                } else {
                    call.arguments
                },
            })
            .collect();
        if self.content.trim().is_empty() && tool_calls.is_empty() {
            return Err(ProviderError::empty(format!(
                "{name} returned an empty streamed response (finish_reason: {:?}). If this is a \
                 local model, check that it supports tool calling; otherwise retry or switch model.",
                self.finish_reason
            )));
        }
        Ok(ChatResponse {
            content: self.content,
            reasoning: if self.reasoning.is_empty() {
                None
            } else {
                Some(self.reasoning)
            },
            tool_calls,
            usage: self.usage,
            finish_reason: self.finish_reason,
        })
    }
}

fn consume_stream_payload(
    state: &mut OpenAiStream,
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
        on_delta(&delta);
    }
    Ok(())
}

pub(crate) fn parse_usage(usage: &Value) -> Usage {
    Usage {
        prompt_tokens: usage
            .get("prompt_tokens")
            .or_else(|| usage.get("input_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0),
        completion_tokens: usage
            .get("completion_tokens")
            .or_else(|| usage.get("output_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0),
        total_tokens: usage
            .get("total_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
    }
}

fn normalize_base_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        "https://api.openai.com/v1".to_string()
    } else {
        trimmed.to_string()
    }
}

fn is_reasoning_model(model: &str) -> bool {
    let m = model.to_ascii_lowercase();
    m.starts_with("o1")
        || m.starts_with("o3")
        || m.starts_with("o4")
        || m.starts_with("gpt-5")
        || m.starts_with("gpt-6")
}

fn build_request_body(model: &str, request: &ChatRequest) -> Result<Value, ProviderError> {
    let mut messages = Vec::new();
    messages.push(json!({ "role": "system", "content": request.system }));
    for msg in normalize_for_api(&request.messages) {
        match msg.role {
            Role::System => continue,
            Role::User => messages.push(json!({
                "role": "user",
                "content": msg.content
            })),
            Role::Assistant => {
                let mut obj = json!({
                    "role": "assistant",
                    "content": if msg.content.is_empty() { Value::String(String::new()) } else { Value::String(msg.content.clone()) }
                });
                if let Some(calls) = &msg.tool_calls {
                    if !calls.is_empty() {
                        obj["tool_calls"] = Value::Array(
                            calls
                                .iter()
                                .map(|call| {
                                    json!({
                                        "id": call.id,
                                        "type": "function",
                                        "function": {
                                            "name": call.name,
                                            "arguments": if call.arguments.trim().is_empty() { "{}" } else { &call.arguments }
                                        }
                                    })
                                })
                                .collect(),
                        );
                    }
                }
                messages.push(obj);
            }
            Role::Tool => messages.push(json!({
                "role": "tool",
                "tool_call_id": msg.tool_call_id.clone().unwrap_or_default(),
                "name": msg.name.clone().unwrap_or_default(),
                "content": msg.content
            })),
        }
    }

    let tools: Vec<Value> = request.tools.iter().map(tool_to_json).collect();

    let mut body = json!({
        "model": model,
        "messages": messages,
        "stream": false
    });
    if !tools.is_empty() {
        body["tools"] = Value::Array(tools);
        body["tool_choice"] = json!("auto");
    }
    if is_reasoning_model(model) {
        body["max_completion_tokens"] = json!(request.max_tokens);
    } else {
        body["max_tokens"] = json!(request.max_tokens);
        if let Some(temp) = request.temperature {
            body["temperature"] = json!(temp);
        }
    }
    Ok(body)
}

fn tool_to_json(tool: &ToolSchema) -> Value {
    json!({
        "type": "function",
        "function": {
            "name": tool.name,
            "description": tool.description,
            "parameters": tool.parameters
        }
    })
}

pub(crate) fn parse_openai_response(value: &Value) -> Result<ChatResponse, ProviderError> {
    if let Some(error) = value.get("error") {
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("provider returned an error object");
        return Err(ProviderError::fatal(message.to_string()));
    }
    let choices = value
        .get("choices")
        .and_then(Value::as_array)
        .ok_or_else(|| ProviderError::fatal("response is missing choices[]"))?;
    let choice = choices
        .first()
        .ok_or_else(|| ProviderError::fatal("response has an empty choices[] array"))?;
    let message = choice.get("message").unwrap_or(&Value::Null);
    let content = message
        .get("content")
        .map(content_to_text)
        .unwrap_or_default();
    let reasoning = message
        .get("reasoning_content")
        .or_else(|| message.get("reasoning"))
        .map(content_to_text)
        .filter(|s| !s.is_empty());
    let mut tool_calls = Vec::new();
    if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
        for call in calls {
            let id = call
                .get("id")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| new_id("call"));
            let function = call.get("function").unwrap_or(&Value::Null);
            let name = function
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if name.is_empty() {
                continue;
            }
            let arguments = match function.get("arguments") {
                Some(Value::String(s)) => s.clone(),
                Some(other) => other.to_string(),
                None => "{}".to_string(),
            };
            tool_calls.push(ToolCall {
                id,
                name,
                arguments,
            });
        }
    }
    let usage = value.get("usage").map(parse_usage).unwrap_or_default();
    if content.trim().is_empty() && tool_calls.is_empty() {
        return Err(ProviderError::empty(format!(
            "model returned an empty response (finish_reason: {:?}). If this is a local model, \
             check that it supports tool calling; otherwise retry or switch model.",
            choice.get("finish_reason").and_then(Value::as_str)
        )));
    }
    Ok(ChatResponse {
        content,
        reasoning,
        tool_calls,
        usage,
        finish_reason: choice
            .get("finish_reason")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

fn content_to_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| {
                part.get("text")
                    .and_then(Value::as_str)
                    .or_else(|| part.as_str())
                    .map(str::to_string)
            })
            .collect::<Vec<_>>()
            .join(""),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// Helper used by tests and the mock provider: build a canonical request body.
pub fn request_body_for_debug(model: &str, request: &ChatRequest) -> Result<Value> {
    build_request_body(model, request).map_err(|e| anyhow!(e.to_string()))
}

#[cfg(test)]
mod stream_tests {
    use super::*;
    use crate::message::Message;
    use axum::{body::Body, http::StatusCode, response::Response, routing::post, Router};

    async fn sse_handler() -> Response {
        let chunks = [
            "data: {\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"lo\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\
             \"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":\
             {\"arguments\":\"\\\"a.txt\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}],\
             \"usage\":{\"prompt_tokens\":5,\"completion_tokens\":3,\"total_tokens\":8}}\n\n",
            "data: [DONE]\n\n",
        ];
        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/event-stream")
            .body(Body::from(chunks.concat()))
            .unwrap()
    }

    #[tokio::test]
    async fn streams_text_deltas_and_tool_call_fragments() {
        let app = Router::new().route("/chat/completions", post(sse_handler));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let cfg = ProviderConfig {
            base_url: format!("http://{addr}"),
            ..Default::default()
        };
        let provider = OpenAiProvider::new("mock", "mock-1", &cfg, Some("secret".into())).unwrap();
        let request = ChatRequest {
            model: "mock-1".into(),
            system: "be terse".into(),
            messages: vec![Message::user("ping")],
            tools: vec![],
            max_tokens: 64,
            temperature: None,
        };

        let mut deltas = String::new();
        let response = provider
            .complete_stream(&request, &mut |delta| deltas.push_str(delta))
            .await
            .unwrap();
        assert_eq!(deltas, "Hello");
        assert_eq!(response.content, "Hello");
        assert_eq!(response.tool_calls.len(), 1);
        assert_eq!(response.tool_calls[0].name, "read_file");
        assert_eq!(response.tool_calls[0].arguments, "{\"path\":\"a.txt\"}");
        assert_eq!(response.usage.completion_tokens, 3);
        assert_eq!(response.finish_reason.as_deref(), Some("tool_calls"));
        task.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::Message;

    #[test]
    fn parses_text_and_usage() {
        let value = json!({
            "choices": [{
                "message": {"role":"assistant","content":"hello"},
                "finish_reason":"stop"
            }],
            "usage": {"prompt_tokens": 10, "completion_tokens": 2, "total_tokens": 12}
        });
        let out = parse_openai_response(&value).unwrap();
        assert_eq!(out.content, "hello");
        assert_eq!(out.usage.total_tokens, 12);
    }

    #[test]
    fn parses_tool_calls_and_reasoning() {
        let value = json!({
            "choices": [{
                "message": {
                    "content": null,
                    "reasoning_content": "thinking",
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": {"name": "read_file", "arguments": "{\"path\":\"a.txt\"}"}
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        });
        let out = parse_openai_response(&value).unwrap();
        assert_eq!(out.tool_calls.len(), 1);
        assert_eq!(out.tool_calls[0].name, "read_file");
        assert_eq!(out.reasoning.as_deref(), Some("thinking"));
    }

    #[test]
    fn endpoint_appends_chat_completions_once() {
        let mut cfg = ProviderConfig {
            base_url: "https://llm.example.com/v1".into(),
            ..Default::default()
        };
        let provider = OpenAiProvider::new("o", "m", &cfg, None).unwrap();
        assert_eq!(
            provider.endpoint(),
            "https://llm.example.com/v1/chat/completions"
        );
        cfg.base_url = "https://llm.example.com/v1/chat/completions".into();
        let provider = OpenAiProvider::new("o", "m", &cfg, None).unwrap();
        assert_eq!(
            provider.endpoint(),
            "https://llm.example.com/v1/chat/completions"
        );
    }

    #[test]
    fn parses_content_parts() {
        let value = json!({
            "choices": [{"message": {"content": [{"type":"text","text":"a"},{"type":"text","text":"b"}]}}]
        });
        let out = parse_openai_response(&value).unwrap();
        assert_eq!(out.content, "ab");
    }

    #[test]
    fn request_uses_reasoning_token_field() {
        let req = ChatRequest {
            model: "gpt-5".into(),
            system: "sys".into(),
            messages: vec![Message::user("hi")],
            tools: vec![],
            max_tokens: 100,
            temperature: Some(0.3),
        };
        let body = request_body_for_debug("gpt-5", &req).unwrap();
        assert!(body.get("max_completion_tokens").is_some());
        assert!(body.get("temperature").is_none());
    }
}
