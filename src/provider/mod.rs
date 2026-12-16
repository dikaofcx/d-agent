pub mod anthropic;
pub mod gemini;
pub mod openai;

use crate::config::{AuthStyle, Config, ProviderConfig, ProviderKind};
use crate::message::{ChatRequest, ChatResponse};
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use serde_json::Value;
use std::sync::Arc;
use thiserror::Error;
use tokio::time::{sleep, Duration};

#[derive(Debug, Error)]
pub enum ProviderError {
    #[error("{message}")]
    Api {
        message: String,
        status: Option<u16>,
        retryable: bool,
    },
    #[error("{0}")]
    Transport(String),
}

impl ProviderError {
    pub fn api(status: u16, message: impl Into<String>) -> Self {
        Self::Api {
            message: message.into(),
            status: Some(status),
            retryable: matches!(status, 408 | 409 | 425 | 429 | 500..=599),
        }
    }

    /// An empty answer (reasoning model consumed the whole budget, or a
    /// provider glitch). Retryable once with a larger budget.
    pub fn empty(message: impl Into<String>) -> Self {
        Self::Api {
            message: message.into(),
            status: None,
            retryable: true,
        }
    }

    pub fn fatal(message: impl Into<String>) -> Self {
        Self::Api {
            message: message.into(),
            status: None,
            retryable: false,
        }
    }

    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Api { retryable, .. } => *retryable,
            Self::Transport(_) => true,
        }
    }

    /// Server-requested wait before retrying (Telegram-style and
    /// OpenRouter-style rate limits report one). Parsed from the message.
    pub fn retry_after(&self) -> Option<Duration> {
        let text = self.to_string();
        let idx = text.find("retry_after_seconds")?;
        let tail = &text[idx + "retry_after_seconds".len()..];
        let digits: String = tail
            .trim_start_matches(['"', ':'])
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '.')
            .collect();
        digits.parse::<f64>().ok().map(Duration::from_secs_f64)
    }

    pub fn status(&self) -> Option<u16> {
        match self {
            Self::Api { status, .. } => *status,
            Self::Transport(_) => None,
        }
    }
}

/// Incremental Server-Sent Events reader. Providers deliver arbitrary byte
/// chunks, so lines are reassembled here and only `data:` payloads are
/// returned. `event:` lines are ignored because both supported wire formats
/// also carry the event type inside the JSON payload.
#[derive(Debug, Default)]
pub(crate) struct SseBuffer {
    buffer: String,
}

impl SseBuffer {
    pub(crate) fn push(&mut self, chunk: &str) -> Vec<String> {
        self.buffer.push_str(chunk);
        let mut payloads = Vec::new();
        while let Some(newline) = self.buffer.find('\n') {
            let mut line = self.buffer[..newline].to_string();
            self.buffer.drain(..=newline);
            if line.ends_with('\r') {
                line.pop();
            }
            if let Some(data) = line.strip_prefix("data:") {
                let data = data.trim();
                if !data.is_empty() {
                    payloads.push(data.to_string());
                }
            }
        }
        payloads
    }

    /// Emits a final payload that arrived without a trailing newline.
    pub(crate) fn flush(&mut self) -> Vec<String> {
        let line = std::mem::take(&mut self.buffer);
        let trimmed = line.trim();
        trimmed
            .strip_prefix("data:")
            .map(|data| data.trim().to_string())
            .filter(|data| !data.is_empty())
            .into_iter()
            .collect()
    }
}

/// True when the provider answered with an SSE body. Gateways that silently
/// ignore `stream: true` answer with plain JSON, which is parsed as a buffered
/// response instead of being treated as an empty stream.
pub(crate) fn is_event_stream(resp: &reqwest::Response) -> bool {
    resp.headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.contains("text/event-stream"))
        .unwrap_or(false)
}

