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
use anyhow::{anyhow, bail, Context, Result};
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

/// One caller's failed `/pair` attempts, with a lockout deadline.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PairAttempt {
    #[serde(default)]
    failures: u32,
    #[serde(default)]
    locked_until: Option<String>,
}

const MAX_PAIR_FAILURES: u32 = 5;
const PAIR_LOCKOUT_SECS: i64 = 300;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PairingEntry {
    user_id: String,
    platform: String,
    code: String,
    expires_at: String,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct ChannelState {
    #[serde(default)]
    chats: BTreeMap<String, String>,
    #[serde(default)]
    telegram_offset: u64,
    /// Per-chat config overrides: {provider, model, temperature,
    /// system_message, personality, yolo}.
    #[serde(default)]
    overrides: BTreeMap<String, Value>,
    #[serde(default)]
    voice_modes: BTreeMap<String, String>,
    #[serde(default)]
    footer_modes: BTreeMap<String, String>,
    #[serde(default)]
    busy_modes: BTreeMap<String, String>,
    #[serde(default)]
    diff_modes: BTreeMap<String, String>,
    #[serde(default)]
    home: BTreeMap<String, String>,
    #[serde(default)]
    topics: BTreeMap<String, String>,
    #[serde(default)]
    pairing: BTreeMap<String, PairingEntry>,
    #[serde(default)]
    paired_users: Vec<String>,
    #[serde(default)]
    pair_attempts: BTreeMap<String, PairAttempt>,
    #[serde(default)]
    banned_users: Vec<String>,
    /// Per-chat standing goal, injected into every prompt.
    #[serde(default)]
    goals: BTreeMap<String, String>,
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
    started: std::time::Instant,
    #[allow(dead_code)]
    running: Arc<Mutex<BTreeMap<String, tokio::task::JoinHandle<()>>>>,
    /// Chat id → decision sender for a blocking approval request.
    pending_approvals: Arc<std::sync::Mutex<BTreeMap<String, std::sync::mpsc::Sender<bool>>>>,
    /// Bot API client/base, set once the channel knows them, for pickers.
    http: Arc<std::sync::Mutex<Option<(reqwest::Client, String)>>>,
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
            started: std::time::Instant::now(),
            running: Arc::new(Mutex::new(BTreeMap::new())),
            pending_approvals: Arc::new(std::sync::Mutex::new(BTreeMap::new())),
            http: Arc::new(std::sync::Mutex::new(None)),
        }
    }

    async fn agent_for(&self, key: &str, platform: &str, title: &str) -> Result<Arc<Mutex<Agent>>> {
        {
            let cache = self.agents.lock().await;
            if let Some(agent) = cache.get(key) {
                return Ok(agent.clone());
            }
        }
        let approver = self.telegram_approver(key);
        let options = AgentOptions {
            interactive: false,
            automatic_learning: self.cfg.learning.enabled,
            approver,
            delegate_depth: 0,
            cwd: None,
            title: Some(title.to_string()),
            quiet: true,
            platform: platform.to_string(),
            tool_output: None,
        };
        let stored = self.state.lock().await.chats.get(key).cloned();
        let effective = self.effective_cfg(key).await;
        let agent = match stored {
            Some(id) => {
                match Agent::resume(effective.clone(), self.paths.clone(), options.clone(), &id) {
                    Ok(agent) => agent,
                    Err(_) => Agent::new(effective, self.paths.clone(), options)?,
                }
            }
            None => Agent::new(effective, self.paths.clone(), options)?,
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

    async fn voice_mode(&self, key: &str) -> String {
        self.state
            .lock()
            .await
            .voice_modes
            .get(key)
            .cloned()
            .unwrap_or_else(|| "off".into())
    }

    async fn footer_on(&self, key: &str) -> bool {
        self.state
            .lock()
            .await
            .footer_modes
            .get(key)
            .map(|v| v == "on")
            .unwrap_or(false)
    }

    async fn session_summary(&self, key: &str) -> (String, String, String) {
        let session_id = {
            let state = self.state.lock().await;
            state.chats.get(key).cloned().unwrap_or_else(|| "?".into())
        };
        let (provider, model) = {
            let cache = self.agents.lock().await;
            let fallback = || {
                (
                    self.cfg.agent.provider.clone(),
                    self.cfg.agent.model.clone(),
                )
            };
            match cache.get(key) {
                Some(agent_arc) => match agent_arc.try_lock() {
                    Ok(agent) => (agent.provider(), agent.model()),
                    Err(_) => fallback(),
                },
                None => fallback(),
            }
        };
        (session_id, provider, model)
    }

    /// Applies per-chat overrides (model/temp/system/persona/yolo) to a
    /// fresh config clone for agent creation.
    /// Builds a blocking Telegram approver for a chat key when enabled.
    fn telegram_approver(&self, key: &str) -> Option<Arc<dyn crate::tools::Approver>> {
        if !self.cfg.channels.telegram_approvals {
            return None;
        }
        let rest = key.strip_prefix("telegram:")?;
        let (chat_id, thread_id) = match rest.split_once(":t") {
            Some((chat, thread)) => (chat.to_string(), thread.parse::<i64>().ok()),
            None => (rest.to_string(), None),
        };
        let var = &self.cfg.channels.telegram_token_env;
        let token = std::env::var(var).ok().filter(|t| !t.trim().is_empty())?;
        let base = Some(self.cfg.channels.telegram_api_base.trim().to_string())
            .filter(|v| !v.is_empty())
            .or_else(|| {
                std::env::var("D_AGENT_TELEGRAM_API")
                    .ok()
                    .map(|v| v.trim().trim_end_matches('/').to_string())
                    .filter(|v| !v.is_empty())
            })
            .unwrap_or_else(|| "https://api.telegram.org".to_string());
        let client = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(20))
            .user_agent(format!("d-agent/{}", crate::VERSION))
            .build()
            .ok()?;
        Some(Arc::new(TelegramApprover {
            client,
            api: format!("{base}/bot{token}"),
            chat_id,
            thread_id,
            pending: self.pending_approvals.clone(),
            timeout_secs: self.cfg.channels.telegram_approval_timeout_secs,
        }))
    }

    /// Resolves a pending approval from a `/approve` or `/deny` message.
    fn resolve_approval(&self, chat_id: &str, decision: bool) -> bool {
        let sender = self
            .pending_approvals
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(chat_id);
        match sender {
            Some(tx) => tx.send(decision).is_ok(),
            None => false,
        }
    }

    async fn effective_cfg(&self, key: &str) -> Config {
        let mut cfg = (*self.cfg).clone();
        let overrides = {
            let state = self.state.lock().await;
            state.overrides.get(key).cloned()
        };
        let Some(overrides) = overrides else {
            return cfg;
        };
        if let Some(model) = overrides.get("model").and_then(Value::as_str) {
            if !model.is_empty() {
                cfg.agent.model = model.to_string();
            }
        }
        if let Some(provider) = overrides.get("provider").and_then(Value::as_str) {
            if cfg.providers.contains_key(provider) {
                cfg.agent.provider = provider.to_string();
            }
        }
        if let Some(temp) = overrides.get("temperature") {
            cfg.agent.temperature = temp.as_f64().map(|v| v as f32);
        }
        if let Some(sys) = overrides.get("system_message") {
            cfg.agent.system_message = sys.as_str().map(str::to_string);
        }
        if let Some(persona) = overrides.get("personality") {
            cfg.agent.personality = persona.as_str().map(str::to_string);
        }
        if overrides.get("yolo").and_then(Value::as_bool) == Some(true) {
            cfg.security.approval_mode = crate::config::ApprovalMode::Never;
        }
        if cfg.validate().is_err() {
            return (*self.cfg).clone();
        }
        cfg
    }

    async fn set_override(&self, key: &str, field: &str, value: Value) {
        {
            let mut state = self.state.lock().await;
            let entry = state
                .overrides
                .entry(key.to_string())
                .or_insert_with(|| json!({}));
            if value.is_null() {
                entry.as_object_mut().map(|o| o.remove(field));
            } else if let Some(obj) = entry.as_object_mut() {
                obj.insert(field.to_string(), value);
            }
            save_state(&self.state_path, &state);
        }
        self.agents.lock().await.remove(key);
    }

    async fn handle(&self, key: &str, platform: &str, text: &str) -> Result<String> {
        self.handle_with_user(key, platform, text, None).await
    }

    async fn handle_live(
        &self,
        key: &str,
        platform: &str,
        text: &str,
        user_id: Option<&str>,
        live: Option<Arc<LiveEdit>>,
    ) -> Result<String> {
        let trimmed = text.trim();
        eprintln!(
            "[{platform}] {key}: {}",
            crate::util::truncate_chars(trimmed, 120)
        );
        let parsed = parse_slash(trimmed).or_else(|| {
            if matches!(trimmed, "new" | "status" | "help") {
                Some((trimmed.to_string(), String::new()))
            } else {
                None
            }
        });
        if let Some((cmd, args)) = &parsed {
            if !self.slash_allowed(platform, cmd, user_id).await {
                return Ok(format!(
                    "Command /{cmd} is not allowed for your account on this bot."
                ));
            }
            match self
                .dispatch_slash(key, platform, cmd, args, user_id, trimmed)
                .await?
            {
                SlashOutcome::Replied(reply) => return Ok(reply),
                SlashOutcome::Prompt(prompt) => {
                    return match live {
                        Some(live) => {
                            self.run_agent_prompt_live(key, platform, &prompt, live)
                                .await
                        }
                        None => self.run_agent_prompt(key, platform, &prompt).await,
                    };
                }
                SlashOutcome::Fallthrough => {}
                SlashOutcome::Handled => return Ok(String::new()),
            }
        }
        match live {
            Some(live) => {
                self.run_agent_prompt_live(key, platform, trimmed, live)
                    .await
            }
            None => self.run_agent_prompt(key, platform, trimmed).await,
        }
    }

    async fn handle_with_user(
        &self,
        key: &str,
        platform: &str,
        text: &str,
        user_id: Option<&str>,
    ) -> Result<String> {
        let trimmed = text.trim();
        eprintln!(
            "[{platform}] {key}: {}",
            crate::util::truncate_chars(trimmed, 120)
        );
        let parsed = parse_slash(trimmed).or_else(|| {
            if matches!(trimmed, "new" | "status" | "help") {
                Some((trimmed.to_string(), String::new()))
            } else {
                None
            }
        });
        if let Some((cmd, args)) = &parsed {
            if !self.slash_allowed(platform, cmd, user_id).await {
                return Ok(format!(
                    "Command /{cmd} is not allowed for your account on this bot."
                ));
            }
            match self
                .dispatch_slash(key, platform, cmd, args, user_id, trimmed)
                .await?
            {
                SlashOutcome::Replied(reply) => return Ok(reply),
                SlashOutcome::Prompt(prompt) => {
                    return self.run_agent_prompt(key, platform, &prompt).await;
                }
                SlashOutcome::Fallthrough => {}
                SlashOutcome::Handled => return Ok(String::new()),
            }
        }
        self.run_agent_prompt(key, platform, trimmed).await
    }

    fn set_http(&self, client: reqwest::Client, api: String) {
        *self.http.lock().unwrap_or_else(|e| e.into_inner()) = Some((client, api));
    }

    async fn send_keyboard(
        &self,
        chat_id: &str,
        thread_id: Option<i64>,
        text: &str,
        rows: Vec<Vec<(String, String)>>,
    ) -> bool {
        let (client, api) = match self.http.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            Some(pair) => pair,
            None => return false,
        };
        let keyboard: Vec<Vec<Value>> = rows
            .into_iter()
            .map(|row| {
                row.into_iter()
                    .map(|(label, data)| json!({"text": label, "callback_data": data}))
                    .collect()
            })
            .collect();
        let mut body = json!({
            "chat_id": chat_id,
            "text": text,
            "reply_markup": {"inline_keyboard": keyboard}
        });
        if let Some(thread) = thread_id {
            body["message_thread_id"] = json!(thread);
        }
        telegram_api_json(&client, &api, "sendMessage", body)
            .await
            .is_ok()
    }

    async fn goal_for(&self, key: &str) -> Option<String> {
        self.state
            .lock()
            .await
            .goals
            .get(key)
            .map(|g| g.trim().to_string())
            .filter(|g| !g.is_empty())
    }

    async fn prompt_with_goal(&self, key: &str, prompt: &str) -> String {
        match self.goal_for(key).await {
            Some(goal) => format!("[Current goal: {goal}]\n\n{prompt}"),
            None => prompt.to_string(),
        }
    }

    async fn run_agent_prompt(&self, key: &str, platform: &str, prompt: &str) -> Result<String> {
        let prompt = self.prompt_with_goal(key, prompt).await;
        let agent = self.agent_for(key, platform, "Channel session").await?;
        let mut agent = agent.lock().await;
        let result = agent.run_turn(&prompt, &NoopCallbacks).await?;
        if result.text.trim().is_empty() {
            Ok("(the model produced no final answer)".into())
        } else {
            Ok(result.text)
        }
    }

    /// Variant used by the Telegram loop when progressive streaming is
    /// enabled: deltas reach `live`, the final text is still returned.
    async fn run_agent_prompt_live(
        &self,
        key: &str,
        platform: &str,
        prompt: &str,
        live: Arc<LiveEdit>,
    ) -> Result<String> {
        let prompt = self.prompt_with_goal(key, prompt).await;
        let agent = self.agent_for(key, platform, "Channel session").await?;
        let mut agent = agent.lock().await;
        let callbacks = LiveCallbacks { live };
        let result = agent.run_turn(&prompt, &callbacks).await?;
        if result.text.trim().is_empty() {
            Ok("(the model produced no final answer)".into())
        } else {
            Ok(result.text)
        }
    }

    /// Slash-access tiering (Telegram): no admins configured = open;
    /// admins get everything; everyone else gets their allowed list
    /// (config or the safe defaults). Other platforms are ungated here
    /// (their own allowlists already ran).
    async fn slash_allowed(&self, platform: &str, cmd: &str, user_id: Option<&str>) -> bool {
        if platform != "telegram" {
            return true;
        }
        let cfg = &self.cfg.channels;
        if cfg.telegram_admin_users.is_empty() {
            return true;
        }
        let user = user_id.unwrap_or("");
        if cfg.telegram_admin_users.iter().any(|a| a == user) {
            return true;
        }
        if ADMIN_COMMANDS.contains(&cmd) {
            return false;
        }
        if cfg.telegram_user_commands.is_empty() {
            DEFAULT_USER_COMMANDS.contains(&cmd)
        } else {
            cfg.telegram_user_commands
                .iter()
                .any(|c| c.trim_start_matches('/') == cmd)
        }
    }

    async fn dispatch_slash(
        &self,
        key: &str,
        platform: &str,
        cmd: &str,
        args: &str,
        user_id: Option<&str>,
        original: &str,
    ) -> Result<SlashOutcome> {
        let args = args.trim();
        match cmd {
            "start" => {
                let (session_id, provider, model) = self.session_summary(key).await;
                Ok(SlashOutcome::Replied(format!(
                    "D Agent online — {provider}/{model} (session {session_id}).\n\\
                     Send any message to chat, or /help for commands."
                )))
            }
            "new" | "reset" | "clear" | "restart" => {
                if cmd == "restart" {
                    eprintln!("telegram: /restart starts a fresh session; the process is restarted by its service manager");
                }
                self.agents.lock().await.remove(key);
                {
                    let mut state = self.state.lock().await;
                    state.chats.remove(key);
                    save_state(&self.state_path, &state);
                }
                let agent = self.agent_for(key, platform, "Channel session").await?;
                let agent = agent.lock().await;
                Ok(SlashOutcome::Replied(format!(
                    "{}{}/{}, session {}).",
                    if cmd == "restart" {
                        "Started a fresh conversation (the gateway process is restarted by its service manager): "
                    } else {
                        "Started a fresh conversation ("
                    },
                    agent.provider(),
                    agent.model(),
                    agent.session_id()
                )))
            }
            "help" => Ok(SlashOutcome::Replied(help_text(platform))),
            "commands" => {
                let page: usize = args.parse().unwrap_or(0);
                Ok(SlashOutcome::Replied(commands_page(&self.paths, page)))
            }
            "ping" => Ok(SlashOutcome::Replied(format!(
                "pong · uptime {}s",
                self.started.elapsed().as_secs()
            ))),
            "version" => Ok(SlashOutcome::Replied(format!(
                "D Agent {} (Rust) · {platform} gateway · uptime {}s",
                crate::VERSION,
                self.started.elapsed().as_secs()
            ))),
            "whoami" => {
                let (session_id, provider, model) = self.session_summary(key).await;
                let scope = if key.contains(":t") {
                    "group_topic"
                } else if key.rsplit(':').next().unwrap_or("").starts_with('-') {
                    "group"
                } else {
                    "dm"
                };
                Ok(SlashOutcome::Replied(format!(
                    "Platform {platform} · scope {scope} · user {} · session {session_id}\nRunnable: {provider}/{model}",
                    user_id.unwrap_or("-")
                )))
            }
            "status" => {
                let agent = self.agent_for(key, platform, "Channel session").await?;
                let (session_id, provider, model) = {
                    let agent = agent.lock().await;
                    (
                        agent.session_id().to_string(),
                        agent.provider(),
                        agent.model(),
                    )
                };
                let state = self.state.lock().await;
                let mut extra = String::new();
                let mut show = |label: &str, map: &BTreeMap<String, String>| {
                    if let Some(v) = map.get(key) {
                        extra.push_str(&format!("\n{label}: {v}"));
                    }
                };
                show("voice", &state.voice_modes);
                show("footer", &state.footer_modes);
                show("busy", &state.busy_modes);
                show("diff", &state.diff_modes);
                Ok(SlashOutcome::Replied(format!(
                    "Session {session_id}\nModel: {provider}/{model}\nPlatform: {platform}{extra}"
                )))
            }
            "usage" | "stats" => {
                let (session_id, _, _) = self.session_summary(key).await;
                let store = crate::session::SessionStore::open(&self.paths.state_db())?;
                let totals = store.usage_totals(&session_id)?;
                let insights = store.insights_since(None)?;
                let mut out = format!(
                    "Session {session_id}: {} turn(s), {} tool call(s), {} prompt + {} completion tokens.",
                    totals.turns,
                    totals.tool_calls,
                    totals.prompt_tokens,
                    totals.completion_tokens
                );
                if self.cfg.limits.price_usd_per_mtok > 0.0 {
                    let cost = crate::agent::estimate_cost_usd(
                        totals.prompt_tokens + totals.completion_tokens,
                        self.cfg.limits.price_usd_per_mtok,
                    );
                    out.push_str(&format!("\nEstimated session cost: ${cost:.4}"));
                }
                out.push_str(&format!(
                    "\nAll time: {} sessions, {} turns, {} reviews, {} facts saved.",
                    insights.sessions, insights.turns, insights.reviews, insights.facts_saved
                ));
                Ok(SlashOutcome::Replied(out))
            }
            "model" => {
                let (_, provider, model) = self.session_summary(key).await;
                if args.is_empty() {
                    let choices = model_choices(&self.cfg);
                    let (chat_id, thread_id) = chat_and_thread(key);
                    if !chat_id.is_empty() && !choices.is_empty() {
                        let rows: Vec<Vec<(String, String)>> = choices
                            .iter()
                            .enumerate()
                            .map(|(index, (p, m))| {
                                (
                                    format!("{p}/{m}"),
                                    format!("sm:{index}"),
                                )
                            })
                            .map(|row| vec![row])
                            .collect();
                        if self
                            .send_keyboard(
                                &chat_id,
                                thread_id,
                                &format!(
                                    "Current model: {provider}/{model}\nChoose one:"
                                ),
                                rows,
                            )
                            .await
                        {
                            return Ok(SlashOutcome::Handled);
                        }
                    }
                    return Ok(SlashOutcome::Replied(format!(
                        "Current model: {provider}/{model}\nUsage: /model <provider>/<model> or /model <model>"
                    )));
                }
                let (prov, mdl) = match args.split_once('/') {
                    Some((p, m)) if self.cfg.providers.contains_key(p) => {
                        (p.to_string(), m.to_string())
                    }
                    _ => (provider.clone(), args.to_string()),
                };
                if !self.cfg.providers.contains_key(&prov) {
                    return Ok(SlashOutcome::Replied(format!(
                        "Unknown provider '{prov}'. Known: {}",
                        self.cfg.providers.keys().cloned().collect::<Vec<_>>().join(", ")
                    )));
                }
                self.set_override(key, "provider", json!(prov)).await;
                self.set_override(key, "model", json!(mdl)).await;
                let agent = self.agent_for(key, platform, "Channel session").await?;
                let agent = agent.lock().await;
                Ok(SlashOutcome::Replied(format!(
                    "Model set to {}/{}. New session started.",
                    agent.provider(),
                    agent.model()
                )))
            }
            "providers" => {
                let mut out = String::from("Configured providers:\n");
                for (name, pcfg) in &self.cfg.providers {
                    let active = if pcfg_model_active(&self.cfg, name) { " (active)" } else { "" };
                    out.push_str(&format!(
                        "- {name}{active} · {} · {}\n",
                        pcfg.kind,
                        pcfg.model.as_deref().unwrap_or("-")
                    ));
                }
                Ok(SlashOutcome::Replied(out.trim_end().to_string()))
            }
            "compress" => {
                let agent = self.agent_for(key, platform, "Channel session").await?;
                let mut agent = agent.lock().await;
                match agent.compact(&NoopCallbacks).await {
                    Ok(true) => Ok(SlashOutcome::Replied("Context compressed.".into())),
                    Ok(false) => Ok(SlashOutcome::Replied("Nothing to compact.".into())),
                    Err(err) => Ok(SlashOutcome::Replied(format!("compress error: {err:#}"))),
                }
            }
            "rollback" => {
                let agent = self.agent_for(key, platform, "Channel session").await?;
                let mut agent = agent.lock().await;
                let outcome = match args.parse::<usize>() {
                    Ok(keep) => agent.rewind_to(keep),
                    Err(_) => agent.undo_last_turn(),
                };
                match outcome {
                    Ok(0) => Ok(SlashOutcome::Replied("Nothing to roll back.".into())),
                    Ok(n) => Ok(SlashOutcome::Replied(format!(
                        "Rolled back {n} message(s)."
                    ))),
                    Err(err) => Ok(SlashOutcome::Replied(format!("rollback error: {err:#}"))),
                }
            }
            "rewind" => {
                match args.parse::<usize>() {
                    Ok(keep) => {
                        let agent = self.agent_for(key, platform, "Channel session").await?;
                        let mut agent = agent.lock().await;
                        match agent.rewind_to(keep) {
                            Ok(0) => Ok(SlashOutcome::Replied("Nothing to rewind.".into())),
                            Ok(n) => Ok(SlashOutcome::Replied(format!(
                                "Rewound: removed {n} message(s), kept first {keep}."
                            ))),
                            Err(err) => {
                                Ok(SlashOutcome::Replied(format!("rewind error: {err:#}")))
                            }
                        }
                    }
                    Err(_) => Ok(SlashOutcome::Replied(
                        "Usage: /rewind <messages-to-keep>".into(),
                    )),
                }
            }
            "undo" => {
                let agent = self.agent_for(key, platform, "Channel session").await?;
                let mut agent = agent.lock().await;
                match agent.undo_last_turn() {
                    Ok(0) => Ok(SlashOutcome::Replied("Nothing to undo.".into())),
                    Ok(n) => Ok(SlashOutcome::Replied(format!(
                        "Removed the last exchange ({n} message(s))."
                    ))),
                    Err(err) => Ok(SlashOutcome::Replied(format!("undo error: {err:#}"))),
                }
            }
            "retry" => {
                let agent = self.agent_for(key, platform, "Channel session").await?;
                let mut agent = agent.lock().await;
                match agent.retry_last(&NoopCallbacks).await {
                    Ok(result) => Ok(SlashOutcome::Replied(result.text)),
                    Err(err) => Ok(SlashOutcome::Replied(format!("retry error: {err:#}"))),
                }
            }
            "stop" => Ok(SlashOutcome::Replied(
                "Stopping is handled by the platform loop: send /stop again or wait for the turn to finish."
                    .into(),
            )),
            "memory" => {
                let store = crate::memory::MemoryStore::load(
                    self.paths.clone(),
                    self.cfg.memory.clone(),
                );
                let mut out = store.render_target(crate::memory::MemoryTarget::Memory);
                out.push('\n');
                out.push_str(&store.render_target(crate::memory::MemoryTarget::User));
                Ok(SlashOutcome::Replied(crate::util::truncate_chars(
                    &out, 3500,
                )))
            }
            "skills" => {
                let agent = self.agent_for(key, platform, "Channel session").await?;
                let cwd = {
                    let agent = agent.lock().await;
                    agent.cwd().to_path_buf()
                };
                let store = crate::skills::SkillsStore::new(
                    self.paths.clone(),
                    self.cfg.skills.clone(),
                );
                let skills = store.list(&cwd);
                if skills.is_empty() {
                    return Ok(SlashOutcome::Replied("No skills installed.".into()));
                }
                let mut out = format!("{} skill(s):\n", skills.len());
                for skill in &skills {
                    out.push_str(&format!("- {} · {}\n", skill.name, skill.description));
                }
                Ok(SlashOutcome::Replied(crate::util::truncate_chars(
                    &out, 3500,
                )))
            }
            "skill" => {
                if args.is_empty() {
                    return Ok(SlashOutcome::Replied("Usage: /skill <name>".into()));
                }
                let agent = self.agent_for(key, platform, "Channel session").await?;
                let mut agent = agent.lock().await;
                match agent.inject_skill(args) {
                    Ok(name) => Ok(SlashOutcome::Replied(format!(
                        "Loaded skill '{name}' into this session."
                    ))),
                    Err(err) => Ok(SlashOutcome::Replied(format!(
                        "could not load skill: {err:#}"
                    ))),
                }
            }
            "tools" => {
                let cfg = self.effective_cfg(key).await;
                let registry = crate::tools::ToolRegistry::standard(&cfg);
                let mut out = String::from("Tools:\n");
                for (name, tool) in registry.tools() {
                    let toolset = tool.toolset();
                    out.push_str(&format!("- {name} [{toolset}]\n"));
                }
                Ok(SlashOutcome::Replied(crate::util::truncate_chars(
                    out.trim_end(),
                    3500,
                )))
            }
            "voice" => {
                let mode = match args {
                    "" => {
                        return Ok(SlashOutcome::Replied(format!(
                            "Voice reply mode: {} (usage: /voice on|off|tts)",
                            self.voice_mode(key).await
                        )));
                    }
                    "on" | "enable" | "voice_only" => "voice_only",
                    "off" | "disable" => "off",
                    "tts" | "all" => "all",
                    other => {
                        return Ok(SlashOutcome::Replied(format!(
                            "Unknown voice mode '{other}' (use on, off or tts)"
                        )));
                    }
                };
                {
                    let mut state = self.state.lock().await;
                    state.voice_modes.insert(key.to_string(), mode.to_string());
                    save_state(&self.state_path, &state);
                }
                Ok(SlashOutcome::Replied(format!(
                    "Voice reply mode: {mode}"
                )))
            }
            "footer" => {
                let on = match args {
                    "on" | "enable" | "true" => true,
                    "off" | "disable" | "false" => false,
                    _ => self.footer_on(key).await,
                };
                {
                    let mut state = self.state.lock().await;
                    state
                        .footer_modes
                        .insert(key.to_string(), if on { "on" } else { "off" }.into());
                    save_state(&self.state_path, &state);
                }
                Ok(SlashOutcome::Replied(format!(
                    "Footer {}",
                    if on { "on" } else { "off" }
                )))
            }
            "yolo" => {
                let current = {
                    let state = self.state.lock().await;
                    state
                        .overrides
                        .get(key)
                        .and_then(|o| o.get("yolo"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                };
                let on = match args {
                    "on" | "enable" | "true" => true,
                    "off" | "disable" | "false" => false,
                    _ => !current,
                };
                self.set_override(key, "yolo", json!(on)).await;
                Ok(SlashOutcome::Replied(format!(
                    "Dangerous-command auto-approval {} for this chat.",
                    if on { "enabled" } else { "disabled" }
                )))
            }
            "busy" => {
                if !matches!(args, "queue" | "steer" | "interrupt") {
                    return Ok(SlashOutcome::Replied(format!(
                        "Busy mode: {} (usage: /busy queue|steer|interrupt)",
                        self.state
                            .lock()
                            .await
                            .busy_modes
                            .get(key)
                            .cloned()
                            .unwrap_or_else(|| "queue".into())
                    )));
                }
                {
                    let mut state = self.state.lock().await;
                    state.busy_modes.insert(key.to_string(), args.to_string());
                    save_state(&self.state_path, &state);
                }
                Ok(SlashOutcome::Replied(format!("Busy mode: {args}")))
            }
            "diff" => {
                if !matches!(args, "staged" | "all" | "session") {
                    return Ok(SlashOutcome::Replied(
                        "Usage: /diff staged|all|session (stored per chat, shown in /status)"
                            .into(),
                    ));
                }
                {
                    let mut state = self.state.lock().await;
                    state.diff_modes.insert(key.to_string(), args.to_string());
                    save_state(&self.state_path, &state);
                }
                Ok(SlashOutcome::Replied(format!("Diff mode: {args}")))
            }
            "set_home" => {
                {
                    let mut state = self.state.lock().await;
                    state.home.insert(platform.to_string(), key.to_string());
                    save_state(&self.state_path, &state);
                }
                Ok(SlashOutcome::Replied(format!(
                    "Home channel for {platform} set to this chat."
                )))
            }
            "reload_mcp" => {
                self.agents.lock().await.remove(key);
                Ok(SlashOutcome::Replied(
                    "MCP servers will be rediscovered on the next message.".into(),
                ))
            }
            "curator" => {
                let store = crate::session::SessionStore::open(&self.paths.state_db())?;
                let insights = store.insights_since(None)?;
                Ok(SlashOutcome::Replied(format!(
                    "Learning: {} review(s), {} fact(s) saved, {} skill(s) created, {} patched, {} load(s).\nJournal: `d-agent journey` for what changed and why.",
                    insights.reviews,
                    insights.facts_saved,
                    insights.skills_created,
                    insights.skills_patched,
                    insights.skill_uses
                )))
            }
            "system" => {
                if args.is_empty() || args == "off" {
                    if args == "off" {
                        self.set_override(key, "system_message", Value::Null).await;
                        return Ok(SlashOutcome::Replied(
                            "System prompt override cleared for this chat.".into(),
                        ));
                    }
                    let current = {
                        let state = self.state.lock().await;
                        state
                            .overrides
                            .get(key)
                            .and_then(|o| o.get("system_message"))
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    };
                    return Ok(SlashOutcome::Replied(match current {
                        Some(s) => format!("System prompt override:\n{s}"),
                        None => "No system prompt override. Usage: /system <text> or /system off"
                            .into(),
                    }));
                }
                self.set_override(key, "system_message", json!(args)).await;
                Ok(SlashOutcome::Replied(
                    "System prompt override set for this chat (new session started).".into(),
                ))
            }
            "persona" => {
                if args.is_empty() {
                    let current = self.effective_cfg(key).await;
                    let names = persona_choices(&self.paths);
                    let (chat_id, thread_id) = chat_and_thread(key);
                    if !chat_id.is_empty() && !names.is_empty() {
                        let rows: Vec<Vec<(String, String)>> = names
                            .iter()
                            .enumerate()
                            .map(|(index, name)| (name.clone(), format!("sp:{index}")))
                            .map(|row| vec![row])
                            .collect();
                        if self
                            .send_keyboard(
                                &chat_id,
                                thread_id,
                                &format!(
                                    "Personality: {}\nChoose one:",
                                    current.agent.personality.as_deref().unwrap_or("(none)")
                                ),
                                rows,
                            )
                            .await
                        {
                            return Ok(SlashOutcome::Handled);
                        }
                    }
                    let list = if names.is_empty() {
                        "No personalities installed.".to_string()
                    } else {
                        format!("Available: {}", names.join(", "))
                    };
                    return Ok(SlashOutcome::Replied(format!(
                        "Personality: {}\n{list}\nUsage: /persona <name> or /persona none",
                        current.agent.personality.as_deref().unwrap_or("(none)")
                    )));
                }
                if args == "none" || args == "off" {
                    self.set_override(key, "personality", Value::Null).await;
                    return Ok(SlashOutcome::Replied("Personality cleared.".into()));
                }
                match self.paths.personality_file(args) {
                    Ok(file) if file.exists() => {
                        self.set_override(key, "personality", json!(args)).await;
                        Ok(SlashOutcome::Replied(format!(
                            "Personality '{args}' selected for this chat."
                        )))
                    }
                    _ => Ok(SlashOutcome::Replied(format!(
                        "Personality '{args}' not found in {}",
                        self.paths.personalities_dir().display()
                    ))),
                }
            }
            "temp" => match args.parse::<f32>() {
                Ok(temp) if (0.0..=2.0).contains(&temp) => {
                    self.set_override(key, "temperature", json!(temp)).await;
                    Ok(SlashOutcome::Replied(format!(
                        "Temperature set to {temp} for this chat."
                    )))
                }
                _ => Ok(SlashOutcome::Replied(
                    "Usage: /temp <0.0-2.0>".into(),
                )),
            },
            "reasoning" => {
                let temp = match args {
                    "off" | "none" => None,
                    "low" => Some(0.2),
                    "medium" | "med" => Some(0.5),
                    "high" => Some(0.8),
                    "" => {
                        let current = self.effective_cfg(key).await.agent.temperature;
                        return Ok(SlashOutcome::Replied(format!(
                            "Reasoning preset (temperature): {current:?} · usage: /reasoning off|low|medium|high"
                        )));
                    }
                    other => {
                        return Ok(SlashOutcome::Replied(format!(
                            "Unknown reasoning preset '{other}'"
                        )));
                    }
                };
                let value = temp.map(|t| json!(t)).unwrap_or(Value::Null);
                self.set_override(key, "temperature", value).await;
                Ok(SlashOutcome::Replied(format!(
                    "Reasoning preset set (temperature {temp:?})."
                )))
            }
            "fast" => {
                let on = !matches!(args, "off" | "disable" | "false");
                let value = if on { json!(0.0) } else { Value::Null };
                self.set_override(key, "temperature", value).await;
                Ok(SlashOutcome::Replied(format!(
                    "Fast mode {} (temperature {}).",
                    if on { "on" } else { "off" },
                    if on { "0.0" } else { "default" }
                )))
            }
            "imagine" => {
                if args.is_empty() {
                    return Ok(SlashOutcome::Replied("Usage: /imagine <prompt>".into()));
                }
                Ok(SlashOutcome::Prompt(format!(
                    "[Use the generate_image tool with this prompt, save the image, then report its path.]\n{args}"
                )))
            }
            "search" => {
                if args.is_empty() {
                    return Ok(SlashOutcome::Replied("Usage: /search <query>".into()));
                }
                Ok(SlashOutcome::Prompt(format!(
                    "[Use the web_search tool for this query, then answer with sources.]\n{args}"
                )))
            }
            "logs" => {
                let mut out = String::new();
                let log = self.paths.approval_log();
                if let Ok(text) = std::fs::read_to_string(&log) {
                    let lines: Vec<&str> = text.lines().collect();
                    let tail = &lines[lines.len().saturating_sub(8)..];
                    if !tail.is_empty() {
                        out.push_str("Recent approvals:\n");
                        out.push_str(&tail.join("\n"));
                        out.push('\n');
                    }
                }
                match crate::session::SessionStore::open(&self.paths.state_db())
                    .and_then(|store| store.insights_since(None))
                {
                    Ok(i) => out.push_str(&format!(
                        "Journal: {} review event(s). Recent activity: `d-agent journey`, `d-agent insights`.",
                        i.reviews
                    )),
                    Err(_) => out.push_str("Journal unavailable."),
                }
                Ok(SlashOutcome::Replied(crate::util::truncate_chars(
                    &out, 3500,
                )))
            }
            "title" => {
                if args.is_empty() {
                    let agent = self.agent_for(key, platform, "Channel session").await?;
                    let agent = agent.lock().await;
                    Ok(SlashOutcome::Replied(format!(
                        "Session title: {}",
                        agent.session().title
                    )))
                } else {
                    let agent = self.agent_for(key, platform, "Channel session").await?;
                    let mut agent = agent.lock().await;
                    match agent.set_title(args) {
                        Ok(()) => Ok(SlashOutcome::Replied(format!("Title set to '{args}'."))),
                        Err(err) => {
                            Ok(SlashOutcome::Replied(format!("title error: {err:#}")))
                        }
                    }
                }
            }
            "approve" | "deny" => {
                let chat_id = key
                    .strip_prefix("telegram:")
                    .and_then(|rest| rest.split(':').next())
                    .unwrap_or("");
                let resolved = self.resolve_approval(chat_id, cmd == "approve");
                Ok(SlashOutcome::Replied(if resolved {
                    if cmd == "approve" {
                        "Approved. The command will run now.".into()
                    } else {
                        "Denied.".into()
                    }
                } else {
                    "No approval is pending in this chat.".into()
                }))
            }
            "ban" | "unban" => {
                let target = args.trim();
                if target.is_empty() {
                    return Ok(SlashOutcome::Replied(format!(
                        "Usage: /{cmd} <user_id>"
                    )));
                }
                let mut state = self.state.lock().await;
                let changed = set_banned(&mut state, target, cmd == "ban");
                save_state(&self.state_path, &state);
                Ok(SlashOutcome::Replied(if changed {
                    format!(
                        "{} user {target}.",
                        if cmd == "ban" { "Banned" } else { "Unbanned" }
                    )
                } else {
                    format!("User {target} was not in the list.")
                }))
            }
            "banned" => {
                let state = self.state.lock().await;
                if state.banned_users.is_empty() {
                    Ok(SlashOutcome::Replied("No banned users.".into()))
                } else {
                    Ok(SlashOutcome::Replied(format!(
                        "Banned users ({}):\n{}",
                        state.banned_users.len(),
                        state.banned_users.join("\n")
                    )))
                }
            }
            "global_reset" => {
                let count = {
                    let mut state = self.state.lock().await;
                    let count = state.chats.len();
                    state.chats.clear();
                    save_state(&self.state_path, &state);
                    count
                };
                self.agents.lock().await.clear();
                Ok(SlashOutcome::Replied(format!(
                    "Cleared {count} chat session(s). Everyone starts fresh."
                )))
            }
            "admin" => Ok(SlashOutcome::Replied(format!(
                "Admin commands:\n{}",
                ADMIN_COMMANDS
                    .iter()
                    .map(|c| format!("/{c}"))
                    .collect::<Vec<_>>()
                    .join("  ")
            ))),
            "goal" => {
                let mut state = self.state.lock().await;
                let reply = match args {
                    "" => match state.goals.get(key) {
                        Some(goal) => format!("Current goal:\n{goal}"),
                        None => "No goal set. Usage: /goal <text> (or /goal clear)".into(),
                    },
                    "clear" | "off" | "none" => {
                        state.goals.remove(key);
                        save_state(&self.state_path, &state);
                        "Goal cleared.".into()
                    }
                    text => {
                        state.goals.insert(key.to_string(), text.to_string());
                        save_state(&self.state_path, &state);
                        format!("Goal set:\n{text}")
                    }
                };
                Ok(SlashOutcome::Replied(reply))
            }
            "pair" => self.handle_pair(key, platform, args, user_id).await,
            "topic" => {
                if args.is_empty() {
                    return Ok(SlashOutcome::Replied(
                        "Usage: /topic <name> — creates a forum topic in this group (bot must be admin with manage-topics).".into(),
                    ));
                }
                {
                    let mut state = self.state.lock().await;
                    state.topics.insert(key.to_string(), args.to_string());
                    save_state(&self.state_path, &state);
                }
                Ok(SlashOutcome::Replied(format!(
                    "Topic '{args}' queued — the Telegram loop creates it with createForumTopic."
                )))
            }
            "broadcast" => {
                if args.is_empty() {
                    return Ok(SlashOutcome::Replied(
                        "Usage: /broadcast <message> (admins only)".into(),
                    ));
                }
                let chats: Vec<String> = {
                    let state = self.state.lock().await;
                    let mut chats: Vec<String> = state
                        .chats
                        .keys()
                        .filter_map(|k| k.strip_prefix("telegram:")?.split(':').next())
                        .map(str::to_string)
                        .collect();
                    chats.sort();
                    chats.dedup();
                    chats
                };
                Ok(SlashOutcome::Replied(format!(
                    "Broadcast target list ({} chat(s)): {}. Delivered by the Telegram loop.",
                    chats.len(),
                    chats.join(", ")
                )))
            }
            _ => {
                if let Some(custom) = crate::commands::find(&self.paths, cmd) {
                    let expanded = custom.expand(args);
                    return Ok(SlashOutcome::Prompt(expanded));
                }
                // Skill-name shortcut, like the REPL: /<skill-name> loads it.
                let agent = self.agent_for(key, platform, "Channel session").await?;
                let injected = {
                    let mut agent = agent.lock().await;
                    agent.inject_skill(cmd).is_ok()
                };
                if injected {
                    return Ok(SlashOutcome::Replied(format!(
                        "Loaded skill '{cmd}' into this session."
                    )));
                }
                let _ = original;
                Ok(SlashOutcome::Fallthrough)
            }
        }
    }

    /// Issues (or returns) a pairing code for an unauthorized DM.
    async fn offer_pairing(&self, user_id: &str) -> String {
        let mut state = self.state.lock().await;
        for entry in state.pairing.values() {
            if entry.platform == "telegram" && entry.user_id == user_id {
                return format!(
                    "This bot requires pairing. Your code is {} \u{2014} send it to the owner to approve (/pair {}).",
                    entry.code, entry.code
                );
            }
        }
        let code = crate::util::new_id("pair");
        let code = code.trim_start_matches("pair_").to_string();
        let expires = chrono::Utc::now() + chrono::Duration::hours(24);
        state.pairing.insert(
            user_id.to_string(),
            PairingEntry {
                user_id: user_id.to_string(),
                platform: "telegram".into(),
                code: code.clone(),
                expires_at: expires.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            },
        );
        save_state(&self.state_path, &state);
        format!(
            "This bot requires pairing. Your code is {code} \u{2014} send it to the owner, then try again."
        )
    }

    async fn handle_pair(
        &self,
        _key: &str,
        platform: &str,
        args: &str,
        user_id: Option<&str>,
    ) -> Result<SlashOutcome> {
        let code = args.trim();
        if code.is_empty() {
            return Ok(SlashOutcome::Replied(
                "Usage: /pair <code> (from an unauthorized DM asking to pair)".into(),
            ));
        }
        let admins = &self.cfg.channels.telegram_admin_users;
        let caller = user_id.unwrap_or("");
        let is_admin = admins.iter().any(|a| a == caller);
        if !admins.is_empty() && !is_admin {
            return Ok(SlashOutcome::Replied(
                "Pairing approval requires an admin.".into(),
            ));
        }
        let now = crate::util::now_rfc3339();
        let mut state = self.state.lock().await;
        if let Some(remaining) = pair_lockout_remaining(&state, caller, &now) {
            return Ok(SlashOutcome::Replied(format!(
                "Too many pairing attempts. Try again in {remaining}s."
            )));
        }
        let found_key = state
            .pairing
            .iter()
            .find(|(_, entry)| entry.code == code && entry.platform == platform)
            .map(|(k, _)| k.clone());
        let Some(pair_key) = found_key else {
            record_pair_failure(&mut state, caller);
            save_state(&self.state_path, &state);
            return Ok(SlashOutcome::Replied("Code not found or expired.".into()));
        };
        let entry = state.pairing.get(&pair_key).cloned().unwrap();
        if entry.expires_at < now {
            state.pairing.remove(&pair_key);
            save_state(&self.state_path, &state);
            return Ok(SlashOutcome::Replied(
                "Code expired. Ask the user to DM the bot again.".into(),
            ));
        }
        let grant = format!("{}:{}", entry.platform, entry.user_id);
        if !state.paired_users.iter().any(|u| u == &grant) {
            state.paired_users.push(grant);
        }
        state.pair_attempts.remove(caller);
        state.pairing.remove(&pair_key);
        save_state(&self.state_path, &state);
        Ok(SlashOutcome::Replied(format!(
            "Paired user {} on {}. They can now use the bot.",
            entry.user_id, entry.platform
        )))
    }
}

enum SlashOutcome {
    Replied(String),
    Prompt(String),
    Fallthrough,
    /// The command already sent its own message (inline keyboard picker).
    Handled,
}

const ADMIN_COMMANDS: &[&str] = &[
    "yolo",
    "ban",
    "unban",
    "banned",
    "global_reset",
    "admin",
    "reload_mcp",
    "set_home",
    "broadcast",
    "pair",
];

const DEFAULT_USER_COMMANDS: &[&str] = &[
    "start",
    "help",
    "commands",
    "status",
    "usage",
    "whoami",
    "version",
    "ping",
    "new",
    "reset",
    "clear",
    "restart",
    "memory",
    "skills",
    "skill",
    "tools",
    "model",
    "providers",
    "compress",
    "undo",
    "retry",
    "rollback",
    "rewind",
    "title",
    "imagine",
    "search",
    "approve",
    "deny",
    "goal",
];

/// (name, description, needs_args) — drives /help, /commands and setMyCommands.
pub const CHANNEL_COMMANDS: &[(&str, &str, bool)] = &[
    ("start", "Start and show session info", false),
    ("help", "Show available commands", false),
    ("commands", "List commands (paginated)", false),
    ("new", "Start a fresh conversation", false),
    (
        "restart",
        "Start a fresh session (process restarts via its supervisor)",
        false,
    ),
    ("reset", "Reset the conversation", false),
    ("clear", "Clear and start fresh", false),
    ("status", "Session, model and platform info", false),
    ("usage", "Token usage for this session and overall", false),
    ("stats", "Alias of /usage", false),
    ("whoami", "Your platform, scope and user id", false),
    ("version", "D Agent version and uptime", false),
    ("ping", "Check the bot is alive", false),
    ("model", "Show or switch model: /model provider/model", true),
    ("providers", "List configured providers", false),
    ("compress", "Compress older context now", false),
    (
        "rollback",
        "Rewind: /rollback N keeps first N messages",
        true,
    ),
    ("rewind", "Rewind to first N messages", true),
    ("undo", "Remove the last exchange", false),
    ("retry", "Re-run the last prompt", false),
    ("stop", "Stop the running turn (Telegram)", false),
    ("memory", "Show curated memory", false),
    ("skills", "List installed skills", false),
    ("skill", "Load a skill: /skill <name>", true),
    ("tools", "List available tools", false),
    ("voice", "Voice replies: /voice on|off|tts", true),
    ("footer", "Toggle reply footer: /footer on|off", true),
    ("yolo", "Toggle auto-approval: /yolo on|off", true),
    ("approve", "Approve the pending dangerous command", false),
    ("deny", "Deny the pending dangerous command", false),
    ("busy", "Busy behavior: /busy queue|steer|interrupt", true),
    ("diff", "Diff mode: /diff staged|all|session", true),
    ("set_home", "Mark this chat as the home channel", false),
    ("reload_mcp", "Rediscover MCP servers", false),
    ("curator", "Learning loop summary", false),
    ("system", "Set system prompt override: /system <text>", true),
    ("persona", "Select personality: /persona <name>", true),
    ("temp", "Set temperature: /temp <0.0-2.0>", true),
    ("reasoning", "Reasoning preset picker", true),
    ("fast", "Fast mode on/off", true),
    ("imagine", "Generate an image: /imagine <prompt>", true),
    ("search", "Web search: /search <query>", true),
    ("logs", "Recent approvals and journal pointers", false),
    ("title", "Show or rename session: /title <text>", true),
    (
        "goal",
        "Set a standing goal for this chat: /goal <text|clear>",
        true,
    ),
    ("pair", "Approve a pairing code (admin)", true),
    ("ban", "Ban a user id (admin): /ban <id>", true),
    ("unban", "Unban a user id (admin): /unban <id>", true),
    ("banned", "List banned user ids (admin)", false),
    ("global_reset", "Clear every chat session (admin)", false),
    ("admin", "List admin commands", false),
    ("topic", "Create a forum topic: /topic <name>", true),
    ("broadcast", "Broadcast to all chats (admin)", true),
];

fn pcfg_model_active(cfg: &Config, name: &str) -> bool {
    cfg.agent.provider == name
}

fn help_text(platform: &str) -> String {
    let mut out = String::from("D Agent commands (this chat):\n");
    for (name, desc, needs_args) in CHANNEL_COMMANDS {
        let suffix = if *needs_args { " …" } else { "" };
        out.push_str(&format!("/{name} · {desc}{suffix}\n"));
    }
    out.push_str(&format!(
        "\nAnything else is a normal prompt. Custom commands from {} also work.\nPlatform: {platform}",
        ""
    ));
    out
}

fn commands_page(paths: &Paths, page: usize) -> String {
    let mut entries: Vec<String> = CHANNEL_COMMANDS
        .iter()
        .map(|(name, desc, _)| format!("/{name} · {desc}"))
        .collect();
    for custom in crate::commands::discover(paths) {
        entries.push(format!("/{} (custom)", custom.name));
    }
    let page_size = 12usize;
    let pages = entries.len().div_ceil(page_size).max(1);
    let page = page.min(pages - 1);
    let start = page * page_size;
    let slice = &entries[start..(start + page_size).min(entries.len())];
    format!(
        "Commands (page {}/{}){}\n{}",
        page + 1,
        pages,
        if pages > 1 {
            format!(" · /commands {}", page + 2)
        } else {
            String::new()
        },
        slice.join("\n")
    )
}

/// Parses a leading slash command, stripping a trailing `@BotName`.
fn parse_slash(text: &str) -> Option<(String, String)> {
    let rest = text.strip_prefix('/')?;
    let mut parts = rest.splitn(2, char::is_whitespace);
    let raw_name = parts.next()?;
    let name = raw_name
        .split('@')
        .next()
        .unwrap_or(raw_name)
        .to_ascii_lowercase();
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return None;
    }
    Some((name, parts.next().unwrap_or("").trim().to_string()))
}

