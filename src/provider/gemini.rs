//! Native Google Gemini (`generativelanguage.googleapis.com`) adapter.
//!
//! Wire format: `POST /v1beta/models/{model}:generateContent` for buffered
//! calls and `:streamGenerateContent?alt=sse` for streamed ones, with the
//! key in `x-goog-api-key`. Messages, tools, system instruction and usage
//! are translated from the neutral internal types; this is the same job
//! the OpenAI/Anthropic adapters do, for the third major wire format.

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

pub struct GeminiProvider {
    name: String,
    model: String,
    base_url: String,
    api_key: Option<String>,
    auth: AuthStyle,
    headers: Vec<(String, String)>,
    context_window: usize,
    client: reqwest::Client,
}

impl GeminiProvider {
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

    fn endpoint(&self, stream: bool) -> String {
        let action = if stream {
            "streamGenerateContent?alt=sse"
        } else {
            "generateContent"
        };
        format!("{}/v1beta/models/{}:{action}", self.base_url, self.model)
    }

    fn headers(&self) -> Result<reqwest::header::HeaderMap, ProviderError> {
        build_headers(self.api_key.as_deref(), self.auth, &self.headers, &[])
    }
}

#[async_trait]
impl Provider for GeminiProvider {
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
        let body = build_body(request);
        let resp = self
            .client
            .post(self.endpoint(false))
            .headers(self.headers()?)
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
        parse_gemini_response(&value)
    }

    async fn complete_stream(
        &self,
        request: &ChatRequest,
        on_delta: &mut (dyn for<'a> FnMut(&'a str) + Send),
    ) -> Result<ChatResponse, ProviderError> {
        use futures::StreamExt;
        let body = build_body(request);
        let resp = self
            .client
            .post(self.endpoint(true))
            .headers(self.headers()?)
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
            if matches!(status.as_u16(), 400 | 404 | 501) {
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
            let text = resp.text().await.unwrap_or_default();
            let value: Value = serde_json::from_str(&text).map_err(|e| {
                ProviderError::fatal(format!(
                    "{} returned a non-streaming, non-JSON response: {e}",
                    self.name
                ))
            })?;
            let response = parse_gemini_response(&value)?;
            if !response.content.is_empty() {
                on_delta(&response.content);
            }
            return Ok(response);
        }
        let mut state = GeminiStream::default();
        let mut sse = SseBuffer::default();
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk =
                chunk.map_err(|e| ProviderError::Transport(format!("reading stream: {e}")))?;
            for payload in sse.push(&String::from_utf8_lossy(&chunk)) {
                state.ingest(&payload, &self.name, on_delta);
            }
        }
        for payload in sse.flush() {
            state.ingest(&payload, &self.name, on_delta);
        }
        state.finish(&self.name)
    }
}

impl GeminiProvider {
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

#[derive(Default)]
struct GeminiStream {
    text: String,
    reasoning: String,
    calls: BTreeMap<usize, ToolCall>,
    call_seq: usize,
    usage: Usage,
    finish_reason: Option<String>,
}

impl GeminiStream {
    fn ingest(&mut self, payload: &str, name: &str, on_delta: &mut (dyn FnMut(&str) + Send)) {
        if payload == "[DONE]" {
            return;
        }
        let Ok(value) = serde_json::from_str::<Value>(payload) else {
            eprintln!("{name}: ignoring invalid streamed chunk");
            return;
        };
        let parsed = match parse_gemini_response(&value) {
            Ok(parsed) => parsed,
            Err(_) => return,
        };
        if !parsed.content.is_empty() {
            self.text.push_str(&parsed.content);
            on_delta(&parsed.content);
        }
        if let Some(reasoning) = &parsed.reasoning {
            self.reasoning.push_str(reasoning);
        }
        for call in parsed.tool_calls {
            let key = self.call_seq;
            self.call_seq += 1;
            self.calls.insert(key, call);
        }
        if parsed.usage.total_tokens > 0 {
            self.usage = parsed.usage;
        }
        if parsed.finish_reason.is_some() {
            self.finish_reason = parsed.finish_reason;
        }
    }

