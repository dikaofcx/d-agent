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
            let Some((incoming, was_voice)) =
                resolve_telegram_text(&runtime, &client, &api, &token, message, update_id).await
            else {
                continue;
            };
            let key = format!("telegram:{chat_id}");
            match runtime.handle(&key, "telegram", &incoming).await {
                Ok(reply) => {
                    let sent_voice = was_voice
                        && send_telegram_voice(&runtime, &client, &api, &chat_id, &reply)
                            .await
                            .is_ok();
                    if !sent_voice {
                        send_telegram(&client, &api, &chat_id, &reply).await;
                    }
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