/// Adds or removes a user id from the ban list. Returns true when the
/// list actually changed.
fn set_banned(state: &mut ChannelState, user: &str, banned: bool) -> bool {
    let user = user.trim();
    if user.is_empty() {
        return false;
    }
    let present = state.banned_users.iter().any(|u| u == user);
    if banned && !present {
        state.banned_users.push(user.to_string());
        return true;
    }
    if !banned && present {
        state.banned_users.retain(|u| u != user);
        return true;
    }
    false
}

/// Payload for the `gateway_start` hook (one per running surface).
fn gateway_start_payload(platform: &str) -> Value {
    json!({
        "event": "gateway_start",
        "platform": platform,
        "pid": std::process::id(),
        "timestamp": crate::util::now_rfc3339(),
    })
}

async fn fire_gateway_start(cfg: &Config, platform: &str) {
    if !cfg.hooks.enabled || cfg.hooks.gateway_start.is_empty() {
        return;
    }
    let payload = gateway_start_payload(platform);
    let outcomes = crate::hooks::fire(
        &cfg.hooks.gateway_start,
        "gateway_start",
        &payload,
        std::time::Duration::from_secs(cfg.hooks.timeout_secs),
    )
    .await;
    if let Err(err) = crate::hooks::summarize("gateway_start", &outcomes) {
        eprintln!("gateway_start hook: {err:#}");
    }
}

