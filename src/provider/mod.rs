pub mod anthropic;
pub mod openai;

use crate::config::{AuthStyle, Config, ProviderConfig, ProviderKind};
use crate::message::{ChatRequest, ChatResponse};
use anyhow::{anyhow, Result};
use async_trait::async_trait;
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

    pub fn status(&self) -> Option<u16> {
        match self {
            Self::Api { status, .. } => *status,
            Self::Transport(_) => None,
        }
    }
}

#[async_trait]
pub trait Provider: Send + Sync {
    fn name(&self) -> &str;
    fn model(&self) -> &str;
    fn context_window(&self) -> usize;
    async fn complete(&self, request: &ChatRequest) -> Result<ChatResponse, ProviderError>;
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
            retries: 1,
        }
    }

    pub fn context_window(&self) -> usize {
        self.providers
            .first()
            .map(|p| p.context_window())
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
                            let delay = match attempt {
                                0 => 600,
                                _ => 1800,
                            };
                            sleep(Duration::from_millis(delay)).await;
                            continue;
                        }
                        errors.push(format!("{}:{} — {err}", provider.name(), provider.model()));
                        break;
                    }
                }
            }
        }
        Err(anyhow!(
            "all providers failed:\n{}",
            errors
                .iter()
                .map(|e| format!("  • {e}"))
                .collect::<Vec<_>>()
                .join("\n")
        ))
    }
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

pub(crate) fn truncate_error_body(body: &str) -> String {
    crate::util::truncate_chars(body.trim(), 2_000)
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