#[async_trait]
pub trait Provider: Send + Sync {
    fn name(&self) -> &str;
    fn model(&self) -> &str;
    fn context_window(&self) -> usize;
    async fn complete(&self, request: &ChatRequest) -> Result<ChatResponse, ProviderError>;

    /// Completes a request while delivering text deltas as they arrive. The
    /// default buffers and delivers the whole answer once, so every provider
    /// (and every test double) implements streaming without extra code.
    async fn complete_stream(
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

#[derive(Debug, Clone)]
pub struct ChainResponse {
    pub response: ChatResponse,
    pub provider: String,
    pub model: String,
}

pub struct ProviderChain {
    providers: Vec<Arc<dyn Provider>>,
    retries: usize,
}

impl ProviderChain {
    pub fn new(providers: Vec<Arc<dyn Provider>>) -> Self {
        Self {
            providers,
            retries: 2,
        }
    }

    /// The smallest window in the chain. A fallback provider with a smaller
    /// window would overflow if the primary's larger window were reported.
    pub fn context_window(&self) -> usize {
        self.providers
            .iter()
            .map(|p| p.context_window())
            .min()
            .unwrap_or(128_000)
    }

    pub fn primary_model(&self) -> String {
        self.providers
            .first()
            .map(|p| p.model().to_string())
            .unwrap_or_default()
    }

    pub fn primary_provider(&self) -> String {
        self.providers
            .first()
            .map(|p| p.name().to_string())
            .unwrap_or_default()
    }

    pub async fn complete(&self, mut request: ChatRequest) -> Result<ChainResponse> {
        if self.providers.is_empty() {
            return Err(anyhow!("no providers configured"));
        }
        let mut errors: Vec<String> = Vec::new();
        for provider in &self.providers {
            request.model = provider.model().to_string();
            for attempt in 0..=self.retries {
                match provider.complete(&request).await {
                    Ok(response) => {
                        return Ok(ChainResponse {
                            response,
                            provider: provider.name().to_string(),
                            model: provider.model().to_string(),
                        })
                    }
                    Err(err) => {
                        let retry = err.is_retryable() && attempt < self.retries;
                        if retry {
                            escalated_budget(&mut request, &err);
                            let requested = err.retry_after();
                            let delay = requested.unwrap_or_else(|| {
                                Duration::from_millis(match attempt {
                                    0 => 800,
                                    1 => 2_400,
                                    _ => 6_000,
                                })
                            });
                            eprintln!(
                                "provider {}:{} attempt {}/{} failed; retrying in {:.1}s: {}",
                                provider.name(),
                                provider.model(),
                                attempt + 1,
                                self.retries + 1,
                                delay.as_secs_f64(),
                                crate::util::truncate_chars(&err.to_string(), 300)
                            );
                            sleep(delay.min(Duration::from_secs(45))).await;
                            continue;
                        }
                        errors.push(format!("{}:{} — {err}", provider.name(), provider.model()));
                        break;
                    }
                }
            }
        }
        Err(chain_failure(errors))
    }

    /// Streaming twin of [`ProviderChain::complete`]. Only the first attempt
    /// streams: retries and fallbacks are buffered so a partial answer that
    /// failed mid-stream is never printed twice.
    pub async fn complete_stream<F>(
        &self,
        mut request: ChatRequest,
        on_delta: &mut F,
    ) -> Result<ChainResponse>
    where
        F: FnMut(&str) + Send,
    {
        if self.providers.is_empty() {
            return Err(anyhow!("no providers configured"));
        }
        let mut errors: Vec<String> = Vec::new();
        let mut may_stream = true;
        for provider in &self.providers {
            request.model = provider.model().to_string();
            for attempt in 0..=self.retries {
                let streamed = if may_stream && attempt == 0 {
                    may_stream = false;
                    provider.complete_stream(&request, on_delta).await
                } else {
                    provider.complete(&request).await
                };
                match streamed {
                    Ok(response) => {
                        return Ok(ChainResponse {
                            response,
                            provider: provider.name().to_string(),
                            model: provider.model().to_string(),
                        })
                    }
                    Err(err) => {
                        let retry = err.is_retryable() && attempt < self.retries;
                        if retry {
                            escalated_budget(&mut request, &err);
                            let requested = err.retry_after();
                            let delay = requested.unwrap_or_else(|| {
                                Duration::from_millis(match attempt {
                                    0 => 800,
                                    1 => 2_400,
                                    _ => 6_000,
                                })
                            });
                            eprintln!(
                                "provider {}:{} attempt {}/{} failed; retrying in {:.1}s: {}",
                                provider.name(),
                                provider.model(),
                                attempt + 1,
                                self.retries + 1,
                                delay.as_secs_f64(),
                                crate::util::truncate_chars(&err.to_string(), 300)
                            );
                            sleep(delay.min(Duration::from_secs(45))).await;
                            continue;
                        }
                        errors.push(format!("{}:{} — {err}", provider.name(), provider.model()));
                        break;
                    }
                }
            }
        }
        Err(chain_failure(errors))
    }
}

/// A reasoning model can burn the whole completion budget on hidden
/// tokens (`finish_reason: length`, empty visible answer). Double the
/// budget for the retry, capped so a runaway prompt stays bounded.
fn escalated_budget(request: &mut ChatRequest, err: &ProviderError) {
    let text = err.to_string();
    let truncated = text.contains("finish_reason: Some(\"length\")")
        || text.contains("empty streamed response")
        || text.contains("empty response");
    if truncated {
        let next = request.max_tokens.saturating_mul(2).min(32_768);
        if next > request.max_tokens {
            eprintln!(
                "provider retry: raising max_tokens {} -> {next}",
                request.max_tokens
            );
            request.max_tokens = next;
        }
    }
}

/// Final failure from a fully exhausted chain: one actionable message
/// instead of a bare list (the CLI also prints this verbatim).
fn chain_failure(errors: Vec<String>) -> anyhow::Error {
    let body = errors
        .iter()
        .map(|e| format!("  • {e}"))
        .collect::<Vec<_>>()
        .join("\n");
    let network = errors.iter().any(|e| {
        let lower = e.to_ascii_lowercase();
        lower.contains("connect failed")
            || lower.contains("dns")
            || lower.contains("timed out")
            || lower.contains("network")
    });
    let hint = if network {
        "\n\nThis looks like a network problem reaching the provider (DNS, VPN, offline, or a \
         wrong base_url). The surface keeps running; check connectivity and the provider \
         endpoint, then retry."
    } else {
        "\n\nThe surface keeps running; the next message retries. Check /model, provider \
         credits/rate limits, or add a fallback provider (agent.fallbacks in dagent.json)."
    };
    anyhow!("all providers failed:\n{body}\n{hint}")
}

pub fn build_chain(cfg: &Config, model_override: Option<&str>) -> Result<ProviderChain> {
    let mut providers: Vec<Arc<dyn Provider>> = Vec::new();
    let primary_model = model_override.unwrap_or(&cfg.agent.model);
    providers.push(build_one(
        &cfg.agent.provider,
        primary_model,
        cfg.active_provider()?,
    )?);
    for fallback in &cfg.agent.fallbacks {
        let Some(pcfg) = cfg.providers.get(&fallback.provider) else {
            continue;
        };
        if let Ok(provider) = build_one(&fallback.provider, &fallback.model, pcfg) {
            providers.push(provider);
        }
    }
    Ok(ProviderChain::new(providers))
}

/// Builds a single-provider chain for an explicit provider/model pair, used by
/// the learning reviewer when it is configured to run on a different model.
pub fn build_named_chain(cfg: &Config, provider: &str, model: &str) -> Result<ProviderChain> {
    let pcfg = cfg
        .providers
        .get(provider)
        .ok_or_else(|| anyhow!("provider '{provider}' is not configured"))?;
    Ok(ProviderChain::new(vec![build_one(provider, model, pcfg)?]))
}

pub fn build_one(name: &str, model: &str, cfg: &ProviderConfig) -> Result<Arc<dyn Provider>> {
    let api_key = cfg.resolved_api_key(name);
    if api_key.is_none() && cfg.needs_api_key() {
        let var = cfg
            .api_key_env
            .clone()
            .unwrap_or_else(|| format!("{}_API_KEY", name.to_ascii_uppercase()));
        return Err(anyhow!(
            "missing API key for provider '{name}'. Set {var} in the environment or ~/.d-agent/.env, \
             run with --api-key, or set providers.{name}.auth = \"none\" for a keyless gateway."
        ));
    }
    match cfg.kind {
        ProviderKind::Openai => Ok(Arc::new(openai::OpenAiProvider::new(
            name, model, cfg, api_key,
        )?)),
        ProviderKind::Anthropic => Ok(Arc::new(anthropic::AnthropicProvider::new(
            name, model, cfg, api_key,
        )?)),
        ProviderKind::Gemini => Ok(Arc::new(gemini::GeminiProvider::new(
            name, model, cfg, api_key,
        )?)),
    }
}

/// Builds request headers with a deterministic precedence:
/// protocol defaults, generated auth, then user-configured headers (which win).
pub(crate) fn build_headers(
    api_key: Option<&str>,
    auth: AuthStyle,
    headers: &[(String, String)],
    defaults: &[(&str, &str)],
) -> Result<reqwest::header::HeaderMap, ProviderError> {
    use reqwest::header::{HeaderMap, HeaderName, HeaderValue, AUTHORIZATION};

    fn name(value: &str) -> Result<HeaderName, ProviderError> {
        HeaderName::from_bytes(value.trim().as_bytes())
            .map_err(|e| ProviderError::fatal(format!("invalid header name '{value}': {e}")))
    }
    fn value_str(value: &str) -> Result<HeaderValue, ProviderError> {
        HeaderValue::from_str(value)
            .map_err(|e| ProviderError::fatal(format!("invalid header value: {e}")))
    }
    let mut map = HeaderMap::new();
    for (key, value) in defaults {
        map.insert(name(key)?, value_str(value)?);
    }
    if let Some(key) = api_key.filter(|k| !k.is_empty()) {
        match auth {
            AuthStyle::Bearer => {
                map.insert(AUTHORIZATION, value_str(&format!("Bearer {key}"))?);
            }
            AuthStyle::XApiKey => {
                map.insert(name("x-api-key")?, value_str(key)?);
            }
            AuthStyle::ApiKey => {
                map.insert(name("api-key")?, value_str(key)?);
            }
            AuthStyle::GoogApiKey => {
                map.insert(name("x-goog-api-key")?, value_str(key)?);
            }
            AuthStyle::Auto | AuthStyle::None => {}
        }
    }
    for (key, value) in headers {
        map.insert(name(key)?, value_str(value)?);
    }
    Ok(map)
}

fn http_client(timeout_secs: u64) -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(timeout_secs))
        .connect_timeout(Duration::from_secs(20))
        .user_agent(format!("d-agent/{}", crate::VERSION))
        .build()
        .map_err(|e| anyhow!("building HTTP client: {e}"))
}