/// Writes `channel_directory.json`: known Telegram chats with their
/// session ids and titles, for scripts and `send_message` targets.
pub fn build_directory(paths: &Paths) -> Result<String> {
    let state = load_state(&paths.channels_file());
    let store = crate::session::SessionStore::open(&paths.state_db())?;
    let mut entries: Vec<Value> = Vec::new();
    for (key, session_id) in &state.chats {
        let Some(rest) = key.strip_prefix("telegram:") else {
            continue;
        };
        let (chat_id, thread_id) = match rest.split_once(":t") {
            Some((chat, thread)) => (chat, thread.parse::<i64>().ok()),
            None => (rest, None),
        };
        let title = store
            .get_session(session_id)
            .ok()
            .flatten()
            .map(|session| session.title)
            .unwrap_or_default();
        entries.push(json!({
            "platform": "telegram",
            "chat_id": chat_id,
            "thread_id": thread_id,
            "session_id": session_id,
            "title": title,
        }));
    }
    entries.sort_by(|a, b| {
        a["chat_id"]
            .as_str()
            .cmp(&b["chat_id"].as_str())
            .then(a["thread_id"].as_i64().cmp(&b["thread_id"].as_i64()))
    });
    let directory = json!({
        "updated_at": crate::util::now_rfc3339(),
        "channels": entries,
    });
    let file = paths.root.join("channel_directory.json");
    crate::util::atomic_write(&file, &serde_json::to_string_pretty(&directory)?)?;
    let mut out = format!("{} channel(s) -> {}\n", entries.len(), file.display());
    for entry in &entries {
        let thread = entry["thread_id"]
            .as_i64()
            .map(|t| format!(":t{t}"))
            .unwrap_or_default();
        out.push_str(&format!(
            "  telegram:{}{thread}  {}\n",
            entry["chat_id"].as_str().unwrap_or(""),
            crate::util::truncate_chars(entry["title"].as_str().unwrap_or(""), 60)
        ));
    }
    Ok(out)
}

/// Pairing administration (`d-agent channels pairing ...`). These edit
/// the same `channels.json` the running channel uses, so an approval
/// applies on its next state read.
pub fn pairing_list(paths: &Paths) -> Result<String> {
    let state = load_state(&paths.channels_file());
    let mut out = String::new();
    out.push_str(&format!("Paired users: {}\n", state.paired_users.len()));
    for user in &state.paired_users {
        out.push_str(&format!("  {user}\n"));
    }
    out.push_str(&format!("Pending codes: {}\n", state.pairing.len()));
    let now = crate::util::now_rfc3339();
    for entry in state.pairing.values() {
        let expired = entry.expires_at < now;
        out.push_str(&format!(
            "  {}  {}  code {}{}\n",
            entry.platform,
            entry.user_id,
            entry.code,
            if expired { " (expired)" } else { "" }
        ));
    }
    Ok(out)
}

pub fn pairing_approve(paths: &Paths, code: &str) -> Result<String> {
    let file = paths.channels_file();
    let mut state = load_state(&file);
    let now = crate::util::now_rfc3339();
    let Some(pair_key) = state
        .pairing
        .iter()
        .find(|(_, entry)| entry.code == code.trim())
        .map(|(k, _)| k.clone())
    else {
        bail!("pairing code '{}' not found", code.trim());
    };
    let entry = state.pairing.remove(&pair_key).expect("just found");
    if entry.expires_at < now {
        save_state(&file, &state);
        bail!(
            "pairing code '{}' expired; ask the user to DM the bot again",
            code.trim()
        );
    }
    let grant = format!("{}:{}", entry.platform, entry.user_id);
    if !state.paired_users.iter().any(|u| u == &grant) {
        state.paired_users.push(grant.clone());
    }
    save_state(&file, &state);
    Ok(format!("Paired {grant}"))
}

pub fn pairing_revoke(paths: &Paths, user: &str) -> Result<String> {
    let file = paths.channels_file();
    let mut state = load_state(&file);
    let user = user.trim();
    let before = state.paired_users.len();
    state.paired_users.retain(|u| {
        u != user && !u.trim_start_matches("telegram:").eq(user) && u.trim_end_matches(user) != u
    });
    if state.paired_users.len() == before {
        bail!("'{user}' is not paired");
    }
    save_state(&file, &state);
    Ok(format!("Revoked pairing for {user}"))
}

pub fn pairing_clear(paths: &Paths) -> Result<String> {
    let file = paths.channels_file();
    let mut state = load_state(&file);
    let pending = state.pairing.len();
    state.pairing.clear();
    save_state(&file, &state);
    Ok(format!("Cleared {pending} pending pairing code(s)"))
}

/// Remaining lockout seconds for a pairing caller (`None` = allowed).
fn pair_lockout_remaining(state: &ChannelState, caller: &str, now: &str) -> Option<i64> {
    let attempt = state.pair_attempts.get(caller)?;
    let locked_until = attempt.locked_until.as_deref()?;
    if locked_until <= now {
        return None;
    }
    chrono::DateTime::parse_from_rfc3339(locked_until)
        .ok()
        .map(|until| {
            (until.with_timezone(&chrono::Utc) - chrono::Utc::now())
                .num_seconds()
                .max(1)
        })
}

/// Records a failed attempt; at the cap the caller is locked out.
fn record_pair_failure(state: &mut ChannelState, caller: &str) {
    let attempt = state.pair_attempts.entry(caller.to_string()).or_default();
    attempt.failures += 1;
    if attempt.failures >= MAX_PAIR_FAILURES {
        attempt.failures = 0;
        attempt.locked_until = Some(
            (chrono::Utc::now() + chrono::Duration::seconds(PAIR_LOCKOUT_SECS))
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        );
    }
}

/// Looks up a forum-topic skill binding. `thread_id` None matches a
/// binding without a thread (whole-chat binding).
fn topic_skill_for<'a>(
    cfg: &'a crate::config::ChannelsConfig,
    chat_id: &str,
    thread_id: Option<i64>,
) -> Option<&'a str> {
    cfg.telegram_topic_skills
        .iter()
        .find(|binding| {
            binding.chat_id == chat_id
                && (binding.thread_id == thread_id || binding.thread_id.is_none())
        })
        .map(|binding| binding.skill.as_str())
}

