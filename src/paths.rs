use anyhow::{Context, Result};
use std::fs;
use std::path::{Path, PathBuf};

/// Every profile gets an isolated home: config, memory, skills, sessions, logs.
/// The default profile is `~/.d-agent`; named profiles live under
/// `~/.d-agent/profiles/<name>`.
#[derive(Debug, Clone)]
pub struct Paths {
    pub home: PathBuf,
    pub profile: String,
    pub root: PathBuf,
}

impl Paths {
    pub fn discover(
        home_override: Option<PathBuf>,
        profile_override: Option<String>,
    ) -> Result<Self> {
        let home = home_override
            .or_else(|| std::env::var_os("D_AGENT_HOME").map(PathBuf::from))
            .unwrap_or_else(|| crate::util::home_dir().join(".d-agent"));
        let profile = profile_override
            .or_else(|| std::env::var("D_AGENT_PROFILE").ok())
            .unwrap_or_else(|| "default".to_string());
        let root = if profile == "default" || profile.is_empty() {
            home.clone()
        } else {
            if !profile
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            {
                anyhow::bail!("profile names may only contain letters, digits, '-' and '_'");
            }
            home.join("profiles").join(&profile)
        };
        let paths = Self {
            home,
            profile: if profile.is_empty() {
                "default".into()
            } else {
                profile
            },
            root,
        };
        paths.ensure()?;
        paths.load_dotenv();
        Ok(paths)
    }

    pub fn ensure(&self) -> Result<()> {
        for dir in [
            &self.root,
            &self.memories_dir(),
            &self.skills_dir(),
            &self.logs_dir(),
            &self.pending_dir(),
            &self.cache_dir(),
            &self.personalities_dir(),
            &self.commands_dir(),
        ] {
            fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        Ok(())
    }

    /// Canonical JSON config. D Agent uses `dagent.json`; legacy
    /// `config.toml` files are still read and migrated.
    pub fn config_file(&self) -> PathBuf {
        self.root.join("dagent.json")
    }

    pub fn legacy_config_file(&self) -> PathBuf {
        self.root.join("config.toml")
    }

    pub fn env_file(&self) -> PathBuf {
        self.home.join(".env")
    }

    pub fn soul_file(&self) -> PathBuf {
        self.root.join("SOUL.md")
    }

    pub fn memories_dir(&self) -> PathBuf {
        self.root.join("memories")
    }

    pub fn memory_file(&self) -> PathBuf {
        self.memories_dir().join("MEMORY.md")
    }

    pub fn user_file(&self) -> PathBuf {
        self.memories_dir().join("USER.md")
    }

    pub fn skills_dir(&self) -> PathBuf {
        self.root.join("skills")
    }

    pub fn state_db(&self) -> PathBuf {
        self.root.join("state.db")
    }

    /// Scheduled prompt jobs (`d-agent cron`).
    pub fn cron_file(&self) -> PathBuf {
        self.root.join("cron.json")
    }

    /// Generated HTML reports.
    pub fn reports_dir(&self) -> PathBuf {
        self.root.join("reports")
    }

    pub fn logs_dir(&self) -> PathBuf {
        self.root.join("logs")
    }

    pub fn pending_dir(&self) -> PathBuf {
        self.root.join("pending")
    }

    pub fn cache_dir(&self) -> PathBuf {
        self.root.join("cache")
    }

    pub fn history_file(&self) -> PathBuf {
        self.root.join("history.txt")
    }

    pub fn journal_file(&self) -> PathBuf {
        self.root.join("journey.jsonl")
    }

    pub fn bundled_manifest(&self) -> PathBuf {
        self.skills_dir().join(".bundled_manifest.json")
    }

    pub fn skill_archive_dir(&self) -> PathBuf {
        self.skills_dir().join(".archive")
    }

    /// User-defined slash commands (`<name>.md` prompt templates).
    pub fn commands_dir(&self) -> PathBuf {
        self.root.join("commands")
    }

    /// Named personalities (`<name>.md` files, selected via
    /// `agent.personality` or `/personality`).
    pub fn personalities_dir(&self) -> PathBuf {
        self.root.join("personalities")
    }

    pub fn personality_file(&self, name: &str) -> Result<PathBuf> {
        let name = name.trim();
        if name.is_empty()
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            anyhow::bail!("personality names may only contain letters, digits, '-' and '_'");
        }
        Ok(self.personalities_dir().join(format!("{name}.md")))
    }

    /// Append-only approval audit trail (`security.approval_audit`).
    pub fn approval_log(&self) -> PathBuf {
        self.logs_dir().join("approvals.jsonl")
    }

    /// Channel state (Telegram update offsets, chat -> session map).
    pub fn channels_file(&self) -> PathBuf {
        self.root.join("channels.json")
    }

    /// Telegram sticker descriptions keyed by `file_unique_id`.
    pub fn sticker_cache_file(&self) -> PathBuf {
        self.root.join("sticker_cache.json")
    }

    /// Runtime state of a running gateway (`gateway_state.json`).
    pub fn gateway_state_file(&self) -> PathBuf {
        self.root.join("gateway_state.json")
    }

    /// Renders the profile root with `~` for human-facing output.
    pub fn display_root(&self) -> String {
        let home = crate::util::home_dir();
        if let Ok(rest) = self.root.strip_prefix(&home) {
            format!("~/{}", rest.display())
        } else {
            self.root.display().to_string()
        }
    }

    pub fn load_dotenv(&self) {
        for file in [self.env_file(), self.root.join(".env")] {
            let Ok(text) = fs::read_to_string(&file) else {
                continue;
            };
            for line in text.lines() {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                let Some((key, value)) = line.split_once('=') else {
                    continue;
                };
                let key = key.trim();
                if key.is_empty() || std::env::var_os(key).is_some() {
                    continue;
                }
                let mut value = value.trim().to_string();
                if value.len() >= 2
                    && ((value.starts_with('"') && value.ends_with('"'))
                        || (value.starts_with('\'') && value.ends_with('\'')))
                {
                    value = value[1..value.len() - 1].to_string();
                }
                std::env::set_var(key, value);
            }
        }
    }
}

/// Nearest ancestor containing `.git` (worktrees and submodules count). Used for
/// project skills and the workspace snapshot.
pub fn find_project_root(start: &Path) -> Option<PathBuf> {
    let mut current = start.canonicalize().unwrap_or_else(|_| start.to_path_buf());
    loop {
        if current.join(".git").exists() {
            return Some(current);
        }
        if !current.pop() {
            return None;
        }
    }
}

pub fn is_git_repo(dir: &Path) -> bool {
    find_project_root(dir).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn profile_paths_are_isolated() {
        let tmp = TempDir::new().unwrap();
        let paths = Paths::discover(Some(tmp.path().to_path_buf()), Some("work".into())).unwrap();
        assert_eq!(paths.root, tmp.path().join("profiles/work"));
        assert!(paths.memory_file().starts_with(&paths.root));
        assert!(paths.skills_dir().exists());
    }

    #[test]
    fn dotenv_loads_without_overwriting() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join(".env"), "D_AGENT_DOTENV_TEST=hello\n").unwrap();
        std::env::remove_var("D_AGENT_DOTENV_TEST");
        let _ = Paths::discover(Some(tmp.path().to_path_buf()), None).unwrap();
        assert_eq!(std::env::var("D_AGENT_DOTENV_TEST").unwrap(), "hello");
        std::env::remove_var("D_AGENT_DOTENV_TEST");
    }
}