    fn finish(self, name: &str) -> Result<ChatResponse, ProviderError> {
        let tool_calls: Vec<ToolCall> = self.calls.into_values().collect();
        if self.text.trim().is_empty() && tool_calls.is_empty() {
            return Err(ProviderError::fatal(format!(
                "{name} returned no text and no tool calls in the stream"
            )));
        }
        Ok(ChatResponse {
            content: self.text,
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

fn normalize_base_url(raw: &str) -> String {
    let mut trimmed = raw.trim().trim_end_matches('/').to_string();
    if trimmed.is_empty() {
        return "https://generativelanguage.googleapis.com".into();
    }
    for suffix in ["/v1beta", "/v1"] {
        if let Some(stripped) = trimmed.strip_suffix(suffix) {
            trimmed = stripped.trim_end_matches('/').to_string();
            break;
        }
    }
    trimmed
}

fn build_body(request: &ChatRequest) -> Value {
    let mut generation = json!({"maxOutputTokens": request.max_tokens});
    if let Some(temp) = request.temperature {
        generation["temperature"] = json!(temp);
    }
    let mut body = json!({
        "systemInstruction": {"parts": [{"text": request.system}]},
        "contents": convert_messages(&request.messages),
        "generationConfig": generation,
    });
    if !request.tools.is_empty() {
        let declarations: Vec<Value> = request
            .tools
            .iter()
            .map(|tool| {
                json!({
                    "name": tool.name,
                    "description": tool.description,
                    "parameters": tool.parameters,
                })
            })
            .collect();
        body["tools"] = json!([{"functionDeclarations": declarations}]);
    }
    body
}

fn convert_messages(messages: &[Message]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for msg in normalize_for_api(messages) {
        let (role, parts): (&str, Vec<Value>) = match msg.role {
            Role::System => continue,
            Role::User => ("user", vec![json!({"text": msg.content})]),
            Role::Assistant => {
                let mut parts = Vec::new();
                if !msg.content.trim().is_empty() {
                    parts.push(json!({"text": msg.content}));
                }
                if let Some(calls) = &msg.tool_calls {
                    for call in calls {
                        let args: Value = serde_json::from_str(&call.arguments)
                            .unwrap_or_else(|_| json!({"__raw_arguments": call.arguments}));
                        parts.push(json!({
                            "functionCall": {"name": call.name, "args": args}
                        }));
                    }
                }
                if parts.is_empty() {
                    continue;
                }
                ("model", parts)
            }
            Role::Tool => {
                let name = msg.name.clone().unwrap_or_else(|| "tool".into());
                (
                    "user",
                    vec![json!({
                        "functionResponse": {
                            "name": name,
                            "response": {"result": msg.content}
                        }
                    })],
                )
            }
        };
        out.push(json!({"role": role, "parts": parts}));
    }
    out
}

pub(crate) fn parse_gemini_response(value: &Value) -> Result<ChatResponse, ProviderError> {
    let candidate = value
        .pointer("/candidates/0")
        .ok_or_else(|| ProviderError::fatal("gemini response had no candidates[0]"))?;
    let mut text = String::new();
    let mut reasoning = String::new();
    let mut tool_calls = Vec::new();
    if let Some(parts) = candidate
        .pointer("/content/parts")
        .and_then(Value::as_array)
    {
        for (idx, part) in parts.iter().enumerate() {
            if let Some(call) = part.get("functionCall") {
                let name = call
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                if name.is_empty() {
                    continue;
                }
                let args = call.get("args").cloned().unwrap_or_else(|| json!({}));
                let id = call
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("gemini_{idx}"));
                tool_calls.push(ToolCall {
                    id,
                    name,
                    arguments: serde_json::to_string(&args).unwrap_or_else(|_| "{}".into()),
                });
                continue;
            }
            if let Some(t) = part.get("text").and_then(Value::as_str) {
                if part
                    .get("thought")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    reasoning.push_str(t);
                } else {
                    text.push_str(t);
                }
            }
        }
    }
    let usage = parse_usage(value.pointer("/usageMetadata"));
    Ok(ChatResponse {
        content: text,
        reasoning: if reasoning.is_empty() {
            None
        } else {
            Some(reasoning)
        },
        tool_calls,
        usage,
        finish_reason: candidate
            .get("finishReason")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

fn parse_usage(meta: Option<&Value>) -> Usage {
    let Some(meta) = meta else {
        return Usage::default();
    };
    let get = |key: &str| meta.get(key).and_then(Value::as_u64).unwrap_or(0);
    let mut usage = Usage {
        prompt_tokens: get("promptTokenCount"),
        completion_tokens: get("candidatesTokenCount"),
        total_tokens: get("totalTokenCount"),
    };
    usage.normalize();
    usage
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::message::ToolSchema;

    #[test]
    fn builds_gemini_body_with_tools() {
        let request = ChatRequest {
            model: "gemini-2.5-flash".into(),
            system: "be brief".into(),
            messages: vec![
                Message::user("hi"),
                Message {
                    role: Role::Assistant,
                    content: String::new(),
                    tool_calls: Some(vec![ToolCall {
                        id: "gemini_0".into(),
                        name: "read_file".into(),
                        arguments: "{\"path\":\"a.txt\"}".into(),
                    }]),
                    tool_call_id: None,
                    name: None,
                    reasoning: None,
                },
                Message {
                    role: Role::Tool,
                    content: "contents".into(),
                    tool_calls: None,
                    tool_call_id: Some("gemini_0".into()),
                    name: Some("read_file".into()),
                    reasoning: None,
                },
            ],
            tools: vec![ToolSchema::new(
                "read_file",
                "read",
                json!({"type": "object", "properties": {"path": {"type": "string"}}}),
            )],
            max_tokens: 512,
            temperature: Some(0.2),
        };
        let body = build_body(&request);
        assert_eq!(body["systemInstruction"]["parts"][0]["text"], "be brief");
        assert_eq!(body["contents"][1]["role"], "model");
        assert_eq!(
            body["contents"][1]["parts"][0]["functionCall"]["name"],
            "read_file"
        );
        assert_eq!(
            body["contents"][2]["parts"][0]["functionResponse"]["name"],
            "read_file"
        );
        assert_eq!(
            body["tools"][0]["functionDeclarations"][0]["name"],
            "read_file"
        );
    }

    #[test]
    fn parses_text_and_function_calls() {
        let value = json!({
            "candidates": [{
                "content": {"parts": [
                    {"text": "hello"},
                    {"functionCall": {"name": "terminal", "args": {"command": "ls"}}}
                ]},
                "finishReason": "STOP"
            }],
            "usageMetadata": {"promptTokenCount": 3, "candidatesTokenCount": 5, "totalTokenCount": 8}
        });
        let parsed = parse_gemini_response(&value).unwrap();
        assert_eq!(parsed.content, "hello");
        assert_eq!(parsed.tool_calls.len(), 1);
        assert_eq!(parsed.tool_calls[0].name, "terminal");
        assert_eq!(parsed.usage.total_tokens, 8);
    }

    #[test]
    fn default_config_has_gemini_preset() {
        let cfg = Config::defaults();
        let gemini = cfg.providers.get("gemini").expect("gemini preset");
        assert_eq!(gemini.kind.as_str(), "gemini");
    }
}