/// Groups configured with `telegram_require_mention` only answer when the
/// bot is @mentioned or the message replies to one of its messages.
fn group_message_ignored(message: &Value, require_mention: bool, bot_username: &str) -> bool {
    if !require_mention || bot_username.is_empty() {
        return false;
    }
    let chat_type = message
        .pointer("/chat/type")
        .and_then(Value::as_str)
        .unwrap_or("");
    if chat_type == "private" {
        return false;
    }
    let text = message
        .get("text")
        .or_else(|| message.get("caption"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    if text.contains(&format!("@{}", bot_username.to_ascii_lowercase())) {
        return false;
    }
    let reply_to_bot = message
        .pointer("/reply_to_message/from/is_bot")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    !reply_to_bot
}

/// Resolves the bot username (`getMe`), preferring the configured value.
async fn fetch_bot_username(client: &reqwest::Client, api: &str, configured: &str) -> String {
    if !configured.trim().is_empty() {
        return configured.trim().to_string();
    }
    match telegram_api_json(client, api, "getMe", json!({})).await {
        Ok(value) => value
            .pointer("/result/username")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        Err(err) => {
            eprintln!("telegram: getMe failed ({err}); mention checks disabled");
            String::new()
        }
    }
}

/// Registers the slash-command menu via setMyCommands. Telegram
/// rejects hyphens and argument-taking commands are skipped (picking a
/// menu item sends only `/name`), so entries are sanitized + validated.
async fn register_telegram_commands(
    client: &reqwest::Client,
    api: &str,
    cfg: &crate::config::ChannelsConfig,
) {
    let max = cfg.telegram_max_commands.clamp(1, 100);
    let mut commands: Vec<Value> = Vec::new();
    for (name, desc, needs_args) in CHANNEL_COMMANDS {
        if *needs_args
            && !matches!(
                *name,
                "model" | "skill" | "voice" | "temp" | "system" | "persona"
            )
        {
            // Argument-taking menu items would send a bare /cmd; keep a
            // few whose default action is still useful.
            continue;
        }
        let safe: String = name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        if safe.is_empty()
            || safe.len() > 32
            || !safe.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            continue;
        }
        let description: String = desc.chars().take(40).collect();
        commands.push(json!({"command": safe, "description": description}));
        if commands.len() >= max {
            break;
        }
    }
    let body = json!({"commands": commands, "scope": {"type": "default"}});
    if let Err(err) = telegram_api_json(client, api, "setMyCommands", body).await {
        eprintln!("telegram: setMyCommands failed: {err}");
    }
}

/// Creates forum topics queued via `/topic <name>` (DM pairing with
/// Bot API 9.4+ works when the bot can create topics in that chat).
async fn create_pending_topics(runtime: &ChannelRuntime, client: &reqwest::Client, api: &str) {
    let pending: Vec<(String, String)> = {
        let state = runtime.state.lock().await;
        state
            .topics
            .iter()
            .filter(|(_, name)| !name.is_empty())
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    };
    for (key, name) in pending {
        let chat_id = key
            .strip_prefix("telegram:")
            .and_then(|rest| rest.split(':').next())
            .unwrap_or("");
        if chat_id.is_empty() {
            continue;
        }
        let body = json!({"chat_id": chat_id, "name": name});
        match telegram_api_json(client, api, "createForumTopic", body).await {
            Ok(_) => {
                let mut state = runtime.state.lock().await;
                state.topics.remove(&key);
                save_state(&runtime.state_path, &state);
                eprintln!("telegram: created topic '{name}' in {chat_id}");
            }
            Err(err) => {
                eprintln!("telegram: createForumTopic failed for {chat_id}: {err}");
                let mut state = runtime.state.lock().await;
                state.topics.remove(&key);
                save_state(&runtime.state_path, &state);
            }
        }
    }
}

/// Progressive-edit streaming for Telegram: buffers deltas, sends a
/// placeholder, then edits it at most every 1.2s (and only when the
/// rendered text actually changed). Returns the last rendered text so
/// the caller can skip a duplicate final send.
struct LiveEdit {
    client: reqwest::Client,
    api: String,
    chat_id: String,
    thread_id: Option<i64>,
    /// `sendMessageDraft` is private-chat only; auto/draft modes try it
    /// first and fall back to sendMessage+edit when it is rejected.
    use_draft: bool,
    draft_id: String,
    draft_ok: std::sync::Arc<std::sync::atomic::AtomicBool>,
    message_id: std::sync::Arc<std::sync::atomic::AtomicI64>,
    buffer: std::sync::Mutex<String>,
    rendered_len: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    last_edit: std::sync::Mutex<std::time::Instant>,
    sent_draft: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

/// Streaming strategy: private chats may use native drafts in auto/draft
/// mode; groups and topics always use progressive edits.
fn stream_uses_draft(transport: &str, is_private: bool) -> bool {
    matches!(transport, "auto" | "draft") && is_private
}

impl LiveEdit {
    fn new(
        client: reqwest::Client,
        api: String,
        chat_id: String,
        thread_id: Option<i64>,
        transport: &str,
        is_private: bool,
    ) -> Arc<Self> {
        Arc::new(Self {
            client,
            api,
            chat_id,
            thread_id,
            use_draft: stream_uses_draft(transport, is_private),
            draft_id: crate::util::new_id("draft"),
            draft_ok: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
            message_id: std::sync::Arc::new(std::sync::atomic::AtomicI64::new(0)),
            buffer: std::sync::Mutex::new(String::new()),
            rendered_len: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            last_edit: std::sync::Mutex::new(std::time::Instant::now()),
            sent_draft: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        })
    }

    fn push(&self, delta: &str) {
        if delta.is_empty() {
            return;
        }
        if let Ok(mut buf) = self.buffer.lock() {
            buf.push_str(delta);
        }
        self.flush(false);
    }

    /// Appends a progress line (`/tool …`) to the streamed placeholder.
    fn push_note(&self, note: &str) {
        if let Ok(mut buf) = self.buffer.lock() {
            if !buf.ends_with('\n') && !buf.is_empty() {
                buf.push('\n');
            }
            buf.push_str(note);
            buf.push('\n');
        }
        self.flush(true);
    }

    fn flush(&self, force: bool) {
        use std::sync::atomic::Ordering;
        let now = std::time::Instant::now();
        let should_edit = force || {
            let last = self.last_edit.lock().map(|t| *t).unwrap_or(now);
            now.duration_since(last) >= Duration::from_millis(1200)
        };
        if !should_edit {
            return;
        }
        let text = self
            .buffer
            .lock()
            .map(|b| crate::util::truncate_chars(&b, 3800))
            .unwrap_or_default();
        if text.trim().is_empty() {
            return;
        }
        let sent = self.rendered_len.load(Ordering::Relaxed);
        let rendered = text.chars().count();
        if rendered <= sent {
            return;
        }
        if let Ok(mut last) = self.last_edit.lock() {
            *last = now;
        }
        let client = self.client.clone();
        let api = self.api.clone();
        let chat_id = self.chat_id.clone();
        let thread_id = self.thread_id;
        let draft_id = self.draft_id.clone();
        let use_draft = self.use_draft && self.draft_ok.load(Ordering::Relaxed);
        let draft_ok = self.draft_ok.clone();
        let sent_draft = self.sent_draft.clone();
        let existing = self.message_id.load(Ordering::Relaxed);
        let message_id = self.message_id.clone();
        let rendered_len = self.rendered_len.clone();
        tokio::spawn(async move {
            if use_draft {
                let mut body = json!({
                    "chat_id": chat_id,
                    "draft_id": draft_id,
                    "text": text,
                });
                if let Some(thread) = thread_id {
                    body["message_thread_id"] = json!(thread);
                }
                match telegram_api_json(&client, &api, "sendMessageDraft", body).await {
                    Ok(_) => {
                        sent_draft.store(true, Ordering::Relaxed);
                        rendered_len.store(rendered, Ordering::Relaxed);
                        return;
                    }
                    Err(err) => {
                        eprintln!(
                            "telegram: sendMessageDraft unsupported ({err}); falling back to edits"
                        );
                        draft_ok.store(false, Ordering::Relaxed);
                    }
                }
            }
            if existing == 0 {
                let mut body = json!({"chat_id": chat_id, "text": text});
                if let Some(thread) = thread_id {
                    body["message_thread_id"] = json!(thread);
                }
                if let Ok(value) = telegram_api_json(&client, &api, "sendMessage", body).await {
                    if let Some(mid) = value.pointer("/result/message_id").and_then(Value::as_i64) {
                        message_id.store(mid, Ordering::Relaxed);
                    }
                }
            } else {
                let body = json!({"chat_id": chat_id, "message_id": existing, "text": text});
                let _ = telegram_api_json(&client, &api, "editMessageText", body).await;
            }
            rendered_len.store(rendered, Ordering::Relaxed);
        });
    }

    /// Removes the streaming placeholder so the final formatted reply
    /// is not duplicated. A draft is replaced by the final message, so
    /// nothing is deleted in that mode.
    async fn discard(&self) {
        use std::sync::atomic::Ordering;
        if self.sent_draft.load(Ordering::Relaxed) {
            return;
        }
        let existing = self.message_id.load(Ordering::Relaxed);
        if existing == 0 {
            return;
        }
        let body = json!({"chat_id": self.chat_id, "message_id": existing});
        let _ = telegram_api_json(&self.client, &self.api, "deleteMessage", body).await;
        self.message_id.store(0, Ordering::Relaxed);
    }

    /// True when a native draft carried the stream (the final message
    /// must still be sent so the answer persists).
    fn used_draft(&self) -> bool {
        self.sent_draft.load(std::sync::atomic::Ordering::Relaxed)
    }
}

struct LiveCallbacks {
    live: Arc<LiveEdit>,
}

impl crate::agent::AgentCallbacks for LiveCallbacks {
    fn on_assistant_delta(&self, text: &str) {
        self.live.push(text);
    }
    fn on_assistant_text(&self, _text: &str) {}
    fn on_tool_start(&self, _call_id: &str, name: &str, _args: &str) {
        self.live.push_note(&format!("\u{23f3} {name} \u{2026}"));
    }
    fn on_tool_result(&self, _call_id: &str, name: &str, _output: &str, is_error: bool) {
        let mark = if is_error { "\u{2717}" } else { "\u{2713}" };
        self.live.push_note(&format!("{mark} {name}"));
    }
}

/// True when the streamed placeholder already equals the final answer
/// (so the formatted final send would duplicate it).
fn streaming_matches_final(live: &Arc<LiveEdit>, outcome: &Result<String>) -> bool {
    // A draft is a transient placeholder: the final answer must still be
    // sent as a real message.
    if live.used_draft() {
        return false;
    }
    let Ok(reply) = outcome else {
        return false;
    };
    let buffered = live
        .buffer
        .lock()
        .map(|b| b.trim().to_string())
        .unwrap_or_default();
    !buffered.is_empty() && buffered == reply.trim()
}

/// Bot API base. Precedence: `channels.telegram_api_base`, then
/// `D_AGENT_TELEGRAM_API` (local Bot API server or test double), then
/// the public API.
fn telegram_api_base_with(cfg: &crate::config::ChannelsConfig, token: &str) -> String {
    let base = Some(cfg.telegram_api_base.trim().to_string())
        .filter(|v| !v.is_empty())
        .or_else(|| {
            std::env::var("D_AGENT_TELEGRAM_API")
                .ok()
                .map(|v| v.trim().trim_end_matches('/').to_string())
                .filter(|v| !v.is_empty())
        })
        .unwrap_or_else(|| "https://api.telegram.org".to_string());
    // Include the /bot{token} suffix here: callers append method names.
    format!("{base}/bot{token}")
}

/// Blocks the calling tool until the chat answers `/approve` or `/deny`.
/// Sends a plain-text request first; the channel loop keeps polling, so
/// the reply is handled by a separate task while this waits.
struct TelegramApprover {
    client: reqwest::blocking::Client,
    api: String,
    chat_id: String,
    thread_id: Option<i64>,
    pending: Arc<std::sync::Mutex<BTreeMap<String, std::sync::mpsc::Sender<bool>>>>,
    timeout_secs: u64,
}

impl crate::tools::Approver for TelegramApprover {
    fn approve(&self, _call_id: &str, prompt: &str) -> bool {
        use std::sync::mpsc;
        let (tx, rx) = mpsc::channel::<bool>();
        {
            let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            pending.insert(self.chat_id.clone(), tx);
        }
        let text = format!(
            "Approval needed:\n{}\n\nTap a button, or reply /approve or /deny (auto-deny in {}s).",
            crate::util::truncate_chars(prompt, 1500),
            self.timeout_secs
        );
        let mut body = json!({
            "chat_id": self.chat_id,
            "text": text,
            "reply_markup": {
                "inline_keyboard": [[
                    {"text": "Approve", "callback_data": "approve"},
                    {"text": "Deny", "callback_data": "deny"}
                ]]
            }
        });
        if let Some(thread) = self.thread_id {
            body["message_thread_id"] = json!(thread);
        }
        // Both the request and the wait happen off the async scheduler:
        // block_in_place lets another worker keep polling for /approve.
        let decision = tokio::task::block_in_place(|| {
            if let Err(err) = self
                .client
                .post(format!("{}/sendMessage", self.api))
                .json(&body)
                .send()
            {
                eprintln!("telegram: approval request send failed: {err}");
            }
            rx.recv_timeout(std::time::Duration::from_secs(self.timeout_secs))
                .unwrap_or(false)
        });
        {
            let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            pending.remove(&self.chat_id);
        }
        decision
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
/// Splits `telegram:<chat>[:t<thread>]` into chat and thread ids.
fn chat_and_thread(key: &str) -> (String, Option<i64>) {
    let rest = key.strip_prefix("telegram:").unwrap_or(key);
    match rest.split_once(":t") {
        Some((chat, thread)) => (chat.to_string(), thread.parse::<i64>().ok()),
        None => (rest.to_string(), None),
    }
}

/// One provider/model pair per configured provider, stable order.
fn model_choices(cfg: &Config) -> Vec<(String, String)> {
    cfg.providers
        .iter()
        .map(|(name, pcfg)| {
            let model = pcfg
                .model
                .clone()
                .unwrap_or_else(|| cfg.agent.model.clone());
            (name.clone(), model)
        })
        .collect()
}

/// Personality names discovered under the profile.
fn persona_choices(paths: &Paths) -> Vec<String> {
    let mut names = Vec::new();
    if let Ok(entries) = std::fs::read_dir(paths.personalities_dir()) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("md") {
                if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                    names.push(stem.to_string());
                }
            }
        }
    }
    names.sort();
    names
}

/// Parses `sm:3` / `sp:0` picker callbacks.
fn picker_index(data: &str, prefix: &str) -> Option<usize> {
    let rest = data.trim().strip_prefix(prefix)?.strip_prefix(':')?;
    rest.parse().ok()
}

/// Approval decisions arrive either as `/approve` text or as a pressed
/// inline button (`callback_data` = approve/deny).
fn callback_decision(data: &str) -> Option<bool> {
    match data.trim().to_ascii_lowercase().as_str() {
        "approve" | "approve:yes" | "yes" => Some(true),
        "deny" | "deny:no" | "no" => Some(false),
        _ => None,
    }
}

/// Handles one `callback_query`: answers it, resolves a pending approval
/// (if any), and rewrites the request message to show the outcome.
async fn answer_callback(client: &reqwest::Client, api: &str, callback_id: &str, text: &str) {
    let body = json!({
        "callback_query_id": callback_id,
        "text": text,
        "show_alert": false,
    });
    if let Err(err) = telegram_api_json(client, api, "answerCallbackQuery", body).await {
        eprintln!(
            "telegram: answerCallbackQuery failed: {}",
            crate::util::redact_telegram_tokens(&err)
        );
    }
}

async fn edit_callback_message(
    client: &reqwest::Client,
    api: &str,
    chat_id: &str,
    message_id: i64,
    text: &str,
) {
    let body = json!({"chat_id": chat_id, "message_id": message_id, "text": text});
    let _ = telegram_api_json(client, api, "editMessageText", body).await;
}

async fn handle_telegram_callback(
    runtime: &ChannelRuntime,
    client: &reqwest::Client,
    api: &str,
    callback: &Value,
) {
    let callback_id = callback.get("id").and_then(Value::as_str).unwrap_or("");
    let data = callback.get("data").and_then(Value::as_str).unwrap_or("");
    let chat_id = callback
        .pointer("/message/chat/id")
        .and_then(Value::as_i64)
        .map(|id| id.to_string())
        .unwrap_or_default();
    let message_id = callback
        .pointer("/message/message_id")
        .and_then(Value::as_i64);
    let thread_id = callback
        .pointer("/message/message_thread_id")
        .and_then(Value::as_i64);
    let user_id = callback
        .pointer("/from/id")
        .and_then(Value::as_i64)
        .map(|id| id.to_string())
        .unwrap_or_default();
    let key = match thread_id {
        Some(thread) => format!("telegram:{chat_id}:t{thread}"),
        None => format!("telegram:{chat_id}"),
    };

    // Inline pickers: /model (sm:index) and /persona (sp:index).
    if let Some(index) = picker_index(data, "sm") {
        let allowed = runtime
            .slash_allowed("telegram", "model", Some(&user_id))
            .await;
        let choices = model_choices(&runtime.cfg);
        let text = if !allowed {
            "Not allowed for your account.".to_string()
        } else if let Some((provider, model)) = choices.get(index) {
            runtime
                .set_override(&key, "provider", json!(provider))
                .await;
            runtime.set_override(&key, "model", json!(model)).await;
            format!("Model set to {provider}/{model}. New session started.")
        } else {
            "That choice is no longer available.".to_string()
        };
        answer_callback(client, api, callback_id, &text).await;
        if let Some(message_id) = message_id {
            edit_callback_message(client, api, &chat_id, message_id, &text).await;
        }
        return;
    }
    if let Some(index) = picker_index(data, "sp") {
        let allowed = runtime
            .slash_allowed("telegram", "persona", Some(&user_id))
            .await;
        let names = persona_choices(&runtime.paths);
        let text = if !allowed {
            "Not allowed for your account.".to_string()
        } else if let Some(name) = names.get(index) {
            if runtime
                .paths
                .personality_file(name)
                .map(|file| file.exists())
                .unwrap_or(false)
            {
                runtime.set_override(&key, "personality", json!(name)).await;
                format!("Personality set to {name}. New session started.")
            } else {
                "That personality was removed.".to_string()
            }
        } else {
            "That choice is no longer available.".to_string()
        };
        answer_callback(client, api, callback_id, &text).await;
        if let Some(message_id) = message_id {
            edit_callback_message(client, api, &chat_id, message_id, &text).await;
        }
        return;
    }

    let decision = callback_decision(data);
    let resolved = match decision {
        Some(allow) if !chat_id.is_empty() => runtime.resolve_approval(&chat_id, allow),
        _ => false,
    };
    let answer_text = if resolved {
        if decision == Some(true) {
            "Approved"
        } else {
            "Denied"
        }
    } else {
        "No approval is pending here"
    };
    answer_callback(client, api, callback_id, answer_text).await;
    if resolved {
        if let Some(message_id) = message_id {
            let text = if decision == Some(true) {
                "\u{2705} Approved — running the command."
            } else {
                "\u{274c} Denied."
            };
            edit_callback_message(client, api, &chat_id, message_id, text).await;
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_telegram_update(
    runtime: &ChannelRuntime,
    client: &reqwest::Client,
    api: &str,
    token: &str,
    message: &Value,
    update_id: u64,
    allowed: &Arc<std::sync::Mutex<Vec<String>>>,
    guest_mode: bool,
    pairing_enabled: bool,
    require_mention: bool,
    bot_username: &str,
) {
    if group_message_ignored(message, require_mention, bot_username) {
        return;
    }
    let chat_id = message
        .pointer("/chat/id")
        .and_then(Value::as_i64)
        .map(|id| id.to_string())
        .unwrap_or_default();
    if chat_id.is_empty() {
        return;
    }
    let sender_id = message
        .pointer("/from/id")
        .and_then(Value::as_i64)
        .map(|id| id.to_string())
        .unwrap_or_default();
    {
        let state = runtime.state.lock().await;
        if state.banned_users.iter().any(|u| u == &sender_id) {
            eprintln!("telegram: ignoring banned user {sender_id}");
            return;
        }
    }
    let paired = {
        let state = runtime.state.lock().await;
        state
            .paired_users
            .iter()
            .any(|u| u == &format!("telegram:{sender_id}"))
            || runtime
                .cfg
                .channels
                .telegram_allowed_users
                .iter()
                .any(|u| u == &sender_id)
    };
    let allowed_user = {
        let list = allowed.lock().unwrap_or_else(|e| e.into_inner());
        list.is_empty() || list.iter().any(|a| a == &chat_id)
    } || paired;
    let mention = message
        .get("text")
        .and_then(Value::as_str)
        .map(|t| t.contains('@'))
        .unwrap_or(false);
    if !allowed_user {
        let is_dm = message
            .pointer("/chat/type")
            .and_then(Value::as_str)
            .map(|t| t == "private")
            .unwrap_or(false);
        if guest_mode && !is_dm && mention {
            eprintln!("telegram: guest mention from {chat_id} allowed");
        } else if pairing_enabled && is_dm && !sender_id.is_empty() {
            let reply = runtime.offer_pairing(&sender_id).await;
            send_telegram_text(
                runtime,
                client,
                api,
                &chat_id,
                &reply,
                message.get("message_id").and_then(Value::as_i64),
                None,
            )
            .await;
            return;
        } else {
            eprintln!("telegram: ignoring chat {chat_id} (not allowlisted)");
            return;
        }
    }
    {
        let mut list = allowed.lock().unwrap_or_else(|e| e.into_inner());
        if list.is_empty() && !paired && !sender_id.is_empty() {
            // First contact with an open bot: remember for /pair UX.
            list.push(chat_id.clone());
        }
    }
    let thread_id = message.get("message_thread_id").and_then(Value::as_i64);
    let message_id = message.get("message_id").and_then(Value::as_i64);
    let stop_typing = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let typing_handle = spawn_typing(
        client.clone(),
        api.to_string(),
        chat_id.clone(),
        thread_id,
        stop_typing.clone(),
    )
    .await;
    let resolved = resolve_telegram_text(runtime, client, api, token, message, update_id).await;
    let Some((incoming, was_voice)) = resolved else {
        stop_typing.store(true, std::sync::atomic::Ordering::Relaxed);
        typing_handle.abort();
        return;
    };
    let key = match thread_id {
        Some(thread) => format!("telegram:{chat_id}:t{thread}"),
        None => format!("telegram:{chat_id}"),
    };
    let streaming = runtime
        .cfg
        .channels
        .telegram_streaming
        .trim()
        .to_ascii_lowercase();
    let is_private = message
        .pointer("/chat/type")
        .and_then(Value::as_str)
        .map(|kind| kind == "private")
        .unwrap_or(false);
    let live = if matches!(streaming.as_str(), "auto" | "draft" | "edit") {
        Some(LiveEdit::new(
            client.clone(),
            api.to_string(),
            chat_id.clone(),
            thread_id,
            &streaming,
            is_private,
        ))
    } else {
        None
    };
    if let Some(skill) = topic_skill_for(&runtime.cfg.channels, &chat_id, thread_id) {
        match runtime.agent_for(&key, "telegram", "Channel session").await {
            Ok(agent) => {
                let mut agent = agent.lock().await;
                if let Err(err) = agent.inject_skill(skill) {
                    eprintln!("telegram: topic skill '{skill}' not loaded: {err:#}");
                }
            }
            Err(err) => eprintln!("telegram: topic skill agent unavailable: {err:#}"),
        }
    }
    let turn_ceiling = runtime.cfg.agent.max_turn_seconds.max(30) + 60;
    let outcome = match tokio::time::timeout(
        Duration::from_secs(turn_ceiling),
        runtime.handle_live(&key, "telegram", &incoming, Some(&sender_id), live.clone()),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => Ok(format!(
            "Turn cancelled after {turn_ceiling}s (agent.max_turn_seconds). The session is saved; send a narrower request or raise the limit."
        )),
    };
    stop_typing.store(true, std::sync::atomic::Ordering::Relaxed);
    typing_handle.abort();
    if let Some(live) = &live {
        if !streaming_matches_final(live, &outcome) {
            live.discard().await;
        }
    }
    match outcome {
        Ok(mut reply) => {
            if reply.trim().is_empty() {
                return;
            }
            let voice_mode = runtime.voice_mode(&key).await;
            let want_voice = was_voice || voice_mode == "voice_only" || voice_mode == "all";
            if runtime.footer_on(&key).await {
                let (session_id, provider, model) = runtime.session_summary(&key).await;
                reply.push_str(&format!(
                    "\n\n\u{2014}\n{provider}/{model} \u{b7} {session_id}"
                ));
            }
            if runtime.cfg.channels.telegram_reactions {
                if let Some(mid) = message_id {
                    telegram_react(client, api, &chat_id, mid, "\u{1f44d}").await;
                }
            }
            let sent_voice = want_voice
                && send_telegram_voice(runtime, client, api, &chat_id, &reply)
                    .await
                    .is_ok();
            if !sent_voice {
                send_telegram_text(
                    runtime, client, api, &chat_id, &reply, message_id, thread_id,
                )
                .await;
            }
        }
        Err(err) => {
            send_telegram_text(
                runtime,
                client,
                api,
                &chat_id,
                &format!("error: {err:#}"),
                message_id,
                thread_id,
            )
            .await;
        }
    }
}

pub async fn run_telegram(cfg: Config, paths: Paths, token: String) -> Result<()> {
    fire_gateway_start(&cfg, "telegram").await;
    let allowed = Arc::new(std::sync::Mutex::new(
        cfg.channels.telegram_allowed_chats.clone(),
    ));
    let guest_mode = cfg.channels.telegram_guest_mode;
    let pairing_enabled = cfg.channels.telegram_pairing;
    let require_mention = cfg.channels.telegram_require_mention;
    let bot_username = cfg.channels.telegram_bot_username.clone();
    let runtime = Arc::new(ChannelRuntime::new(cfg, paths));
    let chat_locks: Arc<std::sync::Mutex<BTreeMap<String, Arc<Mutex<()>>>>> =
        Arc::new(std::sync::Mutex::new(BTreeMap::new()));
    let client = http_client()?;
    let api = telegram_api_base_with(&runtime.cfg.channels, &token);
    runtime.set_http(client.clone(), api.clone());
    let bot_username = fetch_bot_username(&client, &api, &bot_username).await;
    register_telegram_commands(&client, &api, &runtime.cfg.channels).await;
    create_pending_topics(&runtime, &client, &api).await;
    loop {
        let offset = runtime.state.lock().await.telegram_offset;
        let url = format!("{api}/getUpdates?offset={offset}&timeout=25");
        let resp = match client.get(&url).send().await {
            Ok(resp) => resp,
            Err(err) => {
                eprintln!(
                    "telegram: getUpdates failed ({}); retrying in 3s",
                    crate::util::redact_telegram_tokens(&err.to_string())
                );
                tokio::time::sleep(Duration::from_secs(3)).await;
                continue;
            }
        };
        let status = resp.status();
        let text = match resp.text().await {
            Ok(text) => text,
            Err(err) => {
                eprintln!(
                    "telegram: reading response failed ({}); retrying in 3s",
                    crate::util::redact_telegram_tokens(&err.to_string())
                );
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
            if let Some(callback) = update.get("callback_query") {
                let runtime = runtime.clone();
                let client = client.clone();
                let api = api.clone();
                let callback = callback.clone();
                tokio::spawn(async move {
                    handle_telegram_callback(&runtime, &client, &api, &callback).await;
                });
                continue;
            }
            let Some(message) = update.get("message") else {
                continue;
            };
            // Turns are serialized per chat, but slash commands (including
            // /approve and /deny) run immediately: a turn waiting on an
            // approval must not hold the lock its answer needs.
            let chat_id = message
                .pointer("/chat/id")
                .and_then(Value::as_i64)
                .map(|id| id.to_string())
                .unwrap_or_default();
            let is_slash = message
                .get("text")
                .and_then(Value::as_str)
                .map(|t| t.trim_start().starts_with('/'))
                .unwrap_or(false);
            let lock = if is_slash || chat_id.is_empty() {
                None
            } else {
                let mut locks = chat_locks.lock().unwrap_or_else(|e| e.into_inner());
                Some(
                    locks
                        .entry(chat_id)
                        .or_insert_with(|| Arc::new(Mutex::new(())))
                        .clone(),
                )
            };
            let runtime = runtime.clone();
            let client = client.clone();
            let api = api.clone();
            let token = token.clone();
            let message = message.clone();
            let allowed = allowed.clone();
            let bot_username = bot_username.clone();
            tokio::spawn(async move {
                let _guard = match lock {
                    Some(lock) => {
                        let guard = lock.lock_owned().await;
                        Some(guard)
                    }
                    None => None,
                };
                handle_telegram_update(
                    &runtime,
                    &client,
                    &api,
                    &token,
                    &message,
                    update_id,
                    &allowed,
                    guest_mode,
                    pairing_enabled,
                    require_mention,
                    &bot_username,
                )
                .await;
            });
        }
        if new_offset != offset {
            let mut state = runtime.state.lock().await;
            state.telegram_offset = new_offset;
            save_state(&runtime.state_path, &state);
        }
    }
}

/// Downloads a Telegram file (voice note / photo / document) by file_id.
async fn download_telegram_file(
    client: &reqwest::Client,
    api: &str,
    token: &str,
    file_id: &str,
) -> Result<Vec<u8>> {
    let value: Value = client
        .get(format!("{api}/getFile"))
        .query(&[("file_id", file_id)])
        .send()
        .await
        .map_err(|e| anyhow!("getFile: {e}"))?
        .json()
        .await
        .map_err(|e| anyhow!("getFile response: {e}"))?;
    let file_path = value
        .pointer("/result/file_path")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("getFile returned no file_path: {value}"))?;
    let url = format!("https://api.telegram.org/file/bot{token}/{file_path}");
    let bytes = client
        .get(&url)
        .send()
        .await
        .map_err(|e| anyhow!("downloading Telegram file: {e}"))?
        .bytes()
        .await
        .map_err(|e| anyhow!("reading Telegram file: {e}"))?;
    Ok(bytes.to_vec())
}

fn save_incoming(runtime: &ChannelRuntime, name: &str, bytes: &[u8]) -> Result<PathBuf> {
    let dir = runtime.paths.cache_dir().join("incoming");
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let path = dir.join(name);
    std::fs::write(&path, bytes).with_context(|| format!("writing {}", path.display()))?;
    Ok(path)
}

/// Turns an incoming Telegram message into the prompt text the agent sees:
/// plain text passes through, voice notes are transcribed via the media
/// endpoint, and photos/documents are saved under the profile cache with
/// their path named in the prompt (the agent can vision/read them).
async fn resolve_telegram_text(
    runtime: &ChannelRuntime,
    client: &reqwest::Client,
    api: &str,
    token: &str,
    message: &Value,
    update_id: u64,
) -> Option<(String, bool)> {
    if let Some(text) = message.get("text").and_then(Value::as_str) {
        if !text.trim().is_empty() {
            return Some((text.to_string(), false));
        }
    }
    let caption = message
        .get("caption")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();

    if let Some(file_id) = message.pointer("/voice/file_id").and_then(Value::as_str) {
        match download_telegram_file(client, api, token, file_id).await {
            Ok(bytes) => {
                let model = runtime.cfg.media.transcription_model.clone();
                match crate::tools::media::endpoint_for_config(&runtime.cfg, Some(&model)) {
                    Ok(ep) => {
                        match crate::tools::media::transcribe_upload(
                            &ep,
                            &model,
                            "voice.ogg",
                            "audio/ogg",
                            &bytes,
                            None,
                        )
                        .await
                        {
                            Ok(transcript) => {
                                return Some((
                                    format!("[voice note transcript] {transcript}\n\n{caption}"),
                                    true,
                                ));
                            }
                            Err(err) => {
                                eprintln!("telegram: voice transcription failed: {err:#}");
                            }
                        }
                    }
                    Err(err) => {
                        eprintln!("telegram: media endpoint unavailable: {err:#}");
                    }
                }
                let saved = save_incoming(runtime, &format!("voice-{update_id}.ogg"), &bytes);
                return Some((
                    match saved {
                        Ok(path) => format!(
                        "[voice note saved at {} — transcription failed; the user spoke a message you cannot hear. Ask them to type it or check media.transcription_model]\n\n{caption}",
                        path.display()
                    ),
                        Err(_) => "[voice note could not be saved or transcribed]".into(),
                    },
                    false,
                ));
            }
            Err(err) => {
                eprintln!("telegram: voice download failed: {err:#}");
                return Some(("[voice note download failed]".into(), false));
            }
        }
    }

    let photo_id = message
        .get("photo")
        .and_then(Value::as_array)
        .and_then(|sizes| sizes.last())
        .and_then(|size| size.get("file_id"))
        .and_then(Value::as_str)
        .map(str::to_string);
    if let Some(file_id) = photo_id {
        return match download_telegram_file(client, api, token, &file_id).await {
            Ok(bytes) => match save_incoming(runtime, &format!("photo-{update_id}.jpg"), &bytes) {
                Ok(path) => Some((
                    format!(
                        "[photo saved at {} — use the vision tool on it if the user asks about it]\n\n{}",
                    path.display(),
                    if caption.is_empty() {
                        "Describe this image.".to_string()
                    } else {
                        caption
                    }
                    ),
                    false,
                )),
                Err(err) => {
                    eprintln!("telegram: saving photo failed: {err:#}");
                    None
                }
            },
            Err(err) => {
                eprintln!("telegram: photo download failed: {err:#}");
                None
            }
        };
    }

    if let Some(sticker) = message.get("sticker") {
        let emoji = sticker
            .get("emoji")
            .and_then(Value::as_str)
            .unwrap_or("\u{1f642}");
        let set_name = sticker.get("set_name").and_then(Value::as_str);
        let unique_id = sticker
            .get("file_unique_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let file_id = sticker
            .get("file_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let animated = sticker
            .get("is_animated")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || sticker
                .get("is_video")
                .and_then(Value::as_bool)
                .unwrap_or(false);
        let mut cache = crate::stickers::StickerCache::load(&runtime.paths);
        if let Some(hit) = cache.get(&unique_id) {
            return Some((
                crate::stickers::build_sticker_injection(
                    &hit.description,
                    &hit.emoji,
                    hit.set_name.as_deref(),
                ),
                false,
            ));
        }
        if animated || file_id.is_empty() {
            return Some((
                crate::stickers::sticker_placeholder(emoji, "animated"),
                false,
            ));
        }
        let bytes = match download_telegram_file(client, api, token, &file_id).await {
            Ok(bytes) => bytes,
            Err(err) => {
                eprintln!("telegram: sticker download failed: {err:#}");
                return Some((crate::stickers::sticker_placeholder(emoji, "static"), false));
            }
        };
        let prompt = "Describe this chat sticker in one or two sentences. Include any text on it verbatim.                       No preamble.";
        match crate::tools::media::describe_image_bytes(&runtime.cfg, &bytes, "image/webp", prompt)
            .await
        {
            Ok(description) => {
                cache.insert(&unique_id, &description, emoji, set_name);
                return Some((
                    crate::stickers::build_sticker_injection(&description, emoji, set_name),
                    false,
                ));
            }
            Err(err) => {
                eprintln!("telegram: sticker description failed: {err:#}");
                if let Ok(path) =
                    save_incoming(runtime, &format!("sticker-{update_id}.webp"), &bytes)
                {
                    return Some((
                        format!(
                            "[Sticker saved at {} — no description available; the user reacted with it (emoji: {emoji})]",
                            path.display()
                        ),
                        false,
                    ));
                }
                return Some((crate::stickers::sticker_placeholder(emoji, "static"), false));
            }
        }
    }

    if let Some(file_id) = message.pointer("/document/file_id").and_then(Value::as_str) {
        let file_name = message
            .pointer("/document/file_name")
            .and_then(Value::as_str)
            .unwrap_or("document")
            .replace(['/', '\\'], "_");
        return match download_telegram_file(client, api, token, file_id).await {
            Ok(bytes) => {
                match save_incoming(runtime, &format!("doc-{update_id}-{file_name}"), &bytes) {
                    Ok(path) => Some((
                        format!("[document saved at {}]\n\n{}", path.display(), caption),
                        false,
                    )),
                    Err(_) => None,
                }
            }
            Err(err) => {
                eprintln!("telegram: document download failed: {err:#}");
                None
            }
        };
    }
    None
}

/// Replies with a synthesized voice message (voice-in, voice-out).
/// Falls back to text in the caller when this errors.
async fn send_telegram_voice(
    runtime: &ChannelRuntime,
    client: &reqwest::Client,
    api: &str,
    chat_id: &str,
    text: &str,
) -> Result<()> {
    let model = runtime.cfg.media.tts_model.clone();
    let voice = runtime.cfg.media.tts_voice.clone();
    let ep = crate::tools::media::endpoint_for_config(&runtime.cfg, Some(&model))?;
    let spoken = crate::util::truncate_chars(text, 1000);
    let audio = crate::tools::media::speech_bytes(&ep, &model, &voice, &spoken).await?;
    let boundary = format!("dagent{}", crate::util::new_id("b"));
    let mut body: Vec<u8> = Vec::new();
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"chat_id\"\r\n\r\n{chat_id}\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"voice\"; filename=\"reply.mp3\"\r\nContent-Type: audio/mpeg\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(&audio);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    let resp = client
        .post(format!("{api}/sendVoice"))
        .header(
            "content-type",
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(body)
        .send()
        .await
        .map_err(|e| anyhow!("sendVoice: {e}"))?;
    if !resp.status().is_success() {
        return Err(anyhow!("sendVoice HTTP {}", resp.status()));
    }
    Ok(())
}

// ------------------------------------------------------- telegram formatting

fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn escape_markdown_v2(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if matches!(
            ch,
            '_' | '*'
                | '['
                | ']'
                | '('
                | ')'
                | '~'
                | '>'
                | '#'
                | '+'
                | '-'
                | '='
                | '|'
                | '{'
                | '}'
                | '.'
                | '!'
                | '\\'
        ) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

fn format_inline_escaped(escaped: &str) -> String {
    use regex::Regex;
    use std::sync::OnceLock;
    static BOLD: OnceLock<Regex> = OnceLock::new();
    static STRIKE: OnceLock<Regex> = OnceLock::new();
    static ITALIC_STAR: OnceLock<Regex> = OnceLock::new();
    static ITALIC_UNDER: OnceLock<Regex> = OnceLock::new();
    static LINK: OnceLock<Regex> = OnceLock::new();
    let bold = BOLD.get_or_init(|| Regex::new(r"\*\*([^*]+)\*\*").unwrap());
    let strike = STRIKE.get_or_init(|| Regex::new(r"~~([^~]+)~~").unwrap());
    let italic_star = ITALIC_STAR.get_or_init(|| Regex::new(r"(^|[^*])\*([^*\n]+)\*").unwrap());
    let italic_under =
        ITALIC_UNDER.get_or_init(|| Regex::new(r"(^|[^A-Za-z0-9_])_([^_\n]+)_").unwrap());
    let link = LINK.get_or_init(|| Regex::new(r"\[([^\]]+)\]\((https?://[^\s)]+)\)").unwrap());
    let out = bold.replace_all(escaped, "<b>$1</b>").into_owned();
    let out = strike.replace_all(&out, "<s>$1</s>").into_owned();
    let out = italic_star.replace_all(&out, "$1<i>$2</i>").into_owned();
    let out = italic_under.replace_all(&out, "$1<i>$2</i>").into_owned();
    link.replace_all(&out, "<a href=\"$2\">$1</a>").into_owned()
}

/// Inline formatting for one raw (unescaped) line: code spans first,
/// then HTML-escape + emphasis on the remaining segments.
fn format_line_inline(line: &str) -> String {
    let mut out = String::new();
    let mut rest = line;
    loop {
        let Some(start) = rest.find('`') else {
            out.push_str(&format_inline_escaped(&escape_html(rest)));
            return out;
        };
        out.push_str(&format_inline_escaped(&escape_html(&rest[..start])));
        let after = &rest[start + 1..];
        match after.find('`') {
            Some(end) => {
                out.push_str(&format!("<code>{}</code>", escape_html(&after[..end])));
                rest = &after[end + 1..];
            }
            None => {
                out.push_str(&format_inline_escaped(&escape_html(&rest[start..])));
                return out;
            }
        }
    }
}

fn needs_rich_message(text: &str) -> bool {
    let mut prev_table = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("- [") || trimmed.starts_with("* [") {
            return true;
        }
        let is_table =
            trimmed.starts_with('|') && trimmed.ends_with('|') && trimmed.matches('|').count() >= 3;
        if is_table && prev_table {
            return true;
        }
        prev_table = is_table;
    }
    false
}

/// Converts the Markdown subset models actually emit into Telegram HTML.
pub(crate) fn markdown_to_telegram_html(md: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut lines = md.lines().peekable();
    let mut in_fence = false;
    while let Some(line) = lines.next() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            if in_fence {
                out.push("</pre>".into());
                in_fence = false;
            } else {
                out.push("<pre>".into());
                in_fence = true;
            }
            continue;
        }
        if in_fence {
            out.push(escape_html(line));
            continue;
        }
        if trimmed.is_empty() {
            out.push(String::new());
            continue;
        }
        // Table: header row followed by a |---| separator row.
        if trimmed.starts_with('|') {
            let is_separator =
                |s: &str| s.chars().all(|c| matches!(c, '|' | '-' | ':' | ' ')) && s.contains('-');
            if lines
                .peek()
                .map(|next| is_separator(next.trim()))
                .unwrap_or(false)
            {
                out.push("<pre>".into());
                out.push(escape_html(trimmed));
                lines.next(); // separator
                while let Some(row) = lines.peek() {
                    let row_trim = row.trim();
                    if row_trim.starts_with('|') {
                        out.push(escape_html(row_trim));
                        lines.next();
                    } else {
                        break;
                    }
                }
                out.push("</pre>".into());
                continue;
            }
        }
        if let Some(rest) = trimmed.strip_prefix("> ") {
            out.push(format!(
                "<blockquote>{}</blockquote>",
                format_line_inline(rest)
            ));
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix('>') {
            out.push(format!(
                "<blockquote>{}</blockquote>",
                format_line_inline(rest.trim())
            ));
            continue;
        }
        let heading = trimmed.trim_start_matches('#');
        if heading.len() < trimmed.len() && heading.starts_with(' ') {
            out.push(format!("<b>{}</b>", format_line_inline(heading.trim())));
            continue;
        }
        if let Some(rest) = trimmed
            .strip_prefix("- [ ] ")
            .or_else(|| trimmed.strip_prefix("* [ ] "))
        {
            out.push(format!("\u{2610} {}", format_line_inline(rest)));
            continue;
        }
        if let Some(rest) = trimmed
            .strip_prefix("- [x] ")
            .or_else(|| trimmed.strip_prefix("- [X] "))
            .or_else(|| trimmed.strip_prefix("* [x] "))
        {
            out.push(format!("\u{2611} {}", format_line_inline(rest)));
            continue;
        }
        if let Some(rest) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
            .or_else(|| trimmed.strip_prefix("+ "))
        {
            out.push(format!("\u{2022} {}", format_line_inline(rest)));
            continue;
        }
        out.push(format_line_inline(line));
    }
    if in_fence {
        out.push("</pre>".into());
    }
    out.join("\n")
}

/// Splits rendered HTML into <= limit-char chunks at whitespace
/// boundaries (never mid-char; tags/entities only break at the edges,
/// and senders re-try as plain text on parse errors anyway).
pub(crate) fn chunk_telegram_html(html: &str, limit: usize) -> Vec<String> {
    if html.len() <= limit {
        return vec![html.to_string()];
    }
    let mut chunks = Vec::new();
    let mut rest = html;
    while rest.len() > limit {
        let mut cut = limit;
        while cut > 0 && !rest.is_char_boundary(cut) {
            cut -= 1;
        }
        let window = &rest[..cut];
        if let Some(pos) = window.rfind(['\n', ' ']) {
            cut = pos;
        }
        if cut == 0 {
            cut = limit.min(rest.len());
            while cut > 0 && !rest.is_char_boundary(cut) {
                cut -= 1;
            }
        }
        chunks.push(rest[..cut].trim_end().to_string());
        rest = rest[cut..].trim_start();
    }
    if !rest.is_empty() {
        chunks.push(rest.to_string());
    }
    chunks
}

async fn telegram_api_json(
    client: &reqwest::Client,
    api: &str,
    method: &str,
    body: Value,
) -> Result<Value, String> {
    let resp = client
        .post(format!("{api}/{method}"))
        .json(&body)
        .send()
        .await
        .map_err(|e| {
            format!(
                "{method} transport: {}",
                crate::util::redact_telegram_tokens(&e.to_string())
            )
        })?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    let value: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    if value.get("ok").and_then(Value::as_bool) == Some(true) {
        return Ok(value);
    }
    let description = value
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or(&text)
        .to_string();
    let retry_after = value
        .pointer("/parameters/retry_after")
        .and_then(Value::as_u64);
    Err(format!(
        "HTTP {status}: {description} retry_after={retry_after:?}"
    ))
}

/// Sends one chunk with a single FloodWait retry (server delay wins
/// over local backoff, per Telegram guidance).
async fn telegram_send_chunk(
    client: &reqwest::Client,
    api: &str,
    mut body: Value,
) -> Result<(), String> {
    let mut attempts = 0;
    loop {
        attempts += 1;
        match telegram_api_json(client, api, "sendMessage", body.clone()).await {
            Ok(_) => return Ok(()),
            Err(err) => {
                let is_flood = err.contains("retry_after=Some(");
                if is_flood && attempts < 2 {
                    let secs: u64 = err
                        .rsplit("retry_after=Some(")
                        .next()
                        .and_then(|s| s.trim_end_matches(')').trim().parse().ok())
                        .unwrap_or(3)
                        .min(30);
                    tokio::time::sleep(Duration::from_secs(secs.max(1))).await;
                    continue;
                }
                // Parse failures on formatted text fall back to plain.
                if (err.contains("can't parse entities") || err.contains("parse entities"))
                    && body.get("parse_mode").is_some()
                {
                    body.as_object_mut().map(|o| o.remove("parse_mode"));
                    continue;
                }
                return Err(err);
            }
        }
    }
}

/// Sends reply text to a Telegram chat honoring parse-mode, link
/// preview, rich-message, reply-quoting and thread configuration.
/// Returns false when delivery failed after the head was already sent
/// (partial delivery is not retried as a whole).
#[allow(clippy::too_many_arguments)]
async fn send_telegram_text(
    runtime: &ChannelRuntime,
    client: &reqwest::Client,
    api: &str,
    chat_id: &str,
    text: &str,
    reply_to: Option<i64>,
    thread_id: Option<i64>,
) -> bool {
    let cfg = &runtime.cfg.channels;
    let mode = cfg.telegram_parse_mode.trim().to_ascii_lowercase();

    if cfg.telegram_rich_messages && needs_rich_message(text) {
        let mut payload = json!({
            "chat_id": chat_id,
            "rich_message": {"markdown": text}
        });
        if let Some(thread) = thread_id {
            payload["message_thread_id"] = json!(thread);
        }
        if telegram_api_json(client, api, "sendRichMessage", payload)
            .await
            .is_ok()
        {
            return true;
        }
        eprintln!("telegram: rich message failed, falling back to HTML");
    }

    let (chunks, parse_mode): (Vec<String>, Option<String>) = match mode.as_str() {
        "none" => (text_chunks(text, 4000), None),
        "markdown" | "markdownv2" => (
            text_chunks(&escape_markdown_v2(text), 4000),
            Some("MarkdownV2".into()),
        ),
        "html" => (
            chunk_telegram_html(&escape_html(text), 4000),
            Some("HTML".into()),
        ),
        _ => (
            chunk_telegram_html(&markdown_to_telegram_html(text), 4000),
            Some("HTML".into()),
        ),
    };
    let total = chunks.len();
    let mut delivered = 0usize;
    for (index, chunk) in chunks.iter().enumerate() {
        let mut body = json!({"chat_id": chat_id, "text": chunk});
        if let Some(mode_) = &parse_mode {
            body["parse_mode"] = json!(mode_);
        }
        if let Some(thread) = thread_id {
            body["message_thread_id"] = json!(thread);
        }
        if cfg.telegram_disable_link_previews {
            body["link_preview_options"] = json!({"is_disabled": true});
        }
        let reply_mode = cfg.telegram_reply_to_mode.trim().to_ascii_lowercase();
        let should_reply =
            reply_to.is_some() && (reply_mode == "all" || (reply_mode == "first" && index == 0));
        if should_reply {
            body["reply_parameters"] = json!({"message_id": reply_to.unwrap()});
        }
        match telegram_send_chunk(client, api, body).await {
            Ok(()) => delivered += 1,
            Err(err) => {
                eprintln!(
                    "telegram: sendMessage chunk {}/{} failed: {}",
                    index + 1,
                    total,
                    err
                );
                break;
            }
        }
    }
    delivered > 0
}

/// Refresh-loop typing indicator: Telegram's `typing` action lapses
/// after ~5s, so re-send every 4s until `stop` flips.
async fn spawn_typing(
    client: reqwest::Client,
    api: String,
    chat_id: String,
    thread_id: Option<i64>,
    stop: Arc<std::sync::atomic::AtomicBool>,
) -> tokio::task::JoinHandle<()> {
    // First action inline so even fast replies show the indicator; the
    // spawned loop refreshes it every 4s (Telegram lapses typing ~5s).
    let typing_body = |chat_id: &str, thread_id: Option<i64>| {
        let mut body = json!({"chat_id": chat_id, "action": "typing"});
        if let Some(thread) = thread_id {
            body["message_thread_id"] = json!(thread);
        }
        body
    };
    let _ = telegram_api_json(
        &client,
        &api,
        "sendChatAction",
        typing_body(&chat_id, thread_id),
    )
    .await;
    let client_for_loop = client.clone();
    let api_for_loop = api.clone();
    let chat_for_loop = chat_id.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(4)).await;
            if stop.load(std::sync::atomic::Ordering::Relaxed) {
                return;
            }
            let _ = telegram_api_json(
                &client_for_loop,
                &api_for_loop,
                "sendChatAction",
                typing_body(&chat_for_loop, thread_id),
            )
            .await;
        }
    })
}

async fn telegram_react(
    client: &reqwest::Client,
    api: &str,
    chat_id: &str,
    message_id: i64,
    emoji: &str,
) {
    let body = json!({
        "chat_id": chat_id,
        "message_id": message_id,
        "reaction": [{"type": "emoji", "emoji": emoji}]
    });
    if let Err(err) = telegram_api_json(client, api, "setMessageReaction", body).await {
        eprintln!("telegram: reaction failed: {err}");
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

// ------------------------------------------------------------- discord

/// Gateway intents: GUILDS | GUILD_MESSAGES | DIRECT_MESSAGES. The
/// privileged MESSAGE_CONTENT intent is intentionally excluded: enable it
/// in the Discord developer portal and add 32768 here if guild message
/// text must be read (direct messages always carry content).
const DISCORD_INTENTS: u64 = 1 | 512 | 4096;

fn discord_identify(token: &str) -> Value {
    json!({
        "op": 2,
        "d": {
            "token": token,
            "intents": DISCORD_INTENTS,
            "properties": {
                "os": std::env::consts::OS,
                "browser": "d-agent",
                "device": "d-agent"
            }
        }
    })
}

fn discord_resume(token: &str, session_id: &str, seq: Option<u64>) -> Value {
    json!({
        "op": 6,
        "d": {
            "token": token,
            "session_id": session_id,
            "seq": seq
        }
    })
}

struct DiscordMessage {
    channel_id: String,
    author_id: String,
    text: String,
    image_urls: Vec<String>,
}

/// Extracts the fields we drive the agent with from a MESSAGE_CREATE
/// dispatch payload. Returns `None` for bot authors and empty messages.
fn parse_discord_message(data: &Value) -> Option<DiscordMessage> {
    if data
        .pointer("/author/bot")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return None;
    }
    let channel_id = data.get("channel_id").and_then(Value::as_str)?.to_string();
    let author_id = data
        .pointer("/author/id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let text = data
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let mut image_urls = Vec::new();
    if let Some(attachments) = data.get("attachments").and_then(Value::as_array) {
        for attachment in attachments {
            if let Some(url) = attachment.get("url").and_then(Value::as_str) {
                if attachment
                    .get("content_type")
                    .and_then(Value::as_str)
                    .map(|ct| ct.starts_with("image/"))
                    .unwrap_or(false)
                {
                    image_urls.push(url.to_string());
                }
            }
        }
    }
    if text.is_empty() && image_urls.is_empty() {
        return None;
    }
    Some(DiscordMessage {
        channel_id,
        author_id,
        text,
        image_urls,
    })
}

async fn discord_send(client: &reqwest::Client, token: &str, channel_id: &str, text: &str) {
    for chunk in text_chunks(text, 2000) {
        let resp = client
            .post(format!(
                "https://discord.com/api/v10/channels/{channel_id}/messages"
            ))
            .header("Authorization", format!("Bot {token}"))
            .json(&json!({"content": chunk}))
            .send()
            .await;
        if let Err(err) = resp {
            eprintln!("discord: sendMessage failed: {err}");
        }
    }
}

/// Discord gateway loop: identifies (or resumes), heartbeats, and turns
/// MESSAGE_CREATE events into agent turns in per-channel sessions.
pub async fn run_discord(cfg: Config, paths: Paths, token: String) -> Result<()> {
    fire_gateway_start(&cfg, "discord").await;
    let allowed: Vec<String> = cfg.channels.discord_allowed_users.clone();
    let runtime = ChannelRuntime::new(cfg, paths);
    let client = http_client()?;
    if allowed.is_empty() {
        eprintln!(
            "warning: any user in a channel this bot can see can drive this agent. \
             Set channels.discord_allowed_users to your user id."
        );
    }
    let mut session_id: Option<String> = None;
    let mut seq: Option<u64> = None;
    let mut backoff = 2u64;
    loop {
        match discord_connect(
            &runtime,
            &client,
            &token,
            &allowed,
            &mut session_id,
            &mut seq,
        )
        .await
        {
            Ok(()) => {}
            Err(err) => {
                eprintln!("discord: session ended ({err:#}); reconnecting in {backoff}s");
            }
        }
        let _ = &mut seq;
        tokio::time::sleep(Duration::from_secs(backoff)).await;
        backoff = (backoff * 2).min(60);
    }
}

#[allow(clippy::too_many_arguments)]
async fn discord_connect(
    runtime: &ChannelRuntime,
    client: &reqwest::Client,
    token: &str,
    allowed: &[String],
    session_id: &mut Option<String>,
    seq: &mut Option<u64>,
) -> Result<()> {
    use futures::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message as WsMessage;

    let gateway: Value = client
        .get("https://discord.com/api/v10/gateway/bot")
        .header("Authorization", format!("Bot {token}"))
        .send()
        .await
        .map_err(|e| anyhow!("gateway lookup: {e}"))?
        .json()
        .await
        .map_err(|e| anyhow!("gateway lookup parse: {e}"))?;
    let base = gateway
        .get("url")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("gateway response had no url"))?;
    let url = format!("{base}/?v=10&encoding=json");
    let (mut socket, _) = tokio_tungstenite::connect_async(&url)
        .await
        .map_err(|e| anyhow!("websocket connect: {e}"))?;

    let mut heartbeat_interval: Option<Duration> = None;
    let mut last_seq: Option<u64> = *seq;
    loop {
        tokio::select! {
            incoming = socket.next() => {
                let Some(incoming) = incoming else {
                    return Err(anyhow!("websocket closed"));
                };
                let message = incoming.map_err(|e| anyhow!("websocket read: {e}"))?;
                let WsMessage::Text(text) = message else { continue };
                let Ok(value) = serde_json::from_str::<Value>(&text) else { continue };
                if let Some(s) = value.get("s").and_then(Value::as_u64) {
                    last_seq = Some(s);
                    *seq = Some(s);
                }
                let op = value.get("op").and_then(Value::as_u64).unwrap_or(0);
                match op {
                    10 => {
                        // Hello: start heartbeating, then identify/resume.
                        let interval_ms = value
                            .pointer("/d/heartbeat_interval")
                            .and_then(Value::as_u64)
                            .unwrap_or(41_250);
                        heartbeat_interval = Some(Duration::from_millis(interval_ms));
                        let payload = match session_id.as_deref() {
                            Some(sid) => discord_resume(token, sid, last_seq),
                            None => discord_identify(token),
                        };
                        socket
                            .send(WsMessage::Text(payload.to_string().into()))
                            .await
                            .map_err(|e| anyhow!("identify send: {e}"))?;
                    }
                    11 => {}
                    1 => {
                        socket
                            .send(WsMessage::Text(json!({"op": 1, "d": last_seq}).to_string().into()))
                            .await
                            .map_err(|e| anyhow!("heartbeat send: {e}"))?;
                    }
                    0 => {
                        let event = value.get("t").and_then(Value::as_str).unwrap_or("");
                        let data = value.get("d").cloned().unwrap_or(Value::Null);
                        if event == "READY" {
                            if let Some(sid) = data.get("session_id").and_then(Value::as_str) {
                                *session_id = Some(sid.to_string());
                            }
                            continue;
                        }
                        if event != "MESSAGE_CREATE" {
                            continue;
                        }
                        let Some(msg) = parse_discord_message(&data) else {
                            continue;
                        };
                        if !allowed.is_empty() && !allowed.iter().any(|a| a == &msg.author_id) {
                            eprintln!("discord: ignoring user {} (not allowed)", msg.author_id);
                            continue;
                        }
                        let mut prompt = msg.text.clone();
                        for (idx, image_url) in msg.image_urls.iter().enumerate() {
                            match client.get(image_url).send().await {
                                Ok(resp) => {
                                    if let Ok(bytes) = resp.bytes().await {
                                        let name = format!("discord-{}-{idx}.png", msg.channel_id);
                                        if let Ok(path) = save_incoming(runtime, &name, &bytes) {
                                            prompt.push_str(&format!(
                                                "\n[image saved at {} — use the vision tool on it if asked]",
                                                path.display()
                                            ));
                                        }
                                    }
                                }
                                Err(err) => {
                                    eprintln!("discord: image download failed: {err}");
                                }
                            }
                        }
                        if prompt.trim().is_empty() {
                            prompt = "Describe this image.".into();
                        }
                        let key = format!("discord:{}", msg.channel_id);
                        let reply = match runtime.handle(&key, "discord", &prompt).await {
                            Ok(reply) => reply,
                            Err(err) => format!("error: {err:#}"),
                        };
                        discord_send(client, token, &msg.channel_id, &reply).await;
                    }
                    _ => {}
                }
            }
            _ = async {
                match heartbeat_interval {
                    Some(interval) => tokio::time::sleep(interval).await,
                    None => tokio::time::sleep(Duration::from_secs(3600)).await,
                }
            } => {
                if heartbeat_interval.is_some() {
                    // Jitter per Discord docs (0-412ms).
                    let jitter = Duration::from_millis(last_seq.unwrap_or(0) % 413);
                    tokio::time::sleep(jitter).await;
                    socket
                        .send(WsMessage::Text(json!({"op": 1, "d": last_seq}).to_string().into()))
                        .await
                        .map_err(|e| anyhow!("heartbeat send: {e}"))?;
                }
            }
        }
    }
}

// ------------------------------------------------------------------- slack

struct SlackMessage {
    channel: String,
    user: String,
    text: String,
    image_urls: Vec<String>,
}

/// Strips `<@USERID>` mention tokens (and surrounding whitespace) so the
/// agent sees the prompt, not Slack's wire format.
fn strip_slack_mentions(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("<@") {
        out.push_str(&rest[..start]);
        match rest[start..].find('>') {
            Some(end) => {
                rest = &rest[start + end + 1..];
            }
            None => {
                rest = &rest[start..];
                break;
            }
        }
    }
    out.push_str(rest);
    out.trim().to_string()
}

/// Extracts a user message from a Socket Mode `events_api` envelope.
/// Bot messages, subtypes (edits/joins) and empty texts are ignored.
fn parse_slack_message(envelope: &Value) -> Option<SlackMessage> {
    let event = envelope.get("payload")?.get("event")?;
    if event.get("type").and_then(Value::as_str) != Some("message") {
        return None;
    }
    if event.get("bot_id").is_some() || event.get("subtype").is_some() {
        return None;
    }
    let channel = event.get("channel").and_then(Value::as_str)?.to_string();
    let user = event
        .get("user")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let text = strip_slack_mentions(event.get("text").and_then(Value::as_str).unwrap_or(""));
    let mut image_urls = Vec::new();
    if let Some(files) = event.get("files").and_then(Value::as_array) {
        for file in files {
            let is_image = file
                .get("mimetype")
                .and_then(Value::as_str)
                .map(|m| m.starts_with("image/"))
                .unwrap_or(false);
            if is_image {
                if let Some(url) = file.get("url_private").and_then(Value::as_str) {
                    image_urls.push(url.to_string());
                }
            }
        }
    }
    if text.is_empty() && image_urls.is_empty() {
        return None;
    }
    Some(SlackMessage {
        channel,
        user,
        text,
        image_urls,
    })
}

async fn slack_post(client: &reqwest::Client, bot_token: &str, channel: &str, text: &str) {
    for chunk in text_chunks(text, 3000) {
        let resp = client
            .post("https://slack.com/api/chat.postMessage")
            .header("Authorization", format!("Bearer {bot_token}"))
            .json(&json!({"channel": channel, "text": chunk}))
            .send()
            .await;
        match resp {
            Ok(resp) if resp.status().is_success() => {}
            Ok(resp) => eprintln!("slack: chat.postMessage HTTP {}", resp.status()),
            Err(err) => eprintln!("slack: chat.postMessage failed: {err}"),
        }
    }
}

/// Slack Socket Mode loop: opens a websocket via
/// `apps.connections.open`, acks each envelope, runs user messages
/// through the agent, and replies with `chat.postMessage`.
pub async fn run_slack(
    cfg: Config,
    paths: Paths,
    app_token: String,
    bot_token: String,
) -> Result<()> {
    fire_gateway_start(&cfg, "slack").await;
    let allowed: Vec<String> = cfg.channels.slack_allowed_users.clone();
    let runtime = ChannelRuntime::new(cfg, paths);
    let client = http_client()?;
    if allowed.is_empty() {
        eprintln!(
            "warning: any Slack user who can mention this bot can drive this agent. \
             Set channels.slack_allowed_users to your user id."
        );
    }
    let mut backoff = 2u64;
    loop {
        match slack_connect(&runtime, &client, &app_token, &bot_token, &allowed).await {
            Ok(()) => {}
            Err(err) => {
                eprintln!("slack: session ended ({err:#}); reconnecting in {backoff}s");
            }
        }
        tokio::time::sleep(Duration::from_secs(backoff)).await;
        backoff = (backoff * 2).min(60);
    }
}

async fn slack_connect(
    runtime: &ChannelRuntime,
    client: &reqwest::Client,
    app_token: &str,
    bot_token: &str,
    allowed: &[String],
) -> Result<()> {
    use futures::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message as WsMessage;

    let opened: Value = client
        .post("https://slack.com/api/apps.connections.open")
        .header("Authorization", format!("Bearer {app_token}"))
        .send()
        .await
        .map_err(|e| anyhow!("apps.connections.open: {e}"))?
        .json()
        .await
        .map_err(|e| anyhow!("apps.connections.open parse: {e}"))?;
    if opened.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(anyhow!(
            "Slack refused the Socket Mode connection: {opened}"
        ));
    }
    let url = opened
        .get("url")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("apps.connections.open returned no url"))?;
    let (mut socket, _) = tokio_tungstenite::connect_async(url)
        .await
        .map_err(|e| anyhow!("websocket connect: {e}"))?;

    while let Some(incoming) = socket.next().await {
        let message = incoming.map_err(|e| anyhow!("websocket read: {e}"))?;
        let WsMessage::Text(text) = message else {
            continue;
        };
        let Ok(envelope) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        let envelope_id = envelope
            .get("envelope_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        // Ack first: Socket Mode expects the ack before the 3s deadline.
        if !envelope_id.is_empty() {
            let ack = json!({"envelope_id": envelope_id});
            let _ = socket.send(WsMessage::Text(ack.to_string().into())).await;
        }
        let Some(msg) = parse_slack_message(&envelope) else {
            continue;
        };
        if !allowed.is_empty() && !allowed.iter().any(|a| a == &msg.user) {
            eprintln!("slack: ignoring user {} (not allowed)", msg.user);
            continue;
        }
        let mut prompt = msg.text.clone();
        for (idx, image_url) in msg.image_urls.iter().enumerate() {
            let resp = client
                .get(image_url)
                .header("Authorization", format!("Bearer {bot_token}"))
                .send()
                .await;
            if let Ok(resp) = resp {
                if let Ok(bytes) = resp.bytes().await {
                    let name = format!("slack-{}-{idx}.png", msg.channel);
                    if let Ok(path) = save_incoming(runtime, &name, &bytes) {
                        prompt.push_str(&format!(
                            "\n[image saved at {} — use the vision tool on it if asked]",
                            path.display()
                        ));
                    }
                }
            }
        }
        if prompt.trim().is_empty() {
            prompt = "Describe this image.".into();
        }
        let key = format!("slack:{}", msg.channel);
        let reply = match runtime.handle(&key, "slack", &prompt).await {
            Ok(reply) => reply,
            Err(err) => format!("error: {err:#}"),
        };
        slack_post(client, bot_token, &msg.channel, &reply).await;
    }
    Err(anyhow!("websocket closed"))
}

// ---------------------------------------------------------------- whatsapp

const WHATSAPP_GRAPH: &str = "https://graph.facebook.com/v21.0";

struct WaMessage {
    from: String,
    kind: String,
    body: String,
    caption: String,
    media_id: Option<String>,
}

/// Extracts user messages from a Meta webhook payload of the shape
/// `entry[].changes[].value.messages[]`. Status callbacks are ignored.
fn parse_whatsapp_messages(payload: &Value) -> Vec<WaMessage> {
    let mut out = Vec::new();
    let Some(entries) = payload.get("entry").and_then(Value::as_array) else {
        return out;
    };
    for entry in entries {
        let Some(changes) = entry.get("changes").and_then(Value::as_array) else {
            continue;
        };
        for change in changes {
            let Some(messages) = change.pointer("/value/messages").and_then(Value::as_array) else {
                continue;
            };
            for message in messages {
                let from = message
                    .get("from")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if from.is_empty() {
                    continue;
                }
                let kind = message
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("text")
                    .to_string();
                let body = message
                    .pointer("/text/body")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let caption = message
                    .pointer("/image/caption")
                    .or_else(|| message.pointer("/document/caption"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let media_id = ["image", "audio", "document", "video"]
                    .iter()
                    .find_map(|field| {
                        message
                            .pointer(&format!("/{field}/id"))
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    });
                if body.is_empty() && caption.is_empty() && media_id.is_none() {
                    continue;
                }
                out.push(WaMessage {
                    from,
                    kind,
                    body,
                    caption,
                    media_id,
                });
            }
        }
    }
    out
}

async fn whatsapp_download_media(
    client: &reqwest::Client,
    token: &str,
    media_id: &str,
) -> Result<Vec<u8>> {
    let meta: Value = client
        .get(format!("{WHATSAPP_GRAPH}/{media_id}"))
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await
        .map_err(|e| anyhow!("media lookup: {e}"))?
        .json()
        .await
        .map_err(|e| anyhow!("media lookup parse: {e}"))?;
    let url = meta
        .get("url")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("media lookup returned no url: {meta}"))?;
    let bytes = client
        .get(url)
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await
        .map_err(|e| anyhow!("media download: {e}"))?
        .bytes()
        .await
        .map_err(|e| anyhow!("media download read: {e}"))?;
    Ok(bytes.to_vec())
}

async fn whatsapp_send(
    client: &reqwest::Client,
    token: &str,
    phone_number_id: &str,
    to: &str,
    text: &str,
) {
    for chunk in text_chunks(text, 4000) {
        let resp = client
            .post(format!("{WHATSAPP_GRAPH}/{phone_number_id}/messages"))
            .header("Authorization", format!("Bearer {token}"))
            .json(&json!({
                "messaging_product": "whatsapp",
                "to": to,
                "type": "text",
                "text": {"body": chunk}
            }))
            .send()
            .await;
        match resp {
            Ok(resp) if resp.status().is_success() => {}
            Ok(resp) => eprintln!("whatsapp: send HTTP {}", resp.status()),
            Err(err) => eprintln!("whatsapp: send failed: {err}"),
        }
    }
}

pub struct WhatsappOptions {
    pub host: String,
    pub port: u16,
    pub phone_number_id: String,
    pub token: String,
    pub verify_token: String,
    pub app_secret: String,
}

#[derive(Clone)]
struct WhatsappState {
    runtime: ChannelRuntime,
    phone_number_id: String,
    token: String,
    verify_token: String,
    app_secret: String,
    allowed: Vec<String>,
}

/// WhatsApp Cloud API webhook channel: Meta POSTs events to
/// `/webhook/whatsapp`, the agent answers via the Graph API. GET on the
/// same path completes Meta's verify handshake.
pub async fn run_whatsapp(cfg: Config, paths: Paths, options: WhatsappOptions) -> Result<()> {
    fire_gateway_start(&cfg, "whatsapp").await;
    let allowed = cfg.channels.whatsapp_allowed_users.clone();
    let state = WhatsappState {
        runtime: ChannelRuntime::new(cfg, paths),
        phone_number_id: options.phone_number_id.clone(),
        token: options.token,
        verify_token: options.verify_token,
        app_secret: options.app_secret,
        allowed,
    };
    let app = Router::new()
        .route(
            "/webhook/whatsapp",
            get(whatsapp_verify).post(whatsapp_webhook),
        )
        .with_state(state);
    let addr = format!("{}:{}", options.host, options.port);
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .with_context(|| format!("binding WhatsApp webhook on {addr}"))?;
    eprintln!(
        "d-agent WhatsApp channel listening on http://{addr}/webhook/whatsapp \
         (point your Meta app webhook here; requires public HTTPS)"
    );
    axum::serve(listener, app)
        .await
        .map_err(|e| anyhow!("WhatsApp webhook stopped: {e}"))
}

async fn whatsapp_verify(
    State(state): State<WhatsappState>,
    query: axum::extract::Query<std::collections::HashMap<String, String>>,
) -> impl axum::response::IntoResponse {
    let mode_ok = query
        .get("hub.mode")
        .map(|m| m == "subscribe")
        .unwrap_or(false);
    let token_ok = state.verify_token.is_empty()
        || query
            .get("hub.verify_token")
            .map(|t| t == &state.verify_token)
            .unwrap_or(false);
    if mode_ok && token_ok {
        let challenge = query.get("hub.challenge").cloned().unwrap_or_default();
        (axum::http::StatusCode::OK, challenge)
    } else {
        (axum::http::StatusCode::FORBIDDEN, String::new())
    }
}

async fn whatsapp_webhook(
    State(state): State<WhatsappState>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    if !state.app_secret.is_empty() {
        let provided = headers
            .get("x-hub-signature-256")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let expected = format!(
            "sha256={}",
            crate::util::hex_lower(&crate::util::hmac_sha256(
                state.app_secret.as_bytes(),
                &body
            ))
        );
        if provided != expected {
            return (axum::http::StatusCode::UNAUTHORIZED, "bad signature").into_response();
        }
    }
    let payload: Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(_) => return (axum::http::StatusCode::BAD_REQUEST, "invalid JSON").into_response(),
    };
    let client = match http_client() {
        Ok(client) => client,
        Err(err) => {
            return (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                format!("{err:#}"),
            )
                .into_response()
        }
    };
    for message in parse_whatsapp_messages(&payload) {
        if !state.allowed.is_empty() && !state.allowed.iter().any(|a| a == &message.from) {
            eprintln!("whatsapp: ignoring sender {} (not allowed)", message.from);
            continue;
        }
        let mut prompt = message.body.clone();
        if let Some(media_id) = &message.media_id {
            match whatsapp_download_media(&client, &state.token, media_id).await {
                Ok(bytes) => {
                    if message.kind == "audio" {
                        let model = state.runtime.cfg.media.transcription_model.clone();
                        let transcript = match crate::tools::media::endpoint_for_config(
                            &state.runtime.cfg,
                            Some(&model),
                        ) {
                            Ok(ep) => crate::tools::media::transcribe_upload(
                                &ep,
                                &model,
                                "audio.ogg",
                                "audio/ogg",
                                &bytes,
                                None,
                            )
                            .await
                            .ok(),
                            Err(_) => None,
                        };
                        prompt = match transcript {
                            Some(text) => format!("[voice note transcript] {text}"),
                            None => {
                                "[voice note could not be transcribed — ask the user to type it]"
                                    .into()
                            }
                        };
                    } else {
                        let ext = if message.kind == "image" {
                            "jpg"
                        } else {
                            "bin"
                        };
                        match save_incoming(
                            &state.runtime,
                            &format!("wa-{}-{}.{}", message.from, media_id, ext),
                            &bytes,
                        ) {
                            Ok(path) => {
                                let note = if message.kind == "image" {
                                    format!(
                                        "[image saved at {} — use the vision tool on it if asked]\n\n{}",
                                        path.display(),
                                        message.caption
                                    )
                                } else {
                                    format!(
                                        "[file saved at {}]\n\n{}",
                                        path.display(),
                                        message.caption
                                    )
                                };
                                prompt = note;
                            }
                            Err(_) => {
                                prompt = format!(
                                    "[media download succeeded but could not be saved]\n\n{}",
                                    message.caption
                                );
                            }
                        }
                    }
                }
                Err(err) => {
                    eprintln!("whatsapp: media download failed: {err:#}");
                    prompt = format!(
                        "[media download failed]\n\n{}",
                        if message.body.is_empty() {
                            message.caption.clone()
                        } else {
                            message.body.clone()
                        }
                    );
                }
            }
        }
        if prompt.trim().is_empty() {
            continue;
        }
        let key = format!("whatsapp:{}", message.from);
        let reply = match state.runtime.handle(&key, "whatsapp", &prompt).await {
            Ok(reply) => reply,
            Err(err) => format!("error: {err:#}"),
        };
        whatsapp_send(
            &client,
            &state.token,
            &state.phone_number_id,
            &message.from,
            &reply,
        )
        .await;
    }
    (axum::http::StatusCode::OK, "EVENT_RECEIVED").into_response()
}

// -------------------------------------------------------------------- email

use std::pin::Pin;
use std::task::{Context as TaskContext, Poll};
use tokio::io::{
    AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, BufReader,
    ReadHalf, WriteHalf,
};

trait ReadWrite: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> ReadWrite for T {}

struct AnyStream(Box<dyn ReadWrite>);

impl AsyncRead for AnyStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut *self.0).poll_read(cx, buf)
    }
}

