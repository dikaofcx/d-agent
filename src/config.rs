use crate::paths::Paths;
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ProviderKind {
    #[default]
    Openai,
    Anthropic,
    Gemini,
}

impl ProviderKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Openai => "openai",
            Self::Anthropic => "anthropic",
            Self::Gemini => "gemini",
        }
    }
}

impl std::str::FromStr for ProviderKind {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().replace('_', "-").as_str() {
            "openai" | "openai-compatible" | "openai-compat" | "oa" => Ok(Self::Openai),
            "anthropic" | "anthropic-compatible" | "anthropic-compat" | "claude" => {
                Ok(Self::Anthropic)
            }
            "gemini" | "google" | "google-ai-studio" | "vertex" => Ok(Self::Gemini),
            other => bail!("unknown provider kind '{other}' (use openai, anthropic or gemini)"),
        }
    }
}

impl std::fmt::Display for ProviderKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How the API key is sent. `auto` follows the wire format: bearer for
/// OpenAI-compatible endpoints and `x-api-key` for Anthropic-compatible ones.
/// Explicit values cover gateways that use a different header.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum AuthStyle {
    #[default]
    Auto,
    Bearer,
    XApiKey,
    ApiKey,
    GoogApiKey,
    None,
}

impl AuthStyle {
    pub fn effective(self, kind: ProviderKind) -> Self {
        match self {
            Self::Auto => match kind {
                ProviderKind::Openai => Self::Bearer,
                ProviderKind::Anthropic => Self::XApiKey,
                ProviderKind::Gemini => Self::GoogApiKey,
            },
            other => other,
        }
    }
}

impl std::str::FromStr for AuthStyle {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().replace('_', "-").as_str() {
            "auto" => Ok(Self::Auto),
            "bearer" | "authorization" => Ok(Self::Bearer),
            "x-api-key" | "xapikey" => Ok(Self::XApiKey),
            "api-key" | "apikey" => Ok(Self::ApiKey),
            "goog-api-key" | "x-goog-api-key" | "goog" => Ok(Self::GoogApiKey),
            "none" | "no-auth" | "off" => Ok(Self::None),
            other => bail!("unknown auth style '{other}' (auto, bearer, x-api-key, api-key, none)"),
        }
    }
}

impl std::fmt::Display for AuthStyle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = match self {
            Self::Auto => "auto",
            Self::Bearer => "bearer",
            Self::XApiKey => "x-api-key",
            Self::ApiKey => "api-key",
            Self::GoogApiKey => "goog-api-key",
            Self::None => "none",
        };
        f.write_str(name)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ProviderConfig {
    pub kind: ProviderKind,
    pub base_url: String,
    /// Default model for this provider. Used when `--provider` is selected
    /// without an explicit model.
    pub model: Option<String>,
    /// How the credential is sent. See [`AuthStyle`].
    pub auth: AuthStyle,
    /// Prefer `api_key_env`; a literal key is accepted for local-only setups.
    pub api_key: Option<String>,
    pub api_key_env: Option<String>,
    pub context_window: usize,
    pub headers: BTreeMap<String, String>,
    /// Key injected at runtime by `D_AGENT_API_KEY` or `--api-key`.
    /// Never serialized to disk.
    #[serde(skip)]
    pub runtime_api_key: Option<String>,
}

impl Default for ProviderConfig {
    fn default() -> Self {
        Self {
            kind: ProviderKind::Openai,
            base_url: "https://api.openai.com/v1".into(),
            model: None,
            auth: AuthStyle::Auto,
            api_key: None,
            api_key_env: Some("OPENAI_API_KEY".into()),
            context_window: 128_000,
            headers: BTreeMap::new(),
            runtime_api_key: None,
        }
    }
}