/// Describes a reqwest transport failure with its cause chain and a
/// classification (connect/DNS/TLS vs timeout vs body read), so a retry
/// log line says *why* instead of only "error sending request".
pub(crate) fn describe_transport_error(err: &reqwest::Error) -> String {
    let mut parts: Vec<String> = Vec::new();
    if err.is_timeout() {
        parts.push("timed out".into());
    }
    if err.is_connect() {
        parts.push("connect failed (DNS, TLS or network)".into());
    }
    if err.is_body() || err.is_decode() {
        parts.push("response body/decode failed".into());
    }
    if err.is_redirect() {
        parts.push("redirect policy rejected".into());
    }
    if err.is_request() && parts.is_empty() {
        parts.push("request failed".into());
    }
    let mut source: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(err);
    let mut depth = 0;
    while let Some(cause) = source {
        let text = cause.to_string();
        if !text.trim().is_empty() && !parts.iter().any(|p| p.contains(&text)) {
            parts.push(text);
        }
        depth += 1;
        if depth >= 4 {
            break;
        }
        source = cause.source();
    }
    if parts.is_empty() {
        err.to_string()
    } else {
        parts.join(": ")
    }
}

pub(crate) fn truncate_error_body(body: &str) -> String {
    crate::util::truncate_chars(body.trim(), 2_000)
}