impl AsyncWrite for AnyStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut *self.0).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut *self.0).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut *self.0).poll_shutdown(cx)
    }
}

async fn connect_mail_stream(
    host: &str,
    port: u16,
    use_tls: bool,
) -> Result<(ReadHalf<AnyStream>, WriteHalf<AnyStream>)> {
    let tcp = tokio::net::TcpStream::connect((host, port))
        .await
        .with_context(|| format!("connecting to {host}:{port}"))?;
    let stream: AnyStream = if use_tls {
        let roots =
            rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        #[allow(deprecated)]
        let config = rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .map_err(|e| anyhow!("building TLS client config: {e}"))?
        .with_root_certificates(roots)
        .with_no_client_auth();
        let server_name = rustls::pki_types::ServerName::try_from(host.to_string())
            .map_err(|e| anyhow!("invalid server name '{host}': {e}"))?;
        let tls = tokio_rustls::TlsConnector::from(std::sync::Arc::new(config))
            .connect(server_name, tcp)
            .await
            .map_err(|e| anyhow!("TLS handshake with {host}:{port}: {e}"))?;
        AnyStream(Box::new(tls))
    } else {
        AnyStream(Box::new(tcp))
    };
    Ok(tokio::io::split(stream))
}

fn mail_use_tls(host: &str, port: u16) -> bool {
    // Loopback dev servers (test doubles) speak plain; everything else
    // defaults to implicit TLS (993/465).
    if host == "127.0.0.1" || host == "localhost" || host == "::1" {
        return port == 993 || port == 465;
    }
    true
}

