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
            let Some(incoming) =
                resolve_telegram_text(&runtime, &client, &api, &token, message, update_id).await
            else {
                continue;
            };
            let key = format!("telegram:{chat_id}");
            match runtime.handle(&key, "telegram", &incoming).await {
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
) -> Option<String> {
    if let Some(text) = message.get("text").and_then(Value::as_str) {
        if !text.trim().is_empty() {
            return Some(text.to_string());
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
                                return Some(format!(
                                    "[voice note transcript] {transcript}\n\n{caption}"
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
                return Some(match saved {
                    Ok(path) => format!(
                        "[voice note saved at {} — transcription failed; the user spoke a message you cannot hear. Ask them to type it or check media.transcription_model]\n\n{caption}",
                        path.display()
                    ),
                    Err(_) => "[voice note could not be saved or transcribed]".into(),
                });
            }
            Err(err) => {
                eprintln!("telegram: voice download failed: {err:#}");
                return Some("[voice note download failed]".into());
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
                Ok(path) => Some(format!(
                    "[photo saved at {} — use the vision tool on it if the user asks about it]\n\n{}",
                    path.display(),
                    if caption.is_empty() {
                        "Describe this image.".to_string()
                    } else {
                        caption
                    }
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

    if let Some(file_id) = message.pointer("/document/file_id").and_then(Value::as_str) {
        let file_name = message
            .pointer("/document/file_name")
            .and_then(Value::as_str)
            .unwrap_or("document")
            .replace(['/', '\\'], "_");
        return match download_telegram_file(client, api, token, file_id).await {
            Ok(bytes) => {
                match save_incoming(runtime, &format!("doc-{update_id}-{file_name}"), &bytes) {
                    Ok(path) => Some(format!(
                        "[document saved at {}]\n\n{}",
                        path.display(),
                        caption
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