impl ProviderConfig {
    pub fn resolved_api_key(&self, provider_name: &str) -> Option<String> {
        if let Some(key) = self
            .runtime_api_key
            .as_deref()
            .map(str::trim)
            .filter(|k| !k.is_empty())
        {
            return Some(key.to_string());
        }
        if let Some(key) = self
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|k| !k.is_empty())
        {
            return Some(key.to_string());
        }
        if let Some(var) = self.api_key_env.as_deref() {
            if let Ok(value) = std::env::var(var) {
                if !value.trim().is_empty() {
                    return Some(value);
                }
            }
        }
        let upper = provider_name.to_ascii_uppercase().replace('-', "_");
        let candidates = [
            format!("{upper}_API_KEY"),
            match self.kind {
                ProviderKind::Openai => "OPENAI_API_KEY".to_string(),
                ProviderKind::Anthropic => "ANTHROPIC_API_KEY".to_string(),
                ProviderKind::Gemini => "GEMINI_API_KEY".to_string(),
            },
        ];
        for var in candidates {
            if var == self.api_key_env.clone().unwrap_or_default() {
                continue;
            }
            if let Ok(value) = std::env::var(&var) {
                if !value.trim().is_empty() {
                    return Some(value);
                }
            }
        }
        None
    }

    pub fn is_local(&self) -> bool {
        let url = self.base_url.to_ascii_lowercase();
        url.contains("localhost")
            || url.contains("127.0.0.1")
            || url.contains("0.0.0.0")
            || url.contains("[::1]")
            || url.contains("host.docker.internal")
    }

    pub fn auth_style(&self) -> AuthStyle {
        self.auth.effective(self.kind)
    }

    pub fn needs_api_key(&self) -> bool {
        self.auth_style() != AuthStyle::None && !self.is_local()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct ModelRef {
    pub provider: String,
    pub model: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentConfig {
    pub name: String,
    pub provider: String,
    pub model: String,
    pub fallbacks: Vec<ModelRef>,
    pub max_turns: usize,
    /// Wall-clock ceiling for one user turn (provider + tools). `0` disables.
    pub max_turn_seconds: u64,
    /// A single provider call that makes no progress for this long is
    /// aborted and retried/fallbacked. `0` disables.
    pub provider_stall_seconds: u64,
    /// Ceiling for one `delegate_task` child turn. `0` disables.
    pub delegate_timeout_secs: u64,
    pub max_tokens: u32,
    pub temperature: Option<f32>,
    pub context_window: usize,
    pub compress_at: f64,
    pub protect_last_n: usize,
    pub platform: String,
    /// Optional operator system-message, appended to the stable prompt tier.
    pub system_message: Option<String>,
    /// Personality name (`personalities/<name>.md` under the profile root).
    /// Appended to the stable prompt tier; `null` uses SOUL.md / defaults only.
    pub personality: Option<String>,
    /// Empty = every toolset enabled. Otherwise only these toolsets load.
    pub toolsets: Vec<String>,
    /// Optional provider/model route for `delegate_task` subagents.
    /// `null` keeps the parent's route (Hermes exposes the same switch
    /// under Settings -> Model -> Subagents).
    pub delegate_provider: Option<String>,
    pub delegate_model: Option<String>,
    /// Generate a short session title with the model after the first turn
    /// (one tiny extra completion per new session).
    pub auto_title: bool,
    pub disabled_tools: Vec<String>,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            name: "D Agent".into(),
            provider: "openai".into(),
            model: "gpt-4o-mini".into(),
            fallbacks: Vec::new(),
            max_turns: 120,
            max_turn_seconds: 1_800,
            provider_stall_seconds: 180,
            delegate_timeout_secs: 900,
            max_tokens: 4096,
            temperature: Some(0.3),
            context_window: 128_000,
            compress_at: 0.75,
            protect_last_n: 12,
            platform: "cli".into(),
            system_message: None,
            personality: None,
            delegate_provider: None,
            delegate_model: None,
            auto_title: false,
            toolsets: Vec::new(),
            disabled_tools: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct MemoryConfig {
    pub memory_enabled: bool,
    pub user_profile_enabled: bool,
    pub memory_char_limit: usize,
    pub user_char_limit: usize,
    pub write_approval: bool,
}

impl Default for MemoryConfig {
    fn default() -> Self {
        Self {
            memory_enabled: true,
            user_profile_enabled: true,
            memory_char_limit: 2_200,
            user_char_limit: 1_375,
            write_approval: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SkillsConfig {
    pub enabled: bool,
    pub write_approval: bool,
    /// New agent-created skills land here; existing skills are edited in place.
    pub create_dir: Option<PathBuf>,
    pub external_dirs: Vec<PathBuf>,
    pub project_discovery: bool,
    pub index_desc_limit: usize,
    pub auto_seed: bool,
    pub guard_agent_created: bool,
}

impl Default for SkillsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            write_approval: false,
            create_dir: None,
            external_dirs: Vec::new(),
            project_discovery: true,
            index_desc_limit: 60,
            auto_seed: true,
            guard_agent_created: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct LearningConfig {
    pub enabled: bool,
    /// Review after this many user turns even if nothing else fired.
    pub nudge_interval: usize,
    /// A turn with at least this many tool calls counts as "complex".
    pub min_tool_calls: usize,
    /// Review when a turn records at least this many failed tool calls.
    pub min_tool_errors: usize,
    /// Treat repeated tool errors as a review trigger.
    pub review_on_tool_errors: bool,
    /// Cooldown between automatic reviews.
    pub min_turns_between_reviews: usize,
    pub max_reviews_per_session: usize,
    pub review_on_correction: bool,
    pub review_on_complex: bool,
    pub review_on_skill_use: bool,
    pub review_provider: Option<String>,
    pub review_model: Option<String>,
    pub max_review_turns: usize,
    pub transcript_chars: usize,
    pub verbose: bool,
}

impl Default for LearningConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            nudge_interval: 6,
            min_tool_calls: 3,
            min_tool_errors: 2,
            review_on_tool_errors: true,
            min_turns_between_reviews: 2,
            max_reviews_per_session: 8,
            review_on_correction: true,
            review_on_complex: true,
            review_on_skill_use: true,
            review_provider: None,
            review_model: None,
            max_review_turns: 10,
            transcript_chars: 50_000,
            verbose: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ApprovalMode {
    Never,
    #[default]
    Dangerous,
    All,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SecurityConfig {
    pub approval_mode: ApprovalMode,
    pub terminal_timeout_secs: u64,
    pub max_tool_output_chars: usize,
    pub web_timeout_secs: u64,
    pub redact_secrets_in_logs: bool,
    /// Terminal execution backend for the `terminal` tool and shell hooks:
    /// `local` (default), `docker` (each command in a throwaway container
    /// with the workspace mounted at /workspace), or `ssh` (remote host).
    pub terminal_backend: String,
    /// Docker image for the `docker` backend.
    pub terminal_docker_image: String,
    /// SSH destination (`user@host[:port]` via system ssh config) for the
    /// `ssh` backend. Required when the backend is `ssh`.
    pub terminal_ssh_target: Option<String>,
    /// Append every approval decision to `logs/approvals.jsonl`.
    #[serde(default = "default_true")]
    pub approval_audit: bool,
}

fn default_true() -> bool {
    true
}

impl Default for SecurityConfig {
    fn default() -> Self {
        Self {
            approval_mode: ApprovalMode::Dangerous,
            terminal_timeout_secs: 120,
            max_tool_output_chars: 30_000,
            web_timeout_secs: 30,
            redact_secrets_in_logs: true,
            terminal_backend: "local".into(),
            terminal_docker_image: "alpine:3.20".into(),
            terminal_ssh_target: None,
            approval_audit: true,
        }
    }
}

/// Lifecycle hook commands. Each entry is a shell command; the event payload
/// is written to stdin as JSON. Hooks are observational and never abort a turn.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct HooksConfig {
    pub enabled: bool,
    /// Fired once when a messaging surface (gateway or a channel) starts.
    #[serde(default)]
    pub gateway_start: Vec<String>,
    /// Fired once when a new or resumed session is created.
    pub session_start: Vec<String>,
    /// Fired after every completed turn.
    pub turn_end: Vec<String>,
    /// Fired when a surface exits with a session.
    pub session_end: Vec<String>,
    pub timeout_secs: u64,
}

impl Default for HooksConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            gateway_start: Vec::new(),
            session_start: Vec::new(),
            turn_end: Vec::new(),
            session_end: Vec::new(),
            timeout_secs: 10,
        }
    }
}

impl HooksConfig {
    pub fn valid(&self) -> bool {
        (1..=120).contains(&self.timeout_secs)
            && self
                .gateway_start
                .iter()
                .chain(&self.session_start)
                .chain(&self.turn_end)
                .chain(&self.session_end)
                .all(|command| command.len() <= 4_096)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct McpServerConfig {
    /// Name used in tool names (`mcp__<name>__<tool>`) and in `d-agent mcp`.
    pub name: String,
    /// Executable to start (stdio transport); args/env pass through unchanged.
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    /// Transport: `stdio` (default) or `http` (Streamable HTTP / SSE-style
    /// POST endpoint; `url` required, `command` may be empty).
    #[serde(default = "default_mcp_transport")]
    pub transport: String,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
}

fn default_mcp_transport() -> String {
    "stdio".into()
}

impl Default for McpServerConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            command: String::new(),
            args: Vec::new(),
            env: BTreeMap::new(),
            enabled: true,
            transport: "stdio".into(),
            url: None,
            headers: BTreeMap::new(),
        }
    }
}

fn default_enabled() -> bool {
    true
}

/// MCP (Model Context Protocol) stdio servers exposed as tools.
///
/// The canonical shape is `{"servers": [{"name": ...}]}`. Older configs used a
/// map keyed by server name (`{"filesystem": {"command": ...}}`); that form is
/// still accepted so an existing `dagent.json` keeps working.
#[derive(Debug, Clone, Serialize)]
#[serde(default)]
pub struct McpConfig {
    pub enabled: bool,
    /// Seconds allowed for the discovery handshake per server.
    pub startup_timeout_secs: u64,
    /// Seconds allowed for one `tools/call` round trip.
    pub call_timeout_secs: u64,
    pub max_tools_per_server: usize,
    pub servers: Vec<McpServerConfig>,
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            startup_timeout_secs: 15,
            call_timeout_secs: 60,
            max_tools_per_server: 64,
            servers: Vec::new(),
        }
    }
}