struct LineIo {
    reader: BufReader<ReadHalf<AnyStream>>,
    writer: WriteHalf<AnyStream>,
}

impl LineIo {
    async fn read_line(&mut self) -> Result<String> {
        let mut line = String::new();
        let n = self
            .reader
            .read_line(&mut line)
            .await
            .map_err(|e| anyhow!("reading: {e}"))?;
        if n == 0 {
            return Err(anyhow!("connection closed"));
        }
        Ok(line.trim_end_matches(['\r', '\n']).to_string())
    }

    async fn read_exact_vec(&mut self, count: usize) -> Result<Vec<u8>> {
        let mut buf = vec![0u8; count];
        self.reader
            .read_exact(&mut buf)
            .await
            .map_err(|e| anyhow!("reading literal: {e}"))?;
        Ok(buf)
    }

    async fn write_line(&mut self, line: &str) -> Result<()> {
        self.writer
            .write_all(line.as_bytes())
            .await
            .map_err(|e| anyhow!("writing: {e}"))?;
        self.writer
            .write_all(b"\r\n")
            .await
            .map_err(|e| anyhow!("writing: {e}"))?;
        self.writer
            .flush()
            .await
            .map_err(|e| anyhow!("flushing: {e}"))?;
        Ok(())
    }

    async fn write_bytes(&mut self, bytes: &[u8]) -> Result<()> {
        self.writer
            .write_all(bytes)
            .await
            .map_err(|e| anyhow!("writing: {e}"))?;
        self.writer
            .flush()
            .await
            .map_err(|e| anyhow!("flushing: {e}"))?;
        Ok(())
    }
}

