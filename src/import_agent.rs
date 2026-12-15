//! Import settings, memory and skills from another agent harness
//! (OpenClaw, Claude Code, Codex, Cursor), mirroring Hermes'
//! `hermes import-agent` migration path.
//!
//! A dry run is the default: it prints a full plan (files found, where
//! each would land, which secret names were seen) without touching disk.
//! `--apply` copies files and appends memory entries; `--migrate-secrets`
//! additionally writes allowlisted API-key env vars found in the source
//! into the d-agent home `.env`. Nothing outside the allowlist and the
//! known source layouts is read or copied.

use crate::paths::Paths;
use anyhow::{anyhow, Context, Result};
use std::path::{Path, PathBuf};

/// Env var names that may be migrated with `--migrate-secrets`.
pub const SECRET_ALLOWLIST: &[&str] = &[
    "OPENROUTER_API_KEY",
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "DEEPSEEK_API_KEY",
    "NOUS_API_KEY",
    "GEMINI_API_KEY",
    "TELEGRAM_BOT_TOKEN",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ImportSource {
    #[default]
    Openclaw,
    ClaudeCode,
    Codex,
    Cursor,
}

impl ImportSource {
    pub fn parse(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().replace('_', "-").as_str() {
            "openclaw" => Ok(Self::Openclaw),
            "claude-code" | "claudecode" | "claude" => Ok(Self::ClaudeCode),
            "codex" => Ok(Self::Codex),
            "cursor" => Ok(Self::Cursor),
            other => Err(anyhow!(
                "unknown import source '{other}' (use openclaw, claude-code, codex or cursor)"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Openclaw => "openclaw",
            Self::ClaudeCode => "claude-code",
            Self::Codex => "codex",
            Self::Cursor => "cursor",
        }
    }

    pub fn default_dir(self) -> PathBuf {
        let home = crate::util::home_dir();
        match self {
            Self::Openclaw => home.join(".openclaw"),
            Self::ClaudeCode => home.join(".claude"),
            Self::Codex => home.join(".codex"),
            Self::Cursor => home.join(".cursor"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportKind {
    Soul,
    Memory,
    UserProfile,
    ProjectContext,
    SkillDir,
    Secrets,
}

#[derive(Debug, Clone)]
pub struct ImportItem {
    pub kind: ImportKind,
    pub source: PathBuf,
    pub detail: String,
}

#[derive(Debug, Default, Clone)]
pub struct ImportPlan {
    pub source: ImportSource,
    pub root: PathBuf,
    pub items: Vec<ImportItem>,
    /// Allowlisted secret names present in the source (values never shown
    /// in a plan; only migrated to the d-agent .env with --migrate-secrets).
    pub secret_names: Vec<String>,
}

fn existing(root: &Path, rel: &str) -> Option<PathBuf> {
    let path = root.join(rel);
    path.exists().then_some(path)
}

fn collect_skills(root: &Path, rel: &str) -> Vec<PathBuf> {
    let dir = root.join(rel);
    if !dir.is_dir() {
        return Vec::new();
    }
    let mut out = Vec::new();
    if dir.join("SKILL.md").exists() {
        out.push(dir);
        return out;
    }
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() && path.join("SKILL.md").exists() {
            out.push(path);
        }
    }
    out.sort();
    out
}

fn scan_secrets(root: &Path) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let mut candidates: Vec<PathBuf> = vec![root.join(".env")];
    if let Ok(entries) = std::fs::read_dir(root) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file()
                && matches!(
                    path.extension().and_then(|e| e.to_str()),
                    Some("json" | "env" | "toml")
                )
            {
                candidates.push(path);
            }
        }
    }
    for path in candidates {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        for name in SECRET_ALLOWLIST {
            if text.contains(name) && !found.iter().any(|f| f == name) {
                found.push((*name).to_string());
            }
        }
    }
    found.sort();
    found
}

/// Builds the import plan for a source root without touching disk.
pub fn plan(source: ImportSource, root: &Path) -> ImportPlan {
    let mut items: Vec<ImportItem> = Vec::new();
    let mut push = |kind: ImportKind, path: PathBuf, detail: &str| {
        items.push(ImportItem {
            kind,
            source: path,
            detail: detail.to_string(),
        });
    };
    match source {
        ImportSource::Openclaw => {
            if let Some(p) = existing(root, "SOUL.md") {
                push(ImportKind::Soul, p, "persona -> SOUL.md");
            }
            if let Some(p) = existing(root, "MEMORY.md") {
                push(
                    ImportKind::Memory,
                    p,
                    "memory -> memories/MEMORY.md (appended)",
                );
            }
            if let Some(p) = existing(root, "USER.md") {
                push(
                    ImportKind::UserProfile,
                    p,
                    "user profile -> memories/USER.md (appended)",
                );
            }
            if let Some(p) = existing(root, "AGENTS.md") {
                push(
                    ImportKind::ProjectContext,
                    p,
                    "project context -> .d-agent.md",
                );
            }
            for dir in collect_skills(root, "skills") {
                push(
                    ImportKind::SkillDir,
                    dir,
                    "skill -> skills/imports/openclaw/",
                );
            }
            for dir in collect_skills(root, "workspace/skills") {
                push(
                    ImportKind::SkillDir,
                    dir,
                    "skill -> skills/imports/openclaw/",
                );
            }
        }
        ImportSource::ClaudeCode => {
            if let Some(p) = existing(root, "CLAUDE.md") {
                push(
                    ImportKind::ProjectContext,
                    p,
                    "project context -> .d-agent.md",
                );
            }
            if let Some(p) = existing(root, "SOUL.md") {
                push(ImportKind::Soul, p, "persona -> SOUL.md");
            }
            for dir in collect_skills(root, "skills") {
                push(
                    ImportKind::SkillDir,
                    dir,
                    "skill -> skills/imports/claude-code/",
                );
            }
            // Claude Code stores per-project memory under projects/*/memory/.
            let projects = root.join("projects");
            if let Ok(entries) = std::fs::read_dir(&projects) {
                for entry in entries.flatten() {
                    let memory = entry.path().join("memory/MEMORY.md");
                    if memory.exists() {
                        push(
                            ImportKind::Memory,
                            memory,
                            "project memory -> memories/MEMORY.md (appended)",
                        );
                    }
                }
            }
        }
        ImportSource::Codex => {
            if let Some(p) = existing(root, "AGENTS.md") {
                push(
                    ImportKind::ProjectContext,
                    p,
                    "project context -> .d-agent.md",
                );
            }
            for dir in collect_skills(root, "skills") {
                push(ImportKind::SkillDir, dir, "skill -> skills/imports/codex/");
            }
        }
        ImportSource::Cursor => {
            let rules = root.join("rules");
            if let Ok(entries) = std::fs::read_dir(&rules) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.is_file() {
                        push(
                            ImportKind::ProjectContext,
                            path,
                            "cursor rule -> .d-agent.md (appended)",
                        );
                    }
                }
            }
            for dir in collect_skills(root, "skills") {
                push(ImportKind::SkillDir, dir, "skill -> skills/imports/cursor/");
            }
        }
    }
    let secret_names = scan_secrets(root);
    items.sort_by(|a, b| a.source.cmp(&b.source));
    ImportPlan {
        source,
        root: root.to_path_buf(),
        items,
        secret_names,
    }
}

fn copy_tree(src: &Path, dst: &Path) -> Result<usize> {
    let mut copied = 0usize;
    let mut stack = vec![(src.to_path_buf(), dst.to_path_buf())];
    while let Some((from, to)) = stack.pop() {
        std::fs::create_dir_all(&to).with_context(|| format!("creating {}", to.display()))?;
        for entry in std::fs::read_dir(&from)
            .with_context(|| format!("reading {}", from.display()))?
            .flatten()
        {
            let path = entry.path();
            let dest = to.join(entry.file_name());
            if path.is_dir() {
                if entry.file_name().to_string_lossy().starts_with('.') {
                    continue;
                }
                stack.push((path, dest));
            } else if path.is_file() && copied < 200 {
                std::fs::copy(&path, &dest)
                    .with_context(|| format!("copying {} -> {}", path.display(), dest.display()))?;
                copied += 1;
            }
        }
    }
    Ok(copied)
}

fn append_text(path: &Path, header: &str, content: &str) {
    let _ = std::fs::create_dir_all(path.parent().unwrap_or(Path::new(".")));
    let existing = std::fs::read_to_string(path).unwrap_or_default();
    if existing.contains(content.trim()) && !content.trim().is_empty() {
        return;
    }
    let block = format!("\n\n<!-- imported: {header} -->\n\n{}\n", content.trim());
    let _ = std::fs::write(path, format!("{existing}{block}"));
}

/// Executes a plan. `workspace_target` receives project-context files as
/// `.d-agent.md` when set, otherwise the current directory.
pub fn apply(
    plan: &ImportPlan,
    paths: &Paths,
    migrate_secrets: bool,
    workspace_target: Option<&Path>,
) -> Result<Vec<String>> {
    let mut notes: Vec<String> = Vec::new();
    let workspace = workspace_target
        .map(Path::to_path_buf)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    for item in &plan.items {
        match item.kind {
            ImportKind::Soul => {
                let content = std::fs::read_to_string(&item.source)
                    .with_context(|| format!("reading {}", item.source.display()))?;
                crate::util::atomic_write(&paths.soul_file(), content.trim())?;
                notes.push(format!("soul: {}", item.source.display()));
            }
            ImportKind::Memory => {
                let content = std::fs::read_to_string(&item.source)
                    .with_context(|| format!("reading {}", item.source.display()))?;
                append_text(
                    &paths.memory_file(),
                    &item.source.display().to_string(),
                    &content,
                );
                notes.push(format!("memory appended from {}", item.source.display()));
            }
            ImportKind::UserProfile => {
                let content = std::fs::read_to_string(&item.source)
                    .with_context(|| format!("reading {}", item.source.display()))?;
                append_text(
                    &paths.user_file(),
                    &item.source.display().to_string(),
                    &content,
                );
                notes.push(format!(
                    "user profile appended from {}",
                    item.source.display()
                ));
            }
            ImportKind::ProjectContext => {
                let content = std::fs::read_to_string(&item.source)
                    .with_context(|| format!("reading {}", item.source.display()))?;
                append_text(
                    &workspace.join(".d-agent.md"),
                    &item.source.display().to_string(),
                    &content,
                );
                notes.push(format!(
                    "project context appended to {}",
                    workspace.join(".d-agent.md").display()
                ));
            }
            ImportKind::SkillDir => {
                let name = item
                    .source
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("skill");
                let dest = paths
                    .skills_dir()
                    .join("imports")
                    .join(plan.source.as_str())
                    .join(name);
                let copied = copy_tree(&item.source, &dest)?;
                notes.push(format!(
                    "skill '{name}' -> {} ({copied} files)",
                    dest.display()
                ));
            }
            ImportKind::Secrets => {}
        }
    }
    if migrate_secrets {
        for name in &plan.secret_names {
            if let Some(value) = read_secret(&plan.root, name) {
                write_env_var(&paths.env_file(), name, &value);
                notes.push(format!(
                    "secret migrated: {name} -> {}",
                    paths.env_file().display()
                ));
            }
        }
    }
    Ok(notes)
}

fn read_secret(root: &Path, name: &str) -> Option<String> {
    // Only the source .env is parsed for values; JSON configs are reported
    // by name in the plan but never mined for values.
    let text = std::fs::read_to_string(root.join(".env")).ok()?;
    for line in text.lines() {
        let line = line.trim();
        if let Some((key, value)) = line.split_once('=') {
            if key.trim() == name {
                let value = value.trim().trim_matches('"').trim_matches('\'');
                if !value.is_empty() {
                    return Some(value.to_string());
                }
            }
        }
    }
    None
}

fn write_env_var(path: &Path, name: &str, value: &str) {
    let existing = std::fs::read_to_string(path).unwrap_or_default();
    for line in existing.lines() {
        if line.trim_start().starts_with(&format!("{name}=")) {
            return; // never overwrite an existing d-agent secret
        }
    }
    let _ = std::fs::write(path, format!("{existing}{name}={value}\n"));
}

/// Human-readable plan for `--dry-run` output and tests.
pub fn render_plan(plan: &ImportPlan) -> String {
    let mut out = format!(
        "import plan: {} from {}\n",
        plan.source.as_str(),
        plan.root.display()
    );
    if plan.items.is_empty() {
        out.push_str("  (nothing found)\n");
    }
    for item in &plan.items {
        out.push_str(&format!(
            "  {:?}: {}  [{}]\n",
            item.kind,
            item.source.display(),
            item.detail
        ));
    }
    if plan.secret_names.is_empty() {
        out.push_str("  secrets: none of the allowlisted names found\n");
    } else {
        out.push_str(&format!(
            "  secrets present (names only): {}\n",
            plan.secret_names.join(", ")
        ));
        out.push_str("  pass --migrate-secrets to copy allowlisted values from the source .env\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn plans_openclaw_layout_and_applies() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join(".openclaw");
        std::fs::create_dir_all(root.join("skills/demo")).unwrap();
        std::fs::write(root.join("SOUL.md"), "You are imported.").unwrap();
        std::fs::write(root.join("MEMORY.md"), "- likes tea").unwrap();
        std::fs::write(root.join("USER.md"), "- name: D").unwrap();
        std::fs::write(root.join("skills/demo/SKILL.md"), "# Demo\n").unwrap();
        std::fs::write(
            root.join(".env"),
            "OPENROUTER_API_KEY=sk-test\nOTHER=nope\n",
        )
        .unwrap();

        let plan = plan(ImportSource::Openclaw, &root);
        assert!(plan.items.iter().any(|i| i.kind == ImportKind::Soul));
        assert!(plan.items.iter().any(|i| i.kind == ImportKind::SkillDir));
        assert_eq!(plan.secret_names, vec!["OPENROUTER_API_KEY".to_string()]);

        let home = tmp.path().join("dagent-home");
        let paths = Paths::discover(Some(home), None).unwrap();
        let notes = apply(&plan, &paths, true, Some(tmp.path())).unwrap();
        assert!(notes.iter().any(|n| n.contains("skill 'demo'")));
        assert!(std::fs::read_to_string(paths.soul_file())
            .unwrap()
            .contains("imported"));
        assert!(std::fs::read_to_string(paths.memory_file())
            .unwrap()
            .contains("likes tea"));
        let env = std::fs::read_to_string(paths.env_file()).unwrap();
        assert!(env.contains("OPENROUTER_API_KEY=sk-test"));
        assert!(!env.contains("OTHER="));
    }

    #[test]
    fn unknown_source_is_rejected() {
        assert!(ImportSource::parse("nope").is_err());
        assert_eq!(
            ImportSource::parse("claude_code").unwrap(),
            ImportSource::ClaudeCode
        );
    }
}