impl<'de> Deserialize<'de> for McpConfig {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(default)]
        struct Canonical {
            enabled: bool,
            startup_timeout_secs: u64,
            call_timeout_secs: u64,
            max_tools_per_server: usize,
            servers: Vec<McpServerConfig>,
        }

        impl Default for Canonical {
            fn default() -> Self {
                let cfg = McpConfig::default();
                Self {
                    enabled: cfg.enabled,
                    startup_timeout_secs: cfg.startup_timeout_secs,
                    call_timeout_secs: cfg.call_timeout_secs,
                    max_tools_per_server: cfg.max_tools_per_server,
                    servers: cfg.servers,
                }
            }
        }

        #[derive(Deserialize)]
        #[serde(default)]
        struct LegacyServer {
            enabled: bool,
            command: String,
            args: Vec<String>,
            env: BTreeMap<String, String>,
        }

        impl Default for LegacyServer {
            fn default() -> Self {
                Self {
                    enabled: true,
                    command: String::new(),
                    args: Vec::new(),
                    env: BTreeMap::new(),
                }
            }
        }

        let value = serde_json::Value::deserialize(deserializer)?;
        let canonical = value.get("servers").is_some()
            || value.get("startup_timeout_secs").is_some()
            || value.get("call_timeout_secs").is_some()
            || value.get("max_tools_per_server").is_some()
            || value.get("enabled").is_some();
        if canonical {
            let parsed: Canonical =
                serde_json::from_value(value).map_err(<D::Error as serde::de::Error>::custom)?;
            return Ok(McpConfig {
                enabled: parsed.enabled,
                startup_timeout_secs: parsed.startup_timeout_secs,
                call_timeout_secs: parsed.call_timeout_secs,
                max_tools_per_server: parsed.max_tools_per_server,
                servers: parsed.servers,
            });
        }
        let map: BTreeMap<String, LegacyServer> =
            serde_json::from_value(value).map_err(<D::Error as serde::de::Error>::custom)?;
        let servers = map
            .into_iter()
            .map(|(name, server)| McpServerConfig {
                name,
                command: server.command,
                args: server.args,
                env: server.env,
                enabled: server.enabled,
                transport: "stdio".into(),
                url: None,
                headers: BTreeMap::new(),
            })
            .collect();
        Ok(McpConfig {
            servers,
            ..McpConfig::default()
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct UiConfig {
    pub color: bool,
    pub show_reasoning: bool,
    pub show_tool_args: bool,
    pub show_learning: bool,
    pub history_size: usize,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            color: true,
            show_reasoning: false,
            show_tool_args: true,
            show_learning: true,
            history_size: 500,
        }
    }
}

/// Media tools (`vision`, `generate_image`, `transcribe_audio`,
/// `speak_text`). All go to the active provider's OpenAI-compatible base
/// URL; model ids default to the OpenAI names and can be overridden per
/// call or here for gateways (OpenRouter, Nous Portal tool gateway, ...).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct MediaConfig {
    /// Vision/chat model for `vision`. `null` = the agent model.
    pub vision_model: Option<String>,
    pub image_model: String,
    pub transcription_model: String,
    pub tts_model: String,
    pub tts_voice: String,
    /// Hard cap for `vision` input files, in MiB.
    pub max_image_mb: u64,
    /// DevTools endpoint (`ws://...`) for the browser tool's CDP mode.
    /// `null` spawns a local headless Chromium instead.
    pub browser_cdp_url: Option<String>,
}

impl Default for MediaConfig {
    fn default() -> Self {
        Self {
            vision_model: None,
            image_model: "gpt-image-1".into(),
            transcription_model: "whisper-1".into(),
            tts_model: "tts-1".into(),
            tts_voice: "alloy".into(),
            max_image_mb: 10,
            browser_cdp_url: None,
        }
    }
}

/// One forum-topic → skill binding (`/topic` + `telegram_topic_skills`).
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct TopicSkill {
    pub chat_id: String,
    #[serde(default)]
    pub thread_id: Option<i64>,
    pub skill: String,
}