/// Reads IMAP lines until the tagged completion line for `tag`.
async fn imap_read_tagged(io: &mut LineIo, tag: &str) -> Result<Vec<String>> {
    let mut lines = Vec::new();
    loop {
        let line = io.read_line().await?;
        let done = line.starts_with(&format!("{tag} "));
        lines.push(line);
        if done {
            return Ok(lines);
        }
    }
}

async fn imap_command(io: &mut LineIo, tag: &str, command: &str) -> Result<Vec<String>> {
    io.write_line(&format!("{tag} {command}")).await?;
    imap_read_tagged(io, tag).await
}

fn imap_escape(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

fn parse_imap_search(lines: &[String]) -> Vec<u64> {
    let mut ids = Vec::new();
    for line in lines {
        if let Some(rest) = line.strip_prefix("* SEARCH") {
            for token in rest.split_whitespace() {
                if let Ok(id) = token.parse::<u64>() {
                    ids.push(id);
                }
            }
        }
    }
    ids
}

/// Fetches one whole message (`BODY.PEEK[]`), returning the raw bytes.
async fn imap_fetch(io: &mut LineIo, tag: &str, id: u64) -> Result<Vec<u8>> {
    io.write_line(&format!("{tag} FETCH {id} (BODY.PEEK[])"))
        .await?;
    loop {
        let line = io.read_line().await?;
        if let Some(open) = line.rfind('{') {
            if line.ends_with('}') {
                if let Ok(count) = line[open + 1..line.len() - 1].parse::<usize>() {
                    let literal = io.read_exact_vec(count).await?;
                    // Trailing ")" line + tagged line follow; drain them.
                    let _ = imap_read_tagged(io, tag).await;
                    return Ok(literal);
                }
            }
        }
        if line.starts_with(&format!("{tag} ")) {
            return Err(anyhow!("FETCH {id} failed: {line}"));
        }
    }
}

fn decode_qp(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut i = 0;
    while i < data.len() {
        if data[i] == b'=' && i + 2 < data.len() {
            if data[i + 1] == b'\r' && data[i + 2] == b'\n' {
                i += 3;
                continue;
            }
            if data[i + 1] == b'\n' {
                i += 2;
                continue;
            }
            let hex = |b: u8| -> Option<u8> {
                match b {
                    b'0'..=b'9' => Some(b - b'0'),
                    b'A'..=b'F' => Some(b - b'A' + 10),
                    b'a'..=b'f' => Some(b - b'a' + 10),
                    _ => None,
                }
            };
            if let (Some(hi), Some(lo)) = (hex(data[i + 1]), hex(data[i + 2])) {
                out.push(hi * 16 + lo);
                i += 3;
                continue;
            }
        }
        out.push(data[i]);
        i += 1;
    }
    out
}

/// Decodes RFC 2047 encoded-words in a header value (utf-8 B/Q only).
fn decode_mime_words(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(start) = rest.find("=?") {
        out.push_str(&rest[..start]);
        let tail = &rest[start + 2..];
        let Some(end) = tail.find("?=") else {
            out.push_str(&rest[start..]);
            return out;
        };
        let word = &tail[..end];
        let parts: Vec<&str> = word.splitn(3, '?').collect();
        if parts.len() == 3 {
            let decoded = if parts[1].eq_ignore_ascii_case("B") {
                crate::tools::media::base64_decode(parts[2])
                    .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                    .unwrap_or_default()
            } else if parts[1].eq_ignore_ascii_case("Q") {
                String::from_utf8_lossy(&decode_qp(parts[2].replace('_', " ").as_bytes()))
                    .into_owned()
            } else {
                String::new()
            };
            out.push_str(&decoded);
        }
        rest = &tail[end + 2..];
    }
    out.push_str(rest);
    out
}

struct ParsedEmail {
    from_addr: String,
    subject: String,
    body: String,
}

/// Pulls the first text/plain part (else first text/html, stripped)
/// out of a multipart body. Returns `None` for non-multipart input.
fn extract_text_part(body: &str, content_type: &str) -> Option<String> {
    let boundary = content_type
        .split(';')
        .find_map(|part| part.trim().strip_prefix("boundary="))
        .map(|b| b.trim().trim_matches('"'))?;
    if boundary.is_empty() {
        return None;
    }
    let marker = format!("--{boundary}");
    let mut html_fallback: Option<String> = None;
    for chunk in body.split(&marker) {
        let chunk = chunk.trim();
        if chunk.is_empty() || chunk.starts_with("--") {
            continue;
        }
        let (part_head, part_body) = match chunk.split_once("\r\n\r\n") {
            Some(pair) => pair,
            None => match chunk.split_once("\n\n") {
                Some(pair) => pair,
                None => continue,
            },
        };
        let mut pcte = String::new();
        let mut ptype = String::new();
        for line in part_head.lines() {
            if let Some((key, value)) = line.split_once(':') {
                match key.trim().to_ascii_lowercase().as_str() {
                    "content-transfer-encoding" => pcte = value.trim().to_ascii_lowercase(),
                    "content-type" => ptype = value.trim().to_ascii_lowercase(),
                    _ => {}
                }
            }
        }
        let decoded = if pcte.contains("base64") {
            let compact: String = part_body.chars().filter(|c| !c.is_whitespace()).collect();
            crate::tools::media::base64_decode(&compact)
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                .unwrap_or_else(|_| part_body.to_string())
        } else if pcte.contains("quoted-printable") {
            String::from_utf8_lossy(&decode_qp(part_body.as_bytes())).into_owned()
        } else {
            part_body.to_string()
        };
        if ptype.contains("text/plain") {
            return Some(decoded.trim().to_string());
        }
        if ptype.contains("text/html") && html_fallback.is_none() {
            html_fallback = Some(crate::util::html_to_text(&decoded));
        }
    }
    html_fallback
}

fn parse_email(raw: &[u8]) -> ParsedEmail {
    let text = String::from_utf8_lossy(raw);
    let (head, body) = match text.split_once("\r\n\r\n") {
        Some((h, b)) => (h, b),
        None => match text.split_once("\n\n") {
            Some((h, b)) => (h, b),
            None => (text.as_ref(), ""),
        },
    };
    let mut headers: std::collections::HashMap<String, String> = Default::default();
    let mut last_key: Option<String> = None;
    for line in head.lines() {
        if let Some(stripped) = line.strip_prefix([' ', '\t']) {
            if let Some(key) = &last_key {
                if let Some(value) = headers.get_mut(key) {
                    value.push(' ');
                    value.push_str(stripped.trim());
                }
            }
            continue;
        }
        if let Some((key, value)) = line.split_once(':') {
            let key = key.trim().to_ascii_lowercase();
            headers.insert(key.clone(), decode_mime_words(value.trim()));
            last_key = Some(key);
        }
    }
    let from_raw = headers.get("from").cloned().unwrap_or_default();
    let from_addr = extract_addr(&from_raw);
    let subject = headers.get("subject").cloned().unwrap_or_default();
    let cte = headers
        .get("content-transfer-encoding")
        .map(|v| v.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let ctype_raw = headers.get("content-type").cloned().unwrap_or_default();
    let ctype = ctype_raw.trim().to_ascii_lowercase();
    let decode_cte = |text: &str, encoding: &str| -> String {
        let decoded: Vec<u8> = if encoding.contains("base64") {
            let compact: String = text.chars().filter(|c| !c.is_whitespace()).collect();
            crate::tools::media::base64_decode(&compact)
                .unwrap_or_else(|_| text.as_bytes().to_vec())
        } else if encoding.contains("quoted-printable") {
            decode_qp(text.as_bytes())
        } else {
            text.as_bytes().to_vec()
        };
        String::from_utf8_lossy(&decoded).into_owned()
    };
    let mut body_text = if ctype.contains("multipart/") {
        extract_text_part(body, &ctype_raw).unwrap_or_else(|| decode_cte(body, &cte))
    } else if ctype.contains("text/html") {
        crate::util::html_to_text(&decode_cte(body, &cte))
    } else {
        decode_cte(body, &cte)
    };
    if body_text.len() > 20_000 {
        body_text.truncate(20_000);
    }
    ParsedEmail {
        from_addr,
        subject,
        body: body_text,
    }
}

fn extract_addr(from: &str) -> String {
    if let Some(start) = from.find('<') {
        if let Some(end) = from[start..].find('>') {
            return from[start + 1..start + end].trim().to_string();
        }
    }
    from.split_whitespace()
        .find(|token| token.contains('@'))
        .map(|token| token.trim_matches(['<', '>', ',', ';']).to_string())
        .unwrap_or_else(|| from.trim().to_string())
}

async fn smtp_read_reply(io: &mut LineIo) -> Result<(u16, String)> {
    loop {
        let line = io.read_line().await?;
        if line.len() >= 3 {
            if let Ok(code) = line[..3].parse::<u16>() {
                let done = line.len() == 3 || line.as_bytes().get(3) == Some(&b' ');
                if done {
                    return Ok((code, line));
                }
                continue;
            }
        }
        return Err(anyhow!("malformed SMTP reply: {line}"));
    }
}

async fn smtp_expect(io: &mut LineIo, want: u16, what: &str) -> Result<()> {
    let (code, line) = smtp_read_reply(io).await?;
    if code != want {
        return Err(anyhow!("SMTP {what}: expected {want}, got '{line}'"));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn smtp_send(
    host: &str,
    port: u16,
    user: &str,
    pass: &str,
    from_addr: &str,
    to_addr: &str,
    subject: &str,
    body: &str,
) -> Result<()> {
    let (reader, writer) = connect_mail_stream(host, port, mail_use_tls(host, port)).await?;
    let mut io = LineIo {
        reader: BufReader::new(reader),
        writer,
    };
    smtp_expect(&mut io, 220, "greeting").await?;
    io.write_line("EHLO d-agent").await?;
    smtp_expect(&mut io, 250, "ehlo").await?;
    io.write_line("AUTH LOGIN").await?;
    smtp_expect(&mut io, 334, "auth login").await?;
    io.write_line(&crate::tools::media::base64_encode(user.as_bytes()))
        .await?;
    smtp_expect(&mut io, 334, "auth user").await?;
    io.write_line(&crate::tools::media::base64_encode(pass.as_bytes()))
        .await?;
    smtp_expect(&mut io, 235, "auth pass").await?;
    io.write_line(&format!("MAIL FROM:<{from_addr}>")).await?;
    smtp_expect(&mut io, 250, "mail from").await?;
    io.write_line(&format!("RCPT TO:<{to_addr}>")).await?;
    smtp_expect(&mut io, 250, "rcpt to").await?;
    io.write_line("DATA").await?;
    smtp_expect(&mut io, 354, "data").await?;
    let subject = if subject.to_ascii_lowercase().starts_with("re:") {
        subject.to_string()
    } else {
        format!("Re: {subject}")
    };
    let mut message = format!(
        "From: {from_addr}\r\nTo: {to_addr}\r\nSubject: {subject}\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n"
    );
    for line in body.lines() {
        if line.starts_with('.') {
            message.push('.');
        }
        message.push_str(line);
        message.push_str("\r\n");
    }
    message.push_str(".\r\n");
    io.write_bytes(message.as_bytes()).await?;
    smtp_expect(&mut io, 250, "message body").await?;
    let _ = io.write_line("QUIT").await;
    Ok(())
}

pub struct EmailOptions {
    pub imap_host: String,
    pub imap_port: u16,
    pub smtp_host: String,
    pub smtp_port: u16,
    pub from_address: String,
    pub user: String,
    pub pass: String,
    pub poll_secs: u64,
}

/// Email channel: poll IMAP for unseen mail, run each through the agent
/// in a per-sender session, and reply over SMTP.
pub async fn run_email(cfg: Config, paths: Paths, options: EmailOptions) -> Result<()> {
    fire_gateway_start(&cfg, "email").await;
    let allowed: Vec<String> = cfg
        .channels
        .email_allowed_senders
        .iter()
        .map(|s| s.to_ascii_lowercase())
        .collect();
    let runtime = ChannelRuntime::new(cfg, paths);
    let poll = Duration::from_secs(options.poll_secs.max(5));
    let mut backoff = 5u64;
    loop {
        match email_poll_once(&runtime, &options, &allowed).await {
            Ok(processed) => {
                if processed > 0 {
                    eprintln!("email: processed {processed} message(s)");
                }
                backoff = 5;
            }
            Err(err) => {
                eprintln!("email: poll failed ({err:#}); retrying in {backoff}s");
                tokio::time::sleep(Duration::from_secs(backoff)).await;
                backoff = (backoff * 2).min(300);
                continue;
            }
        }
        tokio::time::sleep(poll).await;
    }
}

async fn email_poll_once(
    runtime: &ChannelRuntime,
    options: &EmailOptions,
    allowed: &[String],
) -> Result<usize> {
    let (reader, writer) = connect_mail_stream(
        &options.imap_host,
        options.imap_port,
        mail_use_tls(&options.imap_host, options.imap_port),
    )
    .await?;
    let mut io = LineIo {
        reader: BufReader::new(reader),
        writer,
    };
    let greeting = io.read_line().await?;
    if !greeting.starts_with("* OK") {
        return Err(anyhow!("unexpected IMAP greeting: {greeting}"));
    }
    let mut tag_no = 0u64;
    let next_tag = |tag_no: &mut u64| {
        *tag_no += 1;
        format!("a{}", *tag_no)
    };
    let tag = next_tag(&mut tag_no);
    let login = imap_command(
        &mut io,
        &tag,
        &format!(
            "LOGIN \"{}\" \"{}\"",
            imap_escape(&options.user),
            imap_escape(&options.pass)
        ),
    )
    .await?;
    if !login.last().map(|l| l.contains("OK")).unwrap_or(false) {
        return Err(anyhow!("IMAP LOGIN failed: {:?}", login.last()));
    }
    let tag = next_tag(&mut tag_no);
    imap_command(&mut io, &tag, "SELECT INBOX").await?;
    let tag = next_tag(&mut tag_no);
    let search = imap_command(&mut io, &tag, "SEARCH UNSEEN").await?;
    let ids = parse_imap_search(&search);
    let mut processed = 0usize;
    for id in ids.into_iter().take(5) {
        let tag = next_tag(&mut tag_no);
        let raw = match imap_fetch(&mut io, &tag, id).await {
            Ok(raw) => raw,
            Err(err) => {
                eprintln!("email: FETCH {id} failed: {err:#}");
                continue;
            }
        };
        let parsed = parse_email(&raw);
        let sender = parsed.from_addr.to_ascii_lowercase();
        if !allowed.is_empty() && !allowed.iter().any(|a| a == &sender) {
            eprintln!("email: ignoring sender {} (not allowed)", parsed.from_addr);
            let tag = next_tag(&mut tag_no);
            let _ = imap_command(&mut io, &tag, &format!("STORE {id} +FLAGS (\\Seen)")).await;
            continue;
        }
        let prompt = format!(
            "New email arrived.\nFrom: {}\nSubject: {}\n\n{}\n\nReply to this email — your final answer will be sent back as the reply.",
            parsed.from_addr, parsed.subject, parsed.body
        );
        let key = format!("email:{sender}");
        let reply = match runtime.handle(&key, "email", &prompt).await {
            Ok(reply) => reply,
            Err(err) => format!("error: {err:#}"),
        };
        if let Err(err) = smtp_send(
            &options.smtp_host,
            options.smtp_port,
            &options.user,
            &options.pass,
            &options.from_address,
            &parsed.from_addr,
            &parsed.subject,
            &reply,
        )
        .await
        {
            eprintln!("email: SMTP reply to {} failed: {err:#}", parsed.from_addr);
        } else {
            processed += 1;
        }
        let tag = next_tag(&mut tag_no);
        let _ = imap_command(&mut io, &tag, &format!("STORE {id} +FLAGS (\\Seen)")).await;
    }
    let tag = next_tag(&mut tag_no);
    let _ = imap_command(&mut io, &tag, "LOGOUT").await;
    Ok(processed)
}

// ------------------------------------------------------------------- webhook

#[derive(Debug, Deserialize)]
pub struct WebhookRequest {
    #[serde(default)]
    pub chat_id: Option<String>,
    pub text: String,
}

pub struct TelegramWebhookOptions {
    /// Public HTTPS URL Telegram will POST updates to (set via setWebhook).
    pub public_url: String,
    /// Local bind port for the webhook listener.
    pub port: u16,
    /// Secret echoed back in X-Telegram-Bot-Api-Secret-Token.
    pub secret: String,
}

#[derive(Clone)]
struct TelegramWebhookState {
    runtime: Arc<ChannelRuntime>,
    client: reqwest::Client,
    api: String,
    token: String,
    secret: String,
    allowed: Arc<std::sync::Mutex<Vec<String>>>,
    guest_mode: bool,
    pairing_enabled: bool,
    require_mention: bool,
    bot_username: String,
}

/// Telegram webhook mode (cloud deployments): registers the URL with
/// setWebhook, verifies the secret header, and feeds updates through
/// the same handler as long polling.
pub async fn run_telegram_webhook(
    cfg: Config,
    paths: Paths,
    token: String,
    options: TelegramWebhookOptions,
) -> Result<()> {
    fire_gateway_start(&cfg, "telegram-webhook").await;
    let runtime = Arc::new(ChannelRuntime::new(cfg, paths));
    let client = http_client()?;
    let api = telegram_api_base_with(&runtime.cfg.channels, &token);
    runtime.set_http(client.clone(), api.clone());
    register_telegram_commands(&client, &api, &runtime.cfg.channels).await;
    let body = json!({
        "url": options.public_url,
        "secret_token": options.secret,
        "allowed_updates": ["message"],
        "drop_pending_updates": false,
    });
    telegram_api_json(&client, &api, "setWebhook", body)
        .await
        .map_err(|e| {
            anyhow!(
                "setWebhook failed: {}",
                crate::util::redact_telegram_tokens(&e)
            )
        })?;
    eprintln!(
        "telegram: webhook registered -> {} (listening on :{})",
        options.public_url, options.port
    );
    let bot_username =
        fetch_bot_username(&client, &api, &runtime.cfg.channels.telegram_bot_username).await;
    let state = TelegramWebhookState {
        allowed: Arc::new(std::sync::Mutex::new(
            runtime.cfg.channels.telegram_allowed_chats.clone(),
        )),
        guest_mode: runtime.cfg.channels.telegram_guest_mode,
        pairing_enabled: runtime.cfg.channels.telegram_pairing,
        require_mention: runtime.cfg.channels.telegram_require_mention,
        bot_username,
        runtime,
        client,
        api,
        token,
        secret: options.secret,
    };
    let app = Router::new()
        .route("/telegram/webhook", post(telegram_webhook_handler))
        .route("/health", get(|| async { Json(json!({"ok": true})) }))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind(("0.0.0.0", options.port))
        .await
        .with_context(|| format!("binding Telegram webhook on :{}", options.port))?;
    axum::serve(listener, app)
        .await
        .map_err(|e| anyhow!("Telegram webhook stopped: {e}"))
}

async fn telegram_webhook_handler(
    State(state): State<TelegramWebhookState>,
    headers: axum::http::HeaderMap,
    Json(update): Json<Value>,
) -> axum::http::StatusCode {
    let provided = headers
        .get("x-telegram-bot-api-secret-token")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if provided != state.secret {
        eprintln!("telegram: webhook call with bad secret token rejected");
        return axum::http::StatusCode::UNAUTHORIZED;
    }
    let update_id = update.get("update_id").and_then(Value::as_u64).unwrap_or(0);
    if let Some(callback) = update.get("callback_query") {
        handle_telegram_callback(&state.runtime, &state.client, &state.api, callback).await;
        return axum::http::StatusCode::OK;
    }
    let Some(message) = update.get("message") else {
        return axum::http::StatusCode::OK;
    };
    handle_telegram_update(
        &state.runtime,
        &state.client,
        &state.api,
        &state.token,
        message,
        update_id,
        &state.allowed,
        state.guest_mode,
        state.pairing_enabled,
        state.require_mention,
        &state.bot_username,
    )
    .await;
    axum::http::StatusCode::OK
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
    fire_gateway_start(&cfg, "webhook").await;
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
    fn discord_identify_and_parse() {
        let payload = discord_identify("Bot abc");
        assert_eq!(payload["op"], 2);
        assert_eq!(payload["d"]["token"], "Bot abc");
        let data = json!({
            "channel_id": "123", "content": "hello bot",
            "author": {"id": "42", "bot": false},
            "attachments": [{"url": "https://cdn/x.png", "content_type": "image/png"}]
        });
        let msg = parse_discord_message(&data).unwrap();
        assert_eq!(msg.channel_id, "123");
        assert_eq!(msg.text, "hello bot");
        assert_eq!(msg.image_urls.len(), 1);
        let bot = json!({
            "channel_id": "123", "content": "beep",
            "author": {"id": "9", "bot": true}, "attachments": []
        });
        assert!(parse_discord_message(&bot).is_none());
    }

    #[test]
    fn slack_mentions_strip_and_message_parse() {
        assert_eq!(
            strip_slack_mentions("<@U123> deploy please"),
            "deploy please"
        );
        assert_eq!(strip_slack_mentions("hi <@U1> and <@U2> ok"), "hi  and  ok");
        let envelope = json!({
            "type": "events_api", "envelope_id": "1",
            "payload": {"event": {
                "type": "message", "user": "U42", "channel": "C1",
                "text": "<@UBOT> run the tests"
            }}
        });
        let msg = parse_slack_message(&envelope).unwrap();
        assert_eq!(msg.channel, "C1");
        assert_eq!(msg.text, "run the tests");
        let bot = json!({
            "payload": {"event": {
                "type": "message", "user": "U42", "channel": "C1",
                "bot_id": "B1", "text": "beep"
            }}
        });
        assert!(parse_slack_message(&bot).is_none());
    }

    #[test]
    fn whatsapp_payload_parses_text_and_image() {
        let payload = json!({
            "object": "whatsapp_business_account",
            "entry": [{"changes": [{"value": {
                "messages": [
                    {"from": "15551234567", "type": "text", "text": {"body": "hello"}},
                    {"from": "15551234567", "type": "image", "image": {"id": "m1", "caption": "look"}}
                ],
                "statuses": [{"id": "wamid.1", "status": "delivered"}]
            }}]}]
        });
        let messages = parse_whatsapp_messages(&payload);
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].body, "hello");
        assert_eq!(messages[1].media_id.as_deref(), Some("m1"));
        assert_eq!(messages[1].caption, "look");
    }

    #[test]
    fn email_parsing_headers_qp_and_encoded_words() {
        let raw = b"From: Alice <alice@example.com>\r\nSubject: =?utf-8?B?U3RhdHVzIGNoZWNr?=\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: quoted-printable\r\n\r\nHello=20there=21\r\n";
        let parsed = parse_email(raw);
        assert_eq!(parsed.from_addr, "alice@example.com");
        assert_eq!(parsed.subject, "Status check");
        assert!(
            parsed.body.contains("Hello there!"),
            "body: {}",
            parsed.body
        );
        // Bare address + base64 body.
        let raw2 = b"From: bob@example.com\nSubject: hi\nContent-Transfer-Encoding: base64\n\nSGVsbG8sIHdvcmxkIQ==\n";
        let parsed2 = parse_email(raw2);
        assert_eq!(parsed2.from_addr, "bob@example.com");
        assert!(parsed2.body.trim().starts_with("Hello, world!"));
        assert_eq!(extract_addr("Carol <carol@x.io>"), "carol@x.io");
    }

    #[test]
    fn email_multipart_prefers_plain_part() {
        let raw = b"From: alice@example.com\r\nSubject: multi\r\nContent-Type: multipart/alternative; boundary=\"B\"\r\n\r\n--B\r\nContent-Type: text/html\r\n\r\n<p>html version</p>\r\n--B\r\nContent-Type: text/plain\r\nContent-Transfer-Encoding: quoted-printable\r\n\r\nplain=20winner\r\n--B--\r\n";
        let parsed = parse_email(raw);
        assert_eq!(parsed.subject, "multi");
        assert_eq!(parsed.body.trim(), "plain winner");
    }

    #[test]
    fn telegram_html_formatting() {
        let html = markdown_to_telegram_html("# Title\n\nSome **bold** and *italic* and `code` and [x](https://example.com) <script>\n\n- item one\n- [ ] todo\n- [x] done\n\n> quoted\n\n```\n**not bold**\n```");
        assert!(html.contains("<b>Title</b>"), "{html}");
        assert!(html.contains("<b>bold</b>"), "{html}");
        assert!(html.contains("<i>italic</i>"), "{html}");
        assert!(html.contains("<code>code</code>"), "{html}");
        assert!(
            html.contains("<a href=\"https://example.com\">x</a>"),
            "{html}"
        );
        assert!(html.contains("&lt;script&gt;"), "{html}");
        assert!(html.contains("\u{2611} done"), "{html}");
        assert!(html.contains("<blockquote>quoted</blockquote>"), "{html}");
        assert!(html.contains("<pre>\n**not bold**"), "{html}");
        assert!(!html.contains("<b>not bold</b>"), "{html}");
    }

    #[test]
    fn telegram_table_and_chunks() {
        let html = markdown_to_telegram_html("| a | b |\n|---|---|\n| 1 | 2 |");
        assert!(html.contains("<pre>"), "{html}");
        assert!(html.contains("| a | b |"), "{html}");
        let long = "word ".repeat(3000);
        let chunks = chunk_telegram_html(&long, 4096);
        assert!(chunks.iter().all(|c| c.chars().count() <= 4096));
        assert!(chunks.len() > 1);
        assert!(needs_rich_message("| a | b |\n|---|---|\n| 1 | 2 |"));
        assert!(!needs_rich_message("plain text"));
        assert_eq!(escape_markdown_v2("a_b.c!"), "a\\_b\\.c\\!");
    }

    #[test]
    fn slash_parsing_and_allow_tiers() {
        assert_eq!(
            parse_slash("/status").unwrap(),
            ("status".into(), "".into())
        );
        assert_eq!(
            parse_slash("/model openai/gpt-5").unwrap(),
            ("model".into(), "openai/gpt-5".into())
        );
        assert_eq!(
            parse_slash("/help@DikaBot").unwrap(),
            ("help".into(), "".into())
        );
        assert!(parse_slash("hello /help").is_none());
        assert!(parse_slash("/../etc").is_none());
        assert!(DEFAULT_USER_COMMANDS.contains(&"help"));
        assert!(ADMIN_COMMANDS.contains(&"yolo"));
        assert!(!DEFAULT_USER_COMMANDS.contains(&"yolo"));
    }

    #[test]
    fn help_and_pages_render_all_commands() {
        let home = tempfile::TempDir::new().unwrap();
        let text = help_text("telegram");
        for (name, _, _) in CHANNEL_COMMANDS {
            assert!(text.contains(&format!("/{name}")), "missing /{name}");
        }
        let paths = crate::paths::Paths::discover(Some(home.path().to_path_buf()), None).unwrap();
        let page = commands_page(&paths, 0);
        assert!(page.contains("page 1/"), "{page}");
        let last = commands_page(&paths, 99);
        assert!(last.contains("page "), "{last}");
    }

    #[test]
    fn draft_strategy_matrix() {
        assert!(stream_uses_draft("auto", true));
        assert!(stream_uses_draft("draft", true));
        assert!(!stream_uses_draft("auto", false));
        assert!(!stream_uses_draft("draft", false));
        assert!(!stream_uses_draft("edit", true));
        assert!(!stream_uses_draft("off", true));
    }

    #[test]
    fn live_edit_buffers_and_compares_final() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let live = LiveEdit::new(
                reqwest::Client::new(),
                "http://127.0.0.1:1/botTEST".into(),
                "42".into(),
                None,
                "edit",
                true,
            );
            live.push("hello ");
            live.push("world");
            let buffered = live.buffer.lock().unwrap().clone();
            assert_eq!(buffered, "hello world");
            assert!(streaming_matches_final(
                &live,
                &Ok("hello world".to_string())
            ));
            assert!(!streaming_matches_final(
                &live,
                &Ok("different".to_string())
            ));
            assert!(!streaming_matches_final(&live, &Err(anyhow::anyhow!("x"))));
        });
    }

    #[test]
    fn directory_lists_known_chats() {
        let home = tempfile::TempDir::new().unwrap();
        let paths = crate::paths::Paths::discover(Some(home.path().to_path_buf()), None).unwrap();
        let store = crate::session::SessionStore::open(&paths.state_db()).unwrap();
        let session = store
            .create_session("Ops chat", "m", "p", home.path(), "telegram", None)
            .unwrap();
        let mut state = ChannelState::default();
        state
            .chats
            .insert("telegram:-1001".into(), session.id.clone());
        state
            .chats
            .insert("telegram:-1001:t7".into(), session.id.clone());
        save_state(&paths.channels_file(), &state);
        let out = build_directory(&paths).unwrap();
        assert!(out.contains("telegram:-1001"), "{out}");
        assert!(out.contains(":t7"), "{out}");
        let file = std::fs::read_to_string(paths.root.join("channel_directory.json")).unwrap();
        assert!(file.contains("Ops chat"), "{file}");
        assert!(file.contains("\"thread_id\": 7"), "{file}");
    }

    #[test]
    fn pairing_lockout_after_repeated_failures() {
        let mut state = ChannelState::default();
        let now = crate::util::now_rfc3339();
        assert!(pair_lockout_remaining(&state, "42", &now).is_none());
        for _ in 0..MAX_PAIR_FAILURES - 1 {
            record_pair_failure(&mut state, "42");
        }
        assert!(pair_lockout_remaining(&state, "42", &now).is_none());
        record_pair_failure(&mut state, "42");
        let remaining = pair_lockout_remaining(&state, "42", &now).expect("locked out");
        assert!(remaining > 0, "{remaining}");
        // A success clears the counter.
        let mut cleared = ChannelState::default();
        cleared.pair_attempts.remove("42");
        record_pair_failure(&mut cleared, "42");
        cleared.pair_attempts.remove("42");
        assert!(pair_lockout_remaining(&cleared, "42", &now).is_none());
    }

    #[test]
    fn approval_requests_resolve_through_the_chat() {
        let home = tempfile::TempDir::new().unwrap();
        let paths = crate::paths::Paths::discover(Some(home.path().to_path_buf()), None).unwrap();
        std::env::set_var("D_AGENT_TEST_APPROVAL_TOKEN", "TEST:TOKEN");
        let mut cfg = crate::config::Config::defaults();
        cfg.channels.telegram_approvals = true;
        cfg.channels.telegram_token_env = "D_AGENT_TEST_APPROVAL_TOKEN".into();
        let runtime = ChannelRuntime::new(cfg, paths);
        assert!(runtime.telegram_approver("telegram:42").is_some());
        assert!(runtime.telegram_approver("discord:42").is_none());

        let (tx, rx) = std::sync::mpsc::channel();
        runtime
            .pending_approvals
            .lock()
            .unwrap()
            .insert("42".into(), tx);
        assert!(runtime.resolve_approval("42", true));
        assert!(rx.recv().unwrap());
        assert!(!runtime.resolve_approval("42", true));
        std::env::remove_var("D_AGENT_TEST_APPROVAL_TOKEN");
    }

    #[test]
    fn approval_timeout_validation() {
        let mut cfg = crate::config::Config::defaults();
        cfg.channels.telegram_approval_timeout_secs = 1;
        assert!(cfg.validate().is_err());
        cfg.channels.telegram_approval_timeout_secs = 300;
        cfg.validate().unwrap();
    }

    #[test]
    fn picker_choices_and_indexes() {
        let mut cfg = crate::config::Config::defaults();
        cfg.providers.get_mut("openai").unwrap().model = Some("gpt-test".into());
        let choices = model_choices(&cfg);
        assert!(!choices.is_empty());
        assert!(choices.iter().any(|(p, _)| p == "openai"));
        assert_eq!(picker_index("sm:0", "sm"), Some(0));
        assert_eq!(picker_index("sp:12", "sp"), Some(12));
        assert_eq!(picker_index("sm:x", "sm"), None);
        assert_eq!(picker_index("deny", "sm"), None);

        let home = tempfile::TempDir::new().unwrap();
        let paths = crate::paths::Paths::discover(Some(home.path().to_path_buf()), None).unwrap();
        std::fs::write(paths.personalities_dir().join("pilot.md"), "Be terse.").unwrap();
        assert_eq!(persona_choices(&paths), vec!["pilot".to_string()]);
        assert_eq!(
            chat_and_thread("telegram:-100:t7"),
            ("-100".to_string(), Some(7))
        );
        assert_eq!(chat_and_thread("telegram:42"), ("42".to_string(), None));
    }

    #[test]
    fn callback_decisions_and_goals() {
        assert_eq!(callback_decision("approve"), Some(true));
        assert_eq!(callback_decision("YES"), Some(true));
        assert_eq!(callback_decision("deny"), Some(false));
        assert_eq!(callback_decision("no"), Some(false));
        assert_eq!(callback_decision("model:42"), None);
    }

    #[test]
    fn ban_list_toggles() {
        let mut state = ChannelState::default();
        assert!(set_banned(&mut state, "42", true));
        assert!(!set_banned(&mut state, "42", true));
        assert_eq!(state.banned_users, vec!["42".to_string()]);
        assert!(!set_banned(&mut state, "43", false));
        assert!(set_banned(&mut state, "42", false));
        assert!(state.banned_users.is_empty());
    }

    #[test]
    fn pairing_administration_roundtrip() {
        let home = tempfile::TempDir::new().unwrap();
        let paths = crate::paths::Paths::discover(Some(home.path().to_path_buf()), None).unwrap();
        // Seed a pending code as offer_pairing would.
        let mut state = ChannelState::default();
        state.pairing.insert(
            "777".into(),
            PairingEntry {
                user_id: "777".into(),
                platform: "telegram".into(),
                code: "abcd1234".into(),
                expires_at: (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339(),
            },
        );
        save_state(&paths.channels_file(), &state);

        let listing = pairing_list(&paths).unwrap();
        assert!(listing.contains("abcd1234"), "{listing}");
        let approved = pairing_approve(&paths, "abcd1234").unwrap();
        assert!(approved.contains("telegram:777"), "{approved}");
        let after = pairing_list(&paths).unwrap();
        assert!(after.contains("telegram:777"), "{after}");
        assert!(!after.contains("abcd1234"), "{after}");
        let revoked = pairing_revoke(&paths, "777").unwrap();
        assert!(revoked.contains("777"));
        let cleared = pairing_clear(&paths).unwrap();
        assert!(cleared.contains("0"), "{cleared}");
    }

    #[test]
    fn topic_skill_bindings_resolve() {
        let cfg = crate::config::ChannelsConfig {
            telegram_topic_skills: vec![
                crate::config::TopicSkill {
                    chat_id: "-100".into(),
                    thread_id: Some(7),
                    skill: "release-notes".into(),
                },
                crate::config::TopicSkill {
                    chat_id: "-100".into(),
                    thread_id: None,
                    skill: "general".into(),
                },
            ],
            ..Default::default()
        };
        assert_eq!(
            topic_skill_for(&cfg, "-100", Some(7)),
            Some("release-notes")
        );
        assert_eq!(topic_skill_for(&cfg, "-100", Some(9)), Some("general"));
        assert_eq!(topic_skill_for(&cfg, "-100", None), Some("general"));
        assert_eq!(topic_skill_for(&cfg, "-200", Some(7)), None);
    }

    #[test]
    fn mention_gate_for_groups() {
        let group = json!({
            "chat": {"id": -100, "type": "supergroup"},
            "text": "hello there"
        });
        let mentioned = json!({
            "chat": {"id": -100, "type": "supergroup"},
            "text": "hey @DikaBot ping"
        });
        let reply = json!({
            "chat": {"id": -100, "type": "supergroup"},
            "text": "and then?",
            "reply_to_message": {"from": {"is_bot": true}}
        });
        let dm = json!({
            "chat": {"id": 5, "type": "private"},
            "text": "hello"
        });
        assert!(group_message_ignored(&group, true, "DikaBot"));
        assert!(!group_message_ignored(&mentioned, true, "DikaBot"));
        assert!(!group_message_ignored(&reply, true, "DikaBot"));
        assert!(!group_message_ignored(&dm, true, "DikaBot"));
        assert!(!group_message_ignored(&group, false, "DikaBot"));
        assert!(!group_message_ignored(&group, true, ""));
    }

    #[test]
    fn gateway_start_payload_and_approve_alias() {
        let payload = gateway_start_payload("telegram");
        assert_eq!(payload["event"], "gateway_start");
        assert_eq!(payload["platform"], "telegram");
        assert!(payload["pid"].as_u64().unwrap() > 0);
        assert!(payload["timestamp"].as_str().unwrap().contains('T'));
        assert!(CHANNEL_COMMANDS
            .iter()
            .any(|(name, _, _)| *name == "approve"));
        assert!(CHANNEL_COMMANDS.iter().any(|(name, _, _)| *name == "deny"));
        assert!(!ADMIN_COMMANDS.contains(&"approve"));
        assert!(DEFAULT_USER_COMMANDS.contains(&"approve"));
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
