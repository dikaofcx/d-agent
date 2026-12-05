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
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ProviderConfig {
    pub kind: ProviderKind,
    pub base_url: String,
    /// Prefer `api_key_env`; a literal key is accepted for local-only setups.
    pub api_key: Option<String>,
    pub api_key_env: Option<String>,
    pub context_window: usize,
    pub headers: BTreeMap<String, String>,
}

impl Default for ProviderConfig {
    fn default() -> Self {
        Self {
            kind: ProviderKind::Openai,
            base_url: "https://api.openai.com/v1".into(),
            api_key: None,
            api_key_env: Some("OPENAI_API_KEY".into()),
            context_window: 128_000,
            headers: BTreeMap::new(),
        }
    }
}

impl ProviderConfig {
    pub fn resolved_api_key(&self, provider_name: &str) -> Option<String> {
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
        url.contains("localhost") || url.contains("127.0.0.1") || url.contains("0.0.0.0")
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
    pub max_tokens: u32,
    pub temperature: Option<f32>,
    pub context_window: usize,
    pub compress_at: f64,
    pub protect_last_n: usize,
    pub platform: String,
    /// Optional operator system-message, appended to the stable prompt tier.
    pub system_message: Option<String>,
    /// Empty = every toolset enabled. Otherwise only these toolsets load.
    pub toolsets: Vec<String>,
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
            max_tokens: 4096,
            temperature: Some(0.3),
            context_window: 128_000,
            compress_at: 0.75,
            protect_last_n: 12,
            platform: "cli".into(),
            system_message: None,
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
}

impl Default for SecurityConfig {
    fn default() -> Self {
        Self {
            approval_mode: ApprovalMode::Dangerous,
            terminal_timeout_secs: 120,
            max_tool_output_chars: 30_000,
            web_timeout_secs: 30,
            redact_secrets_in_logs: true,
        }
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

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Config {
    pub agent: AgentConfig,
    pub providers: BTreeMap<String, ProviderConfig>,
    pub memory: MemoryConfig,
    pub skills: SkillsConfig,
    pub learning: LearningConfig,
    pub security: SecurityConfig,
    pub ui: UiConfig,
}

impl Config {
    pub fn defaults() -> Self {
        let mut providers = BTreeMap::new();
        providers.insert(
            "openai".into(),
            ProviderConfig {
                kind: ProviderKind::Openai,
                base_url: "https://api.openai.com/v1".into(),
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
                api_key_env: Some("OPENROUTER_API_KEY".into()),
                context_window: 200_000,
                headers: BTreeMap::from([
                    (
                        "HTTP-Referer".to_string(),
                        "https://github.com/d-agent/d-agent".to_string(),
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
                api_key_env: None,
                context_window: 32_000,
                ..Default::default()
            },
        );
        providers.insert(
            "lmstudio".into(),
            ProviderConfig {
                kind: ProviderKind::Openai,
                base_url: "http://localhost:1234/v1".into(),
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
            ui: UiConfig::default(),
        }
    }

    pub fn load(paths: &Paths) -> Result<Self> {
        let file = paths.config_file();
        let existed = file.exists();
        let mut cfg = if existed {
            let raw = std::fs::read_to_string(&file)
                .with_context(|| format!("reading {}", file.display()))?;
            toml::from_str(&raw).with_context(|| format!("parsing {}", file.display()))?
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
        cfg.apply_env();
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn save(&self, paths: &Paths) -> Result<()> {
        let text = toml::to_string_pretty(self).context("serializing config")?;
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
        if let Ok(v) = std::env::var("D_AGENT_BASE_URL") {
            if let Some(p) = self.providers.get_mut(&self.agent.provider) {
                p.base_url = v;
            }
        }
        if let Ok(v) = std::env::var("D_AGENT_API_KEY") {
            if let Some(p) = self.providers.get_mut(&self.agent.provider) {
                p.api_key = Some(v);
                p.api_key_env = None;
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
        if self.agent.provider.trim().is_empty() {
            bail!("agent.provider must not be empty");
        }
        if !self.providers.contains_key(&self.agent.provider) {
            bail!(
                "unknown provider '{}' — add a [providers.{}] table or pick another provider",
                self.agent.provider,
                self.agent.provider
            );
        }
        if self.agent.max_turns == 0 {
            bail!("agent.max_turns must be greater than 0");
        }
        if self.agent.compress_at <= 0.0 || self.agent.compress_at >= 1.0 {
            bail!("agent.compress_at must be between 0 and 1");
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
        let mut root = toml::Value::try_from(&*self).context("serializing config")?;
        let parts: Vec<&str> = key.split('.').filter(|p| !p.is_empty()).collect();
        if parts.is_empty() {
            bail!("empty config key");
        }
        let (last, parents) = parts
            .split_last()
            .ok_or_else(|| anyhow!("empty config key"))?;
        let parsed = parse_toml_scalar(value);
        let mut current = &mut root;
        for (idx, part) in parents.iter().enumerate() {
            let table = current
                .as_table_mut()
                .ok_or_else(|| anyhow!("'{}' is not a table", parents[..idx].join(".")))?;
            current = table
                .entry((*part).to_string())
                .or_insert_with(|| toml::Value::Table(Default::default()));
        }
        let table = current
            .as_table_mut()
            .ok_or_else(|| anyhow!("'{}' is not a table", parents.join(".")))?;
        table.insert((*last).to_string(), parsed);
        let updated: Config = root.try_into().context("config value has the wrong type")?;
        updated.validate()?;
        *self = updated;
        Ok(())
    }

    pub fn get_dotted(&self, key: &str) -> Result<Option<String>> {
        let root = toml::Value::try_from(self).context("serializing config")?;
        let mut current = &root;
        for part in key.split('.').filter(|p| !p.is_empty()) {
            match current {
                toml::Value::Table(table) => match table.get(part) {
                    Some(v) => current = v,
                    None => return Ok(None),
                },
                _ => return Ok(None),
            }
        }
        Ok(Some(match current {
            toml::Value::String(s) => s.clone(),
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

fn parse_toml_scalar(value: &str) -> toml::Value {
    let trimmed = value.trim();
    if let Ok(v) = trimmed.parse::<bool>() {
        return toml::Value::Boolean(v);
    }
    if let Ok(v) = trimmed.parse::<i64>() {
        return toml::Value::Integer(v);
    }
    if let Ok(v) = trimmed.parse::<f64>() {
        return toml::Value::Float(v);
    }
    if (trimmed.starts_with('[') && trimmed.ends_with(']'))
        || (trimmed.starts_with('{') && trimmed.ends_with('}'))
    {
        if let Ok(json) = serde_json::from_str::<serde_json::Value>(trimmed) {
            if let Ok(toml_value) = toml::Value::try_from(json) {
                return toml_value;
            }
        }
    }
    if trimmed == "null" {
        return toml::Value::String(String::new());
    }
    toml::Value::String(trimmed.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_valid() {
        Config::defaults().validate().unwrap();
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