/// Messaging channels (`d-agent channels telegram|webhook`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ChannelsConfig {
    /// Env var holding the Telegram bot token.
    pub telegram_token_env: String,
    /// Chat ids allowed to drive the agent. Empty = anyone who can message
    /// the bot (only safe for a private bot; set allowlists in production).
    pub telegram_allowed_chats: Vec<String>,
    /// User ids allowed to drive the bot (DM pairing grants are added here
    /// at runtime and persisted in channels.json). Empty = anyone.
    pub telegram_allowed_users: Vec<String>,
    /// User ids with full slash-command access when tiering is configured.
    pub telegram_admin_users: Vec<String>,
    /// Non-admin slash commands when tiering is on; empty = safe defaults
    /// (start, help, commands, status, usage, whoami, version, ping, new,
    /// memory, skills, tools, compress, undo, retry, rollback).
    pub telegram_user_commands: Vec<String>,
    /// Parse mode for replies: auto (Markdown -> HTML), html, markdown
    /// (MarkdownV2-escaped plain), or none.
    pub telegram_parse_mode: String,
    /// Streaming transport: off (default), auto, draft, or edit.
    pub telegram_streaming: String,
    pub telegram_disable_link_previews: bool,
    pub telegram_reactions: bool,
    /// In groups, let @mentions of the bot from non-allowlisted users through.
    pub telegram_guest_mode: bool,
    /// off | first | all — reply quoting for chunked/long replies.
    pub telegram_reply_to_mode: String,
    pub telegram_rich_messages: bool,
    /// Max commands registered with setMyCommands (Telegram cap 100).
    pub telegram_max_commands: usize,
    /// Bot API base override (local Bot API server or test double).
    /// Empty = `D_AGENT_TELEGRAM_API` or the public API.
    pub telegram_api_base: String,
    /// Groups only answer when the bot is @mentioned or replied to.
    pub telegram_require_mention: bool,
    /// Ask the chat to approve dangerous tool calls and block the turn
    /// until `/approve` or `/deny` (default: deny silently).
    pub telegram_approvals: bool,
    /// Seconds an approval request waits before auto-denying.
    pub telegram_approval_timeout_secs: u64,
    /// Cached bot username (filled from getMe when empty).
    pub telegram_bot_username: String,
    /// Forum-topic bindings: messages in `chat_id`/`thread_id` preload `skill`.
    pub telegram_topic_skills: Vec<TopicSkill>,
    /// DM pairing for allowlisted bots: unauthorized DMs get a code an
    /// admin approves with /pair <code> (or the pairing CLI).
    pub telegram_pairing: bool,
    /// Webhook mode: public URL Telegram POSTs updates to. Requires a
    /// secret token from telegram_webhook_secret_env.
    pub telegram_webhook_url: String,
    pub telegram_webhook_port: u16,
    pub telegram_webhook_secret_env: String,
    /// Env var holding the Discord bot token (`d-agent channels discord`).
    pub discord_token_env: String,
    /// Discord user ids allowed to drive the bot. Empty = anyone in a
    /// channel the bot can see (set this in production).
    pub discord_allowed_users: Vec<String>,
    /// Env var holding the Slack app token (Socket Mode, `xapp-...`).
    pub slack_app_token_env: String,
    /// Env var holding the Slack bot token (`xoxb-...`, used for replies).
    pub slack_bot_token_env: String,
    /// Slack user ids allowed to drive the bot. Empty = anyone in channels
    /// the bot was mentioned/invited in.
    pub slack_allowed_users: Vec<String>,
    /// Env var holding the WhatsApp Cloud API access token.
    pub whatsapp_token_env: String,
    /// Env var holding the webhook verify token (Meta handshake).
    pub whatsapp_verify_token_env: String,
    /// Env var holding the Meta app secret for `X-Hub-Signature-256`
    /// verification. Empty/unset disables signature checks (dev only).
    pub whatsapp_app_secret_env: String,
    /// WhatsApp phone number id (the `phone_number_id` from Meta app config).
    pub whatsapp_phone_number_id: String,
    /// WhatsApp sender numbers allowed to drive the bot. Empty = anyone.
    pub whatsapp_allowed_users: Vec<String>,
    /// Email channel (`d-agent channels email`): IMAP poll + SMTP reply.
    pub email_imap_host: String,
    pub email_imap_port: u16,
    pub email_smtp_host: String,
    pub email_smtp_port: u16,
    /// From address for replies; empty = the login user.
    pub email_address: String,
    pub email_user_env: String,
    pub email_pass_env: String,
    /// Sender addresses allowed to drive the agent. Empty = anyone.
    pub email_allowed_senders: Vec<String>,
    /// Seconds between IMAP polls.
    pub email_poll_secs: u64,
}

impl Default for ChannelsConfig {
    fn default() -> Self {
        Self {
            telegram_token_env: "TELEGRAM_BOT_TOKEN".into(),
            telegram_allowed_chats: Vec::new(),
            telegram_allowed_users: Vec::new(),
            telegram_admin_users: Vec::new(),
            telegram_user_commands: Vec::new(),
            telegram_parse_mode: "auto".into(),
            telegram_streaming: "off".into(),
            telegram_disable_link_previews: false,
            telegram_reactions: false,
            telegram_guest_mode: false,
            telegram_reply_to_mode: "off".into(),
            telegram_rich_messages: false,
            telegram_max_commands: 60,
            telegram_api_base: String::new(),
            telegram_require_mention: false,
            telegram_approvals: false,
            telegram_approval_timeout_secs: 300,
            telegram_bot_username: String::new(),
            telegram_topic_skills: Vec::new(),
            telegram_pairing: false,
            telegram_webhook_url: String::new(),
            telegram_webhook_port: 8443,
            telegram_webhook_secret_env: "TELEGRAM_WEBHOOK_SECRET".into(),
            discord_token_env: "DISCORD_BOT_TOKEN".into(),
            discord_allowed_users: Vec::new(),
            slack_app_token_env: "SLACK_APP_TOKEN".into(),
            slack_bot_token_env: "SLACK_BOT_TOKEN".into(),
            slack_allowed_users: Vec::new(),
            whatsapp_token_env: "WHATSAPP_TOKEN".into(),
            whatsapp_verify_token_env: "WHATSAPP_VERIFY_TOKEN".into(),
            whatsapp_app_secret_env: "WHATSAPP_APP_SECRET".into(),
            whatsapp_phone_number_id: String::new(),
            whatsapp_allowed_users: Vec::new(),
            email_imap_host: String::new(),
            email_imap_port: 993,
            email_smtp_host: String::new(),
            email_smtp_port: 465,
            email_address: String::new(),
            email_user_env: "EMAIL_USER".into(),
            email_pass_env: "EMAIL_PASSWORD".into(),
            email_allowed_senders: Vec::new(),
            email_poll_secs: 30,
        }
    }
}

/// Local safety valves for spend. `0` disables a limit; checks run in the agent
/// loop, so they apply to every provider including local ones.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct LimitsConfig {
    /// Maximum prompt + completion tokens a single turn may consume.
    pub max_tokens_per_turn: u64,
    /// Maximum prompt + completion tokens the whole session may consume
    /// (previous turns included). `0` disables.
    pub max_tokens_per_session: u64,
    /// Estimated session cost ceiling in USD. Enforced only when
    /// `price_usd_per_mtok` is set (cost is otherwise unknowable locally).
    pub max_cost_usd_per_session: f64,
    /// Assumed blended price in USD per 1M tokens for cost estimates.
    pub price_usd_per_mtok: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Config {
    pub agent: AgentConfig,
    pub providers: BTreeMap<String, ProviderConfig>,
    pub memory: MemoryConfig,
    pub skills: SkillsConfig,
    pub learning: LearningConfig,
    pub security: SecurityConfig,
    pub limits: LimitsConfig,
    pub hooks: HooksConfig,
    pub mcp: McpConfig,
    pub ui: UiConfig,
    pub media: MediaConfig,
    pub channels: ChannelsConfig,
}