/// Models endpoint for the active provider, per wire format.
pub(crate) fn models_endpoint(cfg: &crate::config::ProviderConfig) -> String {
    use crate::config::ProviderKind;
    let base = cfg.base_url.trim().trim_end_matches('/');
    match cfg.kind {
        ProviderKind::Openai => format!("{base}/models"),
        ProviderKind::Anthropic => {
            if base.ends_with("/v1") {
                format!("{base}/models")
            } else {
                format!("{base}/v1/models")
            }
        }
        ProviderKind::Gemini => {
            let root = base
                .strip_suffix("/v1beta")
                .or_else(|| base.strip_suffix("/v1"))
                .unwrap_or(base);
            format!("{root}/v1beta/models")
        }
    }
}

/// Extracts model ids from an upstream models response, per wire format.
pub(crate) fn parse_model_ids(kind: crate::config::ProviderKind, value: &Value) -> Vec<String> {
    use crate::config::ProviderKind;
    match kind {
        ProviderKind::Gemini => value
            .get("models")
            .and_then(Value::as_array)
            .map(|models| {
                models
                    .iter()
                    .filter_map(|m| m.get("name").and_then(Value::as_str))
                    .map(|name| name.strip_prefix("models/").unwrap_or(name).to_string())
                    .filter(|name| !name.is_empty())
                    .collect()
            })
            .unwrap_or_default(),
        _ => value
            .get("data")
            .and_then(Value::as_array)
            .map(|models| {
                models
                    .iter()
                    .filter_map(|m| m.get("id").and_then(Value::as_str))
                    .map(str::to_string)
                    .filter(|id| !id.is_empty())
                    .collect()
            })
            .unwrap_or_default(),
    }
}

