//! Messaging channels: talk to the same agent loop from Telegram or from
//! any HTTP client through a webhook, mirroring Hermes' messaging gateway
//! (one gateway process, many platforms, conversation continuity per chat).
//!
//! - Telegram: long-poll `getUpdates`; each chat maps to a durable session
//!   (platform `telegram`), `/new`, `/status`, `/help`, `/stop` are handled
//!   locally, everything else is a normal agent turn. Set
//!   `channels.telegram_allowed_chats` to lock the bot down.
//! - Webhook: `POST /webhook {"chat_id": "...", "text": "..."}` runs a turn
//!   in the chat's session and returns `{"text": "..."}`. Optional bearer
//!   via `x-d-agent-token` header checked against `--token-env`.
//!
//! Agents are created with approvals denied by default (no approver is
//! attached): messaging turns can read and reason, dangerous tools are
//! refused rather than prompted to nobody. Set
//! `security.approval_mode = "never"` to allow them unattended.

use crate::agent::{Agent, AgentOptions, NoopCallbacks};
use crate::config::Config;
use crate::paths::Paths;
use anyhow::{anyhow, Context, Result};
use axum::{
    extract::State,
    routing::{get, post},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct ChannelState {
    #[serde(default)]
    chats: BTreeMap<String, String>,
    #[serde(default)]
    telegram_offset: u64,
}

fn load_state(path: &std::path::Path) -> ChannelState {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn save_state(path: &std::path::Path, state: &ChannelState) {
    if let Ok(text) = serde_json::to_string_pretty(state) {
        let _ = crate::util::atomic_write(path, &text);
    }
}

#[derive(Clone)]
struct ChannelRuntime {
    cfg: Arc<Config>,
    paths: Paths,
    agents: Arc<Mutex<BTreeMap<String, Arc<Mutex<Agent>>>>>,
    state: Arc<Mutex<ChannelState>>,
    state_path: PathBuf,
}

impl ChannelRuntime {
    fn new(cfg: Config, paths: Paths) -> Self {
        let state_path = paths.channels_file();
        let state = load_state(&state_path);
        Self {
            cfg: Arc::new(cfg),
            paths,
            agents: Arc::new(Mutex::new(BTreeMap::new())),
            state: Arc::new(Mutex::new(state)),
            state_path,
        }
    }

    async fn agent_for(&self, key: &str, platform: &str, title: &str) -> Result<Arc<Mutex<Agent>>> {
        {
            let cache = self.agents.lock().await;
            if let Some(agent) = cache.get(key) {
                return Ok(agent.clone());
            }
        }
        let options = AgentOptions {
            interactive: false,
            automatic_learning: self.cfg.learning.enabled,
            approver: None,
            delegate_depth: 0,
            cwd: None,
            title: Some(title.to_string()),
            quiet: true,
            platform: platform.to_string(),
            tool_output: None,
        };
        let stored = self.state.lock().await.chats.get(key).cloned();
        let agent = match stored {
            Some(id) => {
                match Agent::resume(
                    (*self.cfg).clone(),
                    self.paths.clone(),
                    options.clone(),
                    &id,
                ) {
                    Ok(agent) => agent,
                    Err(_) => Agent::new((*self.cfg).clone(), self.paths.clone(), options)?,
                }
            }
            None => Agent::new((*self.cfg).clone(), self.paths.clone(), options)?,
        };
        let session_id = agent.session_id().to_string();
        {
            let mut state = self.state.lock().await;
            state.chats.insert(key.to_string(), session_id);
            save_state(&self.state_path, &state);
        }
        let wrapped = Arc::new(Mutex::new(agent));
        let mut cache = self.agents.lock().await;
        cache.insert(key.to_string(), wrapped.clone());
        Ok(wrapped)
    }

    async fn handle(&self, key: &str, platform: &str, text: &str) -> Result<String> {
        let trimmed = text.trim();
        eprintln!(
            "[{platform}] {key}: {}",
            crate::util::truncate_chars(trimmed, 120)
        );
        match trimmed {
            "/new" | "/reset" | "new" => {
                self.agents.lock().await.remove(key);
                {
                    let mut state = self.state.lock().await;
                    state.chats.remove(key);
                    save_state(&self.state_path, &state);
                }
                let agent = self.agent_for(key, platform, "Channel session").await?;
                let agent = agent.lock().await;
                return Ok(format!(
                    "Started a fresh conversation ({}/{}, session {}).",
                    agent.provider(),
                    agent.model(),
                    agent.session_id()
                ));
            }
            "/status" | "status" => {
                let agent = self.agent_for(key, platform, "Channel session").await?;
                let agent = agent.lock().await;
                return Ok(format!(
                    "Session {}\nModel: {}/{}\nPlatform: {}",
                    agent.session_id(),
                    agent.provider(),
                    agent.model(),
                    platform
                ));
            }
            "/help" | "help" => {
                return Ok(
                    "Commands: /new fresh conversation · /status session info · /stop \
                     (turns run to completion; send no message to stay idle) · /help this text.\n\
                     Anything else is a normal prompt."
                        .into(),
                );
            }
            "/stop" => {
                return Ok("No turn is running right now; nothing to stop.".into());
            }
            _ => {}
        }
        let agent = self.agent_for(key, platform, "Channel session").await?;
        let mut agent = agent.lock().await;
        let result = agent.run_turn(text, &NoopCallbacks).await?;
        if result.text.trim().is_empty() {
            Ok("(the model produced no final answer)".into())
        } else {
            Ok(result.text)
        }
    }
}

fn http_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .connect_timeout(Duration::from_secs(20))
        .user_agent(format!("d-agent/{}", crate::VERSION))
        .build()
        .map_err(|e| anyhow!("building HTTP client: {e}"))
}

/// Telegram long-poll loop. Runs until the process is killed or the Bot API
/// persistently rejects the token.
pub async fn run_telegram(cfg: Config, paths: Paths, token: String) -> Result<()> {
    let allowed: Vec<String> = cfg.channels.telegram_allowed_chats.clone();
    let runtime = ChannelRuntime::new(cfg, paths);
    let client = http_client()?;
    let api = format!("https://api.telegram.org/bot{token}");
    loop {
        let offset = runtime.state.lock().await.telegram_offset;
        let url = format!("{api}/getUpdates?offset={offset}&timeout=25");
        let resp = match client.get(&url).send().await {
            Ok(resp) => resp,
            Err(err) => {
                eprintln!("telegram: getUpdates failed ({err}); retrying in 3s");
                tokio::time::sleep(Duration::from_secs(3)).await;
                continue;
            }
        };
        let status = resp.status();
        let text = match resp.text().await {
            Ok(text) => text,
            Err(err) => {
                eprintln!("telegram: reading response failed ({err}); retrying in 3s");
                tokio::time::sleep(Duration::from_secs(3)).await;
                continue;
            }
        };
        if !status.is_success() {
            eprintln!(
                "telegram: getUpdates HTTP {status}: {}",
                crate::util::truncate_chars(&text, 300)
            );
            tokio::time::sleep(Duration::from_secs(5)).await;
            continue;
        }
        let value: Value = match serde_json::from_str(&text) {
            Ok(value) => value,
            Err(_) => {
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
        };
        let updates = value
            .get("result")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut new_offset = offset;
        for update in &updates {
            let update_id = update.get("update_id").and_then(Value::as_u64).unwrap_or(0);
            new_offset = new_offset.max(update_id + 1);
            let Some(message) = update.get("message") else {
                continue;
            };
            let chat_id = message
                .pointer("/chat/id")
                .and_then(Value::as_i64)
                .map(|id| id.to_string())
                .unwrap_or_default();
            if chat_id.is_empty() {
                continue;
            }
            if !allowed.is_empty() && !allowed.iter().any(|a| a == &chat_id) {
                eprintln!("telegram: ignoring chat {chat_id} (not in telegram_allowed_chats)");
                continue;
            }
            let Some(incoming) = message.get("text").and_then(Value::as_str) else {
                continue;
            };
            let key = format!("telegram:{chat_id}");
            match runtime.handle(&key, "telegram", incoming).await {
                Ok(reply) => {
                    send_telegram(&client, &api, &chat_id, &reply).await;
                }
                Err(err) => {
                    send_telegram(&client, &api, &chat_id, &format!("error: {err:#}")).await;
                }
            }
        }
        if new_offset != offset {
            let mut state = runtime.state.lock().await;
            state.telegram_offset = new_offset;
            save_state(&runtime.state_path, &state);
        }
    }
}

async fn send_telegram(client: &reqwest::Client, api: &str, chat_id: &str, text: &str) {
    for chunk in text_chunks(text, 4000) {
        let body = json!({"chat_id": chat_id, "text": chunk});
        if let Err(err) = client
            .post(format!("{api}/sendMessage"))
            .json(&body)
            .send()
            .await
        {
            eprintln!("telegram: sendMessage failed: {err}");
        }
    }
}

fn text_chunks(text: &str, max: usize) -> Vec<String> {
    if text.len() <= max {
        return vec![text.to_string()];
    }
    let mut out = Vec::new();
    let mut rest = text;
    while rest.len() > max {
        let mut cut = max;
        while cut > 0 && !rest.is_char_boundary(cut) {
            cut -= 1;
        }
        out.push(rest[..cut].to_string());
        rest = &rest[cut..];
    }
    if !rest.is_empty() {
        out.push(rest.to_string());
    }
    out
}

// ------------------------------------------------------------------- webhook

#[derive(Debug, Deserialize)]
pub struct WebhookRequest {
    #[serde(default)]
    pub chat_id: Option<String>,
    pub text: String,
}

pub struct WebhookOptions {
    pub host: String,
    pub port: u16,
    /// Required `x-d-agent-token` value; empty disables the check.
    pub token: String,
}

#[derive(Clone)]
struct WebhookState {
    runtime: ChannelRuntime,
    token: String,
}

pub async fn run_webhook(cfg: Config, paths: Paths, options: WebhookOptions) -> Result<()> {
    let state = WebhookState {
        runtime: ChannelRuntime::new(cfg, paths),
        token: options.token,
    };
    let app = Router::new()
        .route("/health", get(|| async { Json(json!({"ok": true})) }))
        .route("/webhook", post(webhook_handler))
        .with_state(state);
    let addr = format!("{}:{}", options.host, options.port);
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .with_context(|| format!("binding webhook gateway on {addr}"))?;
    eprintln!("d-agent webhook gateway (webhook) listening on http://{addr}/webhook");
    axum::serve(listener, app)
        .await
        .map_err(|e| anyhow!("webhook gateway stopped: {e}"))
}

async fn webhook_handler(
    State(state): State<WebhookState>,
    headers: axum::http::HeaderMap,
    Json(request): Json<WebhookRequest>,
) -> Result<Json<Value>, (axum::http::StatusCode, Json<Value>)> {
    if !state.token.is_empty() {
        let provided = headers
            .get("x-d-agent-token")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if provided != state.token {
            return Err((
                axum::http::StatusCode::UNAUTHORIZED,
                Json(json!({"error": "invalid or missing x-d-agent-token"})),
            ));
        }
    }
    let chat_id = request
        .chat_id
        .clone()
        .filter(|c| !c.trim().is_empty())
        .unwrap_or_else(|| "default".into());
    let key = format!("webhook:{chat_id}");
    match state.runtime.handle(&key, "webhook", &request.text).await {
        Ok(text) => Ok(Json(json!({"chat_id": chat_id, "text": text}))),
        Err(err) => Err((
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("{err:#}")})),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_chunks_respect_the_cap_and_boundaries() {
        let long = "é".repeat(3000); // 6000 bytes, multibyte
        let chunks = text_chunks(&long, 1000);
        assert!(chunks.iter().all(|c| c.len() <= 1000));
        assert_eq!(chunks.concat(), long);
        assert_eq!(text_chunks("short", 4000), vec!["short".to_string()]);
    }

    #[test]
    fn channel_state_roundtrips() {
        let mut state = ChannelState::default();
        state.chats.insert("telegram:1".into(), "ses_x".into());
        state.telegram_offset = 42;
        let raw = serde_json::to_string(&state).unwrap();
        let parsed: ChannelState = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed.telegram_offset, 42);
        assert_eq!(parsed.chats["telegram:1"], "ses_x");
    }
}