impl Config {
    pub fn defaults() -> Self {
        let mut providers = BTreeMap::new();
        providers.insert(
            "openai".into(),
            ProviderConfig {
                kind: ProviderKind::Openai,
                base_url: "https://api.openai.com/v1".into(),
                model: Some("gpt-4o-mini".into()),
                api_key_env: Some("OPENAI_API_KEY".into()),
                context_window: 128_000,
                ..Default::default()
            },
        );
        providers.insert(
            "openrouter".into(),
            ProviderConfig {
                kind: ProviderKind::Openai,
                base_url: "https://openrouter.ai/api/v1".into(),
                model: Some("anthropic/claude-sonnet-4.5".into()),
                api_key_env: Some("OPENROUTER_API_KEY".into()),
                context_window: 200_000,
                headers: BTreeMap::from([
                    (
                        "HTTP-Referer".to_string(),
                        "https://github.com/dikaofcx/d-agent".to_string(),
                    ),
                    ("X-Title".to_string(), "D Agent".to_string()),
                ]),
                ..Default::default()
            },
        );
        providers.insert(
            "anthropic".into(),
            ProviderConfig {
                kind: ProviderKind::Anthropic,
                base_url: "https://api.anthropic.com".into(),
                model: Some("claude-sonnet-4-5".into()),
                api_key_env: Some("ANTHROPIC_API_KEY".into()),
                context_window: 200_000,
                ..Default::default()
            },
        );
        providers.insert(
            "deepseek".into(),
            ProviderConfig {
                kind: ProviderKind::Openai,
                base_url: "https://api.deepseek.com/v1".into(),
                model: Some("deepseek-chat".into()),
                api_key_env: Some("DEEPSEEK_API_KEY".into()),
                context_window: 128_000,
                ..Default::default()
            },
        );
        providers.insert(
            "nous".into(),
            ProviderConfig {
                kind: ProviderKind::Openai,
                base_url: "https://inference-api.nousresearch.com/v1".into(),
                model: Some("Hermes-4-405B".into()),
                api_key_env: Some("NOUS_API_KEY".into()),
                context_window: 128_000,
                ..Default::default()
            },
        );
        providers.insert(
            "ollama".into(),
            ProviderConfig {
                kind: ProviderKind::Openai,
                base_url: "http://localhost:11434/v1".into(),
                model: Some("llama3.2".into()),
                api_key_env: None,
                context_window: 32_000,
                ..Default::default()
            },
        );
        providers.insert(
            "gemini".into(),
            ProviderConfig {
                kind: ProviderKind::Gemini,
                base_url: "https://generativelanguage.googleapis.com".into(),
                model: Some("gemini-2.5-flash".into()),
                api_key_env: Some("GEMINI_API_KEY".into()),
                context_window: 1_000_000,
                ..Default::default()
            },
        );
        providers.insert(
            "xai".into(),
            ProviderConfig {
                kind: ProviderKind::Openai,
                base_url: "https://api.x.ai/v1".into(),
                model: Some("grok-4".into()),
                api_key_env: Some("XAI_API_KEY".into()),
                context_window: 256_000,
                ..Default::default()
            },
        );
        providers.insert(
            "mistral".into(),
            ProviderConfig {
                kind: ProviderKind::Openai,
                base_url: "https://api.mistral.ai/v1".into(),
                model: Some("mistral-large-latest".into()),
                api_key_env: Some("MISTRAL_API_KEY".into()),
                context_window: 128_000,
                ..Default::default()
            },
        );
        providers.insert(
            "groq".into(),
            ProviderConfig {
                kind: ProviderKind::Openai,
                base_url: "https://api.groq.com/openai/v1".into(),
                model: Some("llama-3.3-70b-versatile".into()),
                api_key_env: Some("GROQ_API_KEY".into()),
                context_window: 128_000,
                ..Default::default()
            },
        );
        providers.insert(
            "together".into(),
            ProviderConfig {
                kind: ProviderKind::Openai,
                base_url: "https://api.together.xyz/v1".into(),
                model: Some("meta-llama/Llama-3.3-70B-Instruct-Turbo".into()),
                api_key_env: Some("TOGETHER_API_KEY".into()),
                context_window: 128_000,
                ..Default::default()
            },
        );
        providers.insert(
            "lmstudio".into(),
            ProviderConfig {
                kind: ProviderKind::Openai,
                base_url: "http://localhost:1234/v1".into(),
                model: Some("local-model".into()),
                api_key_env: None,
                context_window: 32_000,
                ..Default::default()
            },
        );
        Self {
            agent: AgentConfig::default(),
            providers,
            memory: MemoryConfig::default(),
            skills: SkillsConfig::default(),
            learning: LearningConfig::default(),
            security: SecurityConfig::default(),
            limits: LimitsConfig::default(),
            hooks: HooksConfig::default(),
            mcp: McpConfig::default(),
            ui: UiConfig::default(),
            media: MediaConfig::default(),
            channels: ChannelsConfig::default(),
        }
    }