/// Lists the models a configured provider actually serves, via its
/// native models endpoint. Used by `d-agent provider models` and the
/// gateway's `/v1/models` passthrough.
pub async fn list_models(cfg: &Config, name: &str) -> Result<Vec<String>> {
    let pcfg = cfg
        .providers
        .get(name)
        .ok_or_else(|| anyhow!("provider '{name}' is not configured"))?;
    let api_key = pcfg.resolved_api_key(name);
    let defaults: &[(&str, &str)] = if pcfg.kind == ProviderKind::Anthropic {
        &[("anthropic-version", "2023-06-01")]
    } else {
        &[]
    };
    let headers = build_headers(
        api_key.as_deref(),
        pcfg.auth_style(),
        &pcfg
            .headers
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect::<Vec<_>>(),
        defaults,
    )?;
    let url = models_endpoint(pcfg);
    let resp = http_client(30)?
        .get(&url)
        .headers(headers)
        .send()
        .await
        .map_err(|e| anyhow!("GET {url}: {e}"))?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(anyhow!(
            "provider '{name}' models endpoint returned HTTP {status}: {}",
            crate::util::truncate_chars(&text, 400)
        ));
    }
    let value: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| anyhow!("{url} returned non-JSON ({e})"))?;
    Ok(parse_model_ids(pcfg.kind, &value))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_auth_follows_effective_style() {
        let bearer = build_headers(
            Some("secret"),
            AuthStyle::Auto.effective(ProviderKind::Openai),
            &[],
            &[],
        )
        .unwrap();
        assert_eq!(bearer["authorization"], "Bearer secret");
        assert!(bearer.get("x-api-key").is_none());

        let xkey = build_headers(
            Some("secret"),
            AuthStyle::Auto.effective(ProviderKind::Anthropic),
            &[],
            &[("anthropic-version", "2023-06-01")],
        )
        .unwrap();
        assert_eq!(xkey["x-api-key"], "secret");
        assert_eq!(xkey["anthropic-version"], "2023-06-01");
        assert!(xkey.get("authorization").is_none());
    }

    struct FixedProvider(usize);

    #[async_trait]
    impl Provider for FixedProvider {
        fn name(&self) -> &str {
            "fixed"
        }

        fn model(&self) -> &str {
            "fixed-1"
        }

        fn context_window(&self) -> usize {
            self.0
        }

        async fn complete(&self, _request: &ChatRequest) -> Result<ChatResponse, ProviderError> {
            Err(ProviderError::fatal("unused"))
        }
    }

    #[tokio::test]
    async fn transport_errors_name_the_cause() {
        let client = reqwest::Client::builder().build().unwrap();
        // Connection refused on loopback: fast, no external network.
        let err = client
            .get("http://127.0.0.1:1/never")
            .send()
            .await
            .expect_err("port 1 is closed");
        let described = describe_transport_error(&err);
        assert!(
            described.contains("connect failed")
                || described.contains("Connection refused")
                || described.contains("error"),
            "{described}"
        );
        assert_ne!(described, "error sending request", "{described}");
    }

    #[test]
    fn chain_reports_the_smallest_vendor_window() {
        let chain = ProviderChain::new(vec![
            Arc::new(FixedProvider(200_000)),
            Arc::new(FixedProvider(32_768)),
            Arc::new(FixedProvider(128_000)),
        ]);
        assert_eq!(chain.context_window(), 32_768);
        assert_eq!(ProviderChain::new(vec![]).context_window(), 128_000);
    }

    #[test]
    fn api_key_style_and_user_headers_win() {
        let headers = vec![
            ("api-key".to_string(), "user-key".to_string()),
            ("X-Org".to_string(), "demo".to_string()),
        ];
        let map = build_headers(
            Some("generated"),
            AuthStyle::ApiKey,
            &headers,
            &[("X-Default", "yes")],
        )
        .unwrap();
        assert_eq!(map["api-key"], "user-key");
        assert_eq!(map["x-org"], "demo");
        assert_eq!(map["x-default"], "yes");
    }

    #[test]
    fn none_style_omits_generated_auth() {
        let map = build_headers(Some("ignored"), AuthStyle::None, &[], &[]).unwrap();
        assert!(map.is_empty());
    }

    #[test]
    fn sse_buffer_reassembles_split_lines() {
        let mut buffer = SseBuffer::default();
        assert!(buffer.push("data: {\"a\":").is_empty());
        assert_eq!(
            buffer.push("1}\n\nevent: message_stop\ndata: [DONE]\n"),
            vec!["{\"a\":1}".to_string(), "[DONE]".to_string()]
        );
        assert!(buffer.push("\n").is_empty());
    }

    #[test]
    fn sse_buffer_flushes_unterminated_payload() {
        let mut buffer = SseBuffer::default();
        buffer.push("data: tail");
        assert_eq!(buffer.flush(), vec!["tail".to_string()]);
        assert!(buffer.flush().is_empty());
    }

    #[test]
    fn invalid_header_is_reported() {
        let err = build_headers(
            None,
            AuthStyle::None,
            &[("bad header".to_string(), "x".to_string())],
            &[],
        )
        .unwrap_err();
        assert!(err.to_string().contains("invalid header name"));
    }
}