    pub fn load(paths: &Paths) -> Result<Self> {
        let file = paths.config_file();
        let legacy = paths.legacy_config_file();
        let existed = file.exists() || legacy.exists();
        let mut cfg = if file.exists() {
            let raw = std::fs::read_to_string(&file)
                .with_context(|| format!("reading {}", file.display()))?;
            serde_json::from_str(&raw).with_context(|| format!("parsing {}", file.display()))?
        } else if legacy.exists() {
            let raw = std::fs::read_to_string(&legacy)
                .with_context(|| format!("reading {}", legacy.display()))?;
            let cfg: Self = toml::from_str(&raw)
                .with_context(|| format!("parsing legacy {}", legacy.display()))?;
            // Best-effort migration: the JSON file becomes canonical, the TOML
            // file is left untouched for the user to delete when ready.
            let json = serde_json::to_string_pretty(&cfg).context("serializing config")?;
            let _ = crate::util::atomic_write(&file, &json);
            cfg
        } else {
            Self::defaults()
        };

        // First run: follow whichever credential the environment already has.
        if !existed {
            if let Some((provider, model)) = detect_provider_from_env() {
                cfg.agent.provider = provider;
                cfg.agent.model = model;
            }
        }
        // New releases add provider presets; merge any that an existing
        // config predates (user-edited entries always win).
        for (name, preset) in Self::defaults().providers {
            cfg.providers.entry(name).or_insert(preset);
        }
        cfg.apply_env();
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn save(&self, paths: &Paths) -> Result<()> {
        let text = serde_json::to_string_pretty(self).context("serializing config")?;
        crate::util::atomic_write(&paths.config_file(), &text)
    }

    fn apply_env(&mut self) {
        if let Ok(v) = std::env::var("D_AGENT_PROVIDER") {
            if !v.trim().is_empty() {
                self.agent.provider = v;
            }
        }
        if let Ok(v) = std::env::var("D_AGENT_MODEL") {
            if !v.trim().is_empty() {
                self.agent.model = v;
            }
        }
        if let Ok(v) = std::env::var("D_AGENT_MAX_TURNS") {
            if let Ok(n) = v.parse() {
                self.agent.max_turns = n;
            }
        }
        if let Ok(v) = std::env::var("D_AGENT_MAX_TOKENS_PER_TURN") {
            if let Ok(n) = v.parse() {
                self.limits.max_tokens_per_turn = n;
            }
        }
        if let Ok(v) = std::env::var("D_AGENT_MAX_TOKENS_PER_SESSION") {
            if let Ok(n) = v.parse() {
                self.limits.max_tokens_per_session = n;
            }
        }
        if let Ok(v) = std::env::var("D_AGENT_MAX_COST_PER_SESSION") {
            if let Ok(n) = v.parse() {
                self.limits.max_cost_usd_per_session = n;
            }
        }
        if let Ok(v) = std::env::var("D_AGENT_PRICE_PER_MTOK") {
            if let Ok(n) = v.parse() {
                self.limits.price_usd_per_mtok = n;
            }
        }

        let kind = std::env::var("D_AGENT_PROVIDER_KIND")
            .or_else(|_| std::env::var("D_AGENT_API_KIND"))
            .ok()
            .and_then(|v| v.parse::<ProviderKind>().ok());
        let base_url = std::env::var("D_AGENT_BASE_URL")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());
        let api_key_env = std::env::var("D_AGENT_API_KEY_ENV")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());
        let context_window = std::env::var("D_AGENT_CONTEXT_WINDOW")
            .ok()
            .and_then(|v| v.parse::<usize>().ok());
        let auth = std::env::var("D_AGENT_AUTH")
            .ok()
            .and_then(|v| v.parse::<AuthStyle>().ok());
        let runtime_key = std::env::var("D_AGENT_API_KEY")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());

        let active = self.agent.provider.clone();
        if !self.providers.contains_key(&active) {
            if let Some(url) = base_url.clone() {
                self.providers.insert(
                    active.clone(),
                    ProviderConfig {
                        kind: kind.unwrap_or_default(),
                        base_url: url,
                        api_key_env: api_key_env.clone(),
                        context_window: context_window.unwrap_or(128_000),
                        auth: auth.unwrap_or_default(),
                        ..Default::default()
                    },
                );
            }
        }
        if let Some(p) = self.providers.get_mut(&active) {
            if let Some(url) = base_url {
                p.base_url = url;
            }
            if let Some(var) = api_key_env {
                p.api_key = None;
                p.api_key_env = Some(var);
            }
            if let Some(kind) = kind {
                p.kind = kind;
            }
            if let Some(window) = context_window {
                p.context_window = window;
            }
            if let Some(auth) = auth {
                p.auth = auth;
            }
            if let Some(key) = runtime_key {
                p.runtime_api_key = Some(key);
            }
        }

        if let Ok(v) = std::env::var("D_AGENT_LEARNING") {
            self.learning.enabled =
                matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on");
        }
        if let Ok(v) = std::env::var("D_AGENT_APPROVAL") {
            self.security.approval_mode = match v.to_ascii_lowercase().as_str() {
                "never" => ApprovalMode::Never,
                "all" => ApprovalMode::All,
                _ => ApprovalMode::Dangerous,
            };
        }
        if let Ok(v) = std::env::var("NO_COLOR") {
            if !v.is_empty() {
                self.ui.color = false;
            }
        }
    }

    pub fn validate(&self) -> Result<()> {
        match self
            .security
            .terminal_backend
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "local" | "" => {}
            "docker" => {
                if self.security.terminal_docker_image.trim().is_empty() {
                    bail!(
                        "security.terminal_docker_image must not be empty for the docker backend"
                    );
                }
            }
            "ssh" => {
                if self
                    .security
                    .terminal_ssh_target
                    .as_deref()
                    .map(str::trim)
                    .unwrap_or("")
                    .is_empty()
                {
                    bail!("security.terminal_ssh_target is required for the ssh backend");
                }
            }
            other => bail!("unknown terminal backend '{other}' (use local, docker or ssh)"),
        }
        match self
            .channels
            .telegram_parse_mode
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "auto" | "html" | "markdown" | "markdownv2" | "none" | "" => {}
            other => {
                bail!("channels.telegram_parse_mode '{other}' (use auto, html, markdown or none)")
            }
        }
        match self
            .channels
            .telegram_streaming
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "off" | "auto" | "draft" | "edit" | "" => {}
            other => bail!("channels.telegram_streaming '{other}' (use off, auto, draft or edit)"),
        }
        match self
            .channels
            .telegram_reply_to_mode
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "off" | "first" | "all" | "" => {}
            other => bail!("channels.telegram_reply_to_mode '{other}' (use off, first or all)"),
        }
        for binding in &self.channels.telegram_topic_skills {
            if binding.chat_id.trim().is_empty() || binding.skill.trim().is_empty() {
                bail!("channels.telegram_topic_skills entries need chat_id and skill");
            }
            if !binding
                .skill
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            {
                bail!(
                    "channels.telegram_topic_skills skill '{}' has invalid characters",
                    binding.skill
                );
            }
        }
        if !(5..=3600).contains(&self.channels.telegram_approval_timeout_secs) {
            bail!("channels.telegram_approval_timeout_secs must be 5-3600");
        }
        if !self.channels.telegram_webhook_url.trim().is_empty()
            && self.channels.telegram_webhook_secret_env.trim().is_empty()
        {
            bail!(
                "channels.telegram_webhook_secret_env must name an env var when a webhook URL is configured"
            );
        }
        if !self.hooks.valid() {
            bail!("hooks.timeout_secs must be 1-120 and each hook command at most 4096 chars");
        }
        if self.mcp.startup_timeout_secs == 0 || self.mcp.call_timeout_secs == 0 {
            bail!("mcp.startup_timeout_secs and mcp.call_timeout_secs must be at least 1");
        }
        let mut server_names = std::collections::BTreeSet::new();
        for server in &self.mcp.servers {
            if server.name.trim().is_empty() {
                bail!("mcp server names must not be empty");
            }
            if !server_names.insert(server.name.trim().to_string()) {
                bail!("duplicate mcp server name '{}'", server.name);
            }
            match server.transport.trim().to_ascii_lowercase().as_str() {
                "stdio" | "" => {
                    if server.command.trim().is_empty() {
                        bail!("mcp server '{}' has an empty command", server.name);
                    }
                }
                "http" | "sse" | "streamable-http" => {
                    if server
                        .url
                        .as_deref()
                        .map(str::trim)
                        .unwrap_or("")
                        .is_empty()
                    {
                        bail!(
                            "mcp server '{}': http transport requires a url",
                            server.name
                        );
                    }
                }
                other => bail!(
                    "mcp server '{}': unknown transport '{other}' (use stdio or http)",
                    server.name
                ),
            }
        }
        if self.agent.provider.trim().is_empty() {
            bail!("agent.provider must not be empty");
        }
        if !self.providers.contains_key(&self.agent.provider) {
            bail!(
                "unknown provider '{}' — add a provider with `d-agent provider add {}` or set \
                 D_AGENT_BASE_URL / --base-url",
                self.agent.provider,
                self.agent.provider
            );
        }
        for (name, provider) in &self.providers {
            if name.trim().is_empty() {
                bail!("provider names must not be empty");
            }
            if provider.base_url.trim().is_empty() {
                bail!("provider '{name}' has an empty base_url");
            }
            if provider.context_window < 1_024 {
                bail!("provider '{name}' context_window must be at least 1024");
            }
        }
        if self.agent.max_turns == 0 {
            bail!("agent.max_turns must be greater than 0");
        }
        if self.agent.max_turn_seconds > 86_400 {
            bail!("agent.max_turn_seconds must be at most 86400 (a day)");
        }
        if self.agent.provider_stall_seconds > 3_600 {
            bail!("agent.provider_stall_seconds must be at most 3600");
        }
        if self.limits.max_cost_usd_per_session < 0.0
            || !self.limits.max_cost_usd_per_session.is_finite()
        {
            bail!("limits.max_cost_usd_per_session must be a finite, non-negative number");
        }
        if self.limits.price_usd_per_mtok < 0.0 || !self.limits.price_usd_per_mtok.is_finite() {
            bail!("limits.price_usd_per_mtok must be a finite, non-negative number");
        }
        if self.agent.compress_at <= 0.0 || self.agent.compress_at >= 1.0 {
            bail!("agent.compress_at must be between 0 and 1");
        }
        if let Some(provider) = &self.agent.delegate_provider {
            if !self.providers.contains_key(provider) {
                bail!("agent.delegate_provider '{provider}' is not configured");
            }
            if self.agent.delegate_model.is_none() {
                bail!("agent.delegate_model is required when delegate_provider is set");
            }
        }
        for fb in &self.agent.fallbacks {
            if !self.providers.contains_key(&fb.provider) {
                bail!("fallback provider '{}' is not configured", fb.provider);
            }
        }
        if let Some(provider) = &self.learning.review_provider {
            if !self.providers.contains_key(provider) {
                bail!("learning.review_provider '{provider}' is not configured");
            }
            if self.learning.review_model.is_none() {
                bail!("learning.review_model is required when learning.review_provider is set");
            }
        }
        Ok(())
    }

    pub fn active_provider(&self) -> Result<&ProviderConfig> {
        self.providers
            .get(&self.agent.provider)
            .ok_or_else(|| anyhow!("provider '{}' is not configured", self.agent.provider))
    }

    pub fn model_ref(&self) -> ModelRef {
        ModelRef {
            provider: self.agent.provider.clone(),
            model: self.agent.model.clone(),
        }
    }

    pub fn context_window(&self) -> usize {
        self.active_provider()
            .map(|p| p.context_window)
            .unwrap_or(self.agent.context_window)
            .min(self.agent.context_window.max(8_000))
    }

    pub fn set_dotted(&mut self, key: &str, value: &str) -> Result<()> {
        let mut root = serde_json::to_value(&*self).context("serializing config")?;
        let parts: Vec<&str> = key.split('.').filter(|p| !p.is_empty()).collect();
        if parts.is_empty() {
            bail!("empty config key");
        }
        let (last, parents) = parts
            .split_last()
            .ok_or_else(|| anyhow!("empty config key"))?;
        let parsed = parse_json_scalar(value);
        let mut current = &mut root;
        for (idx, part) in parents.iter().enumerate() {
            let object = current
                .as_object_mut()
                .ok_or_else(|| anyhow!("'{}' is not an object", parents[..idx].join(".")))?;
            current = object
                .entry((*part).to_string())
                .or_insert_with(|| serde_json::Value::Object(Default::default()));
        }
        let object = current
            .as_object_mut()
            .ok_or_else(|| anyhow!("'{}' is not an object", parents.join(".")))?;
        object.insert((*last).to_string(), parsed);
        let updated: Config =
            serde_json::from_value(root).context("config value has the wrong type")?;
        updated.validate()?;
        *self = updated;
        Ok(())
    }

    pub fn get_dotted(&self, key: &str) -> Result<Option<String>> {
        let root = serde_json::to_value(self).context("serializing config")?;
        let mut current = &root;
        for part in key.split('.').filter(|p| !p.is_empty()) {
            match current {
                serde_json::Value::Object(object) => match object.get(part) {
                    Some(v) => current = v,
                    None => return Ok(None),
                },
                _ => return Ok(None),
            }
        }
        Ok(Some(match current {
            serde_json::Value::String(s) => s.clone(),
            other => other.to_string(),
        }))
    }
}

pub fn detect_provider_from_env() -> Option<(String, String)> {
    const CANDIDATES: &[(&str, &str, &str)] = &[
        ("OPENAI_API_KEY", "openai", "gpt-4o-mini"),
        ("ANTHROPIC_API_KEY", "anthropic", "claude-sonnet-4-5"),
        (
            "OPENROUTER_API_KEY",
            "openrouter",
            "anthropic/claude-sonnet-4.5",
        ),
        ("DEEPSEEK_API_KEY", "deepseek", "deepseek-chat"),
        ("NOUS_API_KEY", "nous", "Hermes-4-405B"),
        ("GEMINI_API_KEY", "gemini", "gemini-2.5-flash"),
        ("XAI_API_KEY", "xai", "grok-4"),
        ("MISTRAL_API_KEY", "mistral", "mistral-large-latest"),
        ("GROQ_API_KEY", "groq", "llama-3.3-70b-versatile"),
        (
            "TOGETHER_API_KEY",
            "together",
            "meta-llama/Llama-3.3-70B-Instruct-Turbo",
        ),
    ];
    for (env, provider, model) in CANDIDATES {
        if std::env::var(env)
            .map(|v| !v.trim().is_empty())
            .unwrap_or(false)
        {
            return Some((provider.to_string(), model.to_string()));
        }
    }
    None
}

fn parse_json_scalar(value: &str) -> serde_json::Value {
    let trimmed = value.trim();
    if trimmed.eq_ignore_ascii_case("true") {
        return serde_json::Value::Bool(true);
    }
    if trimmed.eq_ignore_ascii_case("false") {
        return serde_json::Value::Bool(false);
    }
    if trimmed == "null" {
        return serde_json::Value::Null;
    }
    if let Ok(v) = trimmed.parse::<i64>() {
        return serde_json::Value::Number(v.into());
    }
    if let Ok(v) = trimmed.parse::<f64>() {
        if let Some(number) = serde_json::Number::from_f64(v) {
            return serde_json::Value::Number(number);
        }
    }
    if (trimmed.starts_with('[') && trimmed.ends_with(']'))
        || (trimmed.starts_with('{') && trimmed.ends_with('}'))
    {
        if let Ok(json) = serde_json::from_str::<serde_json::Value>(trimmed) {
            return json;
        }
    }
    serde_json::Value::String(trimmed.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generous_defaults_for_long_agent_turns() {
        let cfg = Config::defaults();
        assert_eq!(cfg.agent.max_turn_seconds, 1_800);
        assert_eq!(cfg.agent.delegate_timeout_secs, 900);
        assert_eq!(cfg.agent.provider_stall_seconds, 180);
    }

    #[test]
    fn defaults_are_valid() {
        Config::defaults().validate().unwrap();
    }

    #[test]
    fn mcp_config_accepts_both_shapes() {
        let canonical: McpConfig = serde_json::from_str(
            r#"{"servers":[{"name":"fs","command":"npx","args":["-y","server"]}],"call_timeout_secs":30}"#,
        )
        .unwrap();
        assert_eq!(canonical.servers.len(), 1);
        assert_eq!(canonical.servers[0].name, "fs");
        assert_eq!(canonical.call_timeout_secs, 30);

        let legacy: McpConfig = serde_json::from_str(
            r#"{"filesystem":{"command":"npx","args":["server"],"enabled":false}}"#,
        )
        .unwrap();
        assert_eq!(legacy.servers.len(), 1);
        assert_eq!(legacy.servers[0].name, "filesystem");
        assert_eq!(legacy.servers[0].command, "npx");
        assert!(!legacy.servers[0].enabled);
        assert_eq!(
            legacy.startup_timeout_secs,
            McpConfig::default().startup_timeout_secs
        );
    }

    #[test]
    fn dotted_set_roundtrip() {
        let mut cfg = Config::defaults();
        cfg.set_dotted("agent.max_turns", "42").unwrap();
        assert_eq!(cfg.agent.max_turns, 42);
        cfg.set_dotted("memory.memory_char_limit", "5000").unwrap();
        assert_eq!(cfg.memory.memory_char_limit, 5000);
        cfg.set_dotted("learning.enabled", "false").unwrap();
        assert!(!cfg.learning.enabled);
        assert_eq!(cfg.get_dotted("agent.max_turns").unwrap().unwrap(), "42");
    }

    #[test]
    fn unknown_provider_rejected() {
        let mut cfg = Config::defaults();
        cfg.set_dotted("agent.provider", "nope").unwrap_err();
    }

    #[test]
    fn json_roundtrip_hides_runtime_key() {
        let mut cfg = Config::defaults();
        cfg.providers.get_mut("openai").unwrap().runtime_api_key = Some("sk-runtime-secret".into());
        let json = serde_json::to_string(&cfg).unwrap();
        assert!(!json.contains("sk-runtime-secret"));
        let parsed: Config = serde_json::from_str(&json).unwrap();
        parsed.validate().unwrap();
        assert!(parsed.providers["openai"].runtime_api_key.is_none());
        assert!(parsed.providers["anthropic"].model.is_some());
    }

    #[test]
    fn custom_provider_can_be_created_with_dotted_keys() {
        let mut cfg = Config::defaults();
        cfg.set_dotted("providers.gateway.kind", "anthropic")
            .unwrap();
        cfg.set_dotted("providers.gateway.base_url", "https://gw.example.com")
            .unwrap();
        cfg.set_dotted("providers.gateway.model", "claude-sonnet-4-5")
            .unwrap();
        cfg.set_dotted("providers.gateway.auth", "bearer").unwrap();
        assert_eq!(cfg.providers["gateway"].kind, ProviderKind::Anthropic);
        assert_eq!(cfg.providers["gateway"].auth, AuthStyle::Bearer);
        assert_eq!(cfg.providers["gateway"].auth_style(), AuthStyle::Bearer);
    }

    #[test]
    fn provider_and_auth_aliases_parse() {
        assert_eq!(
            "anthropic-compatible".parse::<ProviderKind>().unwrap(),
            ProviderKind::Anthropic
        );
        assert_eq!(
            "openai_compatible".parse::<ProviderKind>().unwrap(),
            ProviderKind::Openai
        );
        assert_eq!(
            "x-api-key".parse::<AuthStyle>().unwrap(),
            AuthStyle::XApiKey
        );
        assert!("bogus".parse::<AuthStyle>().is_err());
    }

    #[test]
    fn review_provider_requires_a_model() {
        let mut cfg = Config::defaults();
        cfg.learning.review_provider = Some("deepseek".into());
        assert!(cfg.validate().is_err());
        cfg.learning.review_model = Some("deepseek-chat".into());
        cfg.validate().unwrap();
        cfg.learning.review_provider = Some("missing".into());
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn hooks_validation_enforces_timeout_and_command_length() {
        let mut cfg = Config::defaults();
        cfg.validate().unwrap();
        cfg.hooks.timeout_secs = 0;
        assert!(cfg.validate().is_err());
        cfg.hooks.timeout_secs = 10;
        cfg.hooks.turn_end = vec!["x".repeat(4_097)];
        assert!(cfg.validate().is_err());
        cfg.hooks.turn_end = vec!["echo ok".into()];
        cfg.validate().unwrap();
        let json = serde_json::to_string(&cfg).unwrap();
        assert!(json.contains("\"timeout_secs\":10"));
    }

    #[test]
    fn legacy_toml_migrates_to_json_and_json_wins() {
        use crate::paths::Paths;
        use tempfile::TempDir;

        let home = TempDir::new().unwrap();
        let paths =
            Paths::discover(Some(home.path().to_path_buf()), Some("migrate".into())).unwrap();
        let legacy = r#"
[agent]
provider = "deepseek"
model = "deepseek-chat"
max_turns = 11

[providers.deepseek]
kind = "openai"
base_url = "https://api.deepseek.com/v1"
model = "deepseek-chat"
api_key_env = "DEEPSEEK_API_KEY"
"#;
        std::fs::write(paths.legacy_config_file(), legacy).unwrap();
        let loaded = Config::load(&paths).unwrap();
        assert_eq!(loaded.agent.provider, "deepseek");
        assert_eq!(loaded.agent.max_turns, 11);
        assert!(paths.config_file().exists());
        assert!(paths.legacy_config_file().exists());
        let raw = std::fs::read_to_string(paths.config_file()).unwrap();
        let json: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(json["agent"]["provider"], "deepseek");

        let mut newer: Config = serde_json::from_str(&raw).unwrap();
        newer.agent.max_turns = 77;
        newer.save(&paths).unwrap();
        let loaded = Config::load(&paths).unwrap();
        assert_eq!(loaded.agent.max_turns, 77);
    }

    #[test]
    fn provider_key_resolution_prefers_env_name() {
        let p = ProviderConfig {
            api_key: None,
            api_key_env: Some("D_AGENT_TEST_KEY_XYZ".into()),
            ..Default::default()
        };
        std::env::set_var("D_AGENT_TEST_KEY_XYZ", "secret");
        assert_eq!(p.resolved_api_key("openai").as_deref(), Some("secret"));
        std::env::remove_var("D_AGENT_TEST_KEY_XYZ");
    }
}
