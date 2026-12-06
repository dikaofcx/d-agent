//! Progressive-disclosure skills, compatible with the agentskills.io layout.
//!
//! Level 0: a compact index in the system prompt (name + description).
//! Level 1: `skill_view(name)` loads the full SKILL.md.
//! Level 2: `skill_view(name, path)` loads one reference file on demand.
//!
//! Skills are the agent's procedural memory. The learning review creates and
//! patches them from experience so the next session starts with a better
//! workflow instead of rediscovering it.

use crate::config::SkillsConfig;
use crate::paths::{find_project_root, Paths};
use crate::session::SkillStat;
use crate::util::{atomic_write, new_id, sanitize_slug, scan_untrusted_content, truncate_chars};
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;
use walkdir::WalkDir;

const SUPPORT_DIRS: &[&str] = &["references", "templates", "scripts", "assets", "examples"];

pub const BUNDLED_SKILLS: &[(&str, &str)] = &[
    (
        "d-agent-help",
        include_str!("../assets/skills/d-agent-help/SKILL.md"),
    ),
    (
        "systematic-debugging",
        include_str!("../assets/skills/systematic-debugging/SKILL.md"),
    ),
    (
        "skill-authoring",
        include_str!("../assets/skills/skill-authoring/SKILL.md"),
    ),
    (
        "test-driven-development",
        include_str!("../assets/skills/test-driven-development/SKILL.md"),
    ),
    (
        "git-workflow",
        include_str!("../assets/skills/git-workflow/SKILL.md"),
    ),
    (
        "web-research",
        include_str!("../assets/skills/web-research/SKILL.md"),
    ),
    (
        "cross-platform-cli",
        include_str!("../assets/skills/cross-platform-cli/SKILL.md"),
    ),
    (
        "performance-profiling",
        include_str!("../assets/skills/performance-profiling/SKILL.md"),
    ),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SkillSource {
    Project,
    Local,
    CreateDir,
    External,
}

impl SkillSource {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::Local => "local",
            Self::CreateDir => "create_dir",
            Self::External => "external",
        }
    }
}

#[derive(Debug, Clone)]
pub struct SkillMeta {
    pub name: String,
    pub description: String,
    pub category: String,
    pub version: String,
    pub path: PathBuf,
    pub skill_dir: PathBuf,
    pub source: SkillSource,
    pub platforms: Vec<String>,
    pub tags: Vec<String>,
    pub modified: Option<SystemTime>,
}

impl SkillMeta {
    pub fn relative_path(&self, root: &Path) -> String {
        self.skill_dir
            .strip_prefix(root)
            .unwrap_or(&self.skill_dir)
            .display()
            .to_string()
    }
}

#[derive(Debug, Clone)]
pub struct SkillView {
    pub meta: SkillMeta,
    pub content: String,
    pub files: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SkillChange {
    pub kind: String,
    pub name: String,
    pub summary: String,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ManageOutcome {
    pub success: bool,
    pub messages: Vec<String>,
    pub changes: Vec<SkillChange>,
    pub warnings: Vec<String>,
}

impl ManageOutcome {
    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).unwrap_or_else(|_| "{\"success\":false}".into())
    }
}

#[derive(Debug, Default)]
struct RawOp {
    action: String,
    name: String,
    content: Option<String>,
    category: Option<String>,
    old_string: Option<String>,
    new_string: Option<String>,
    replace_all: bool,
    file_path: Option<String>,
    file_content: Option<String>,
}

impl RawOp {
    fn from_value(value: &Value) -> Result<Self> {
        let obj = value
            .as_object()
            .ok_or_else(|| anyhow!("each operation must be a JSON object"))?;
        let get = |key: &str| obj.get(key).and_then(Value::as_str).map(str::to_string);
        Ok(Self {
            action: get("action").unwrap_or_default(),
            name: get("name").unwrap_or_default(),
            content: get("content"),
            category: get("category"),
            old_string: get("old_string"),
            new_string: get("new_string"),
            replace_all: obj
                .get("replace_all")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            file_path: get("file_path"),
            file_content: get("file_content"),
        })
    }
}

pub struct SkillsStore {
    pub paths: Paths,
    pub cfg: SkillsConfig,
}

impl SkillsStore {
    pub fn new(paths: Paths, cfg: SkillsConfig) -> Self {
        Self { paths, cfg }
    }

    /// Seeds bundled skills on first run. Existing files are never overwritten,
    /// so user edits and agent-created versions always win.
    pub fn seed_bundled(&self) -> Result<()> {
        if !self.cfg.auto_seed {
            return Ok(());
        }
        fs::create_dir_all(self.paths.skills_dir())?;
        let manifest_path = self.paths.bundled_manifest();
        let mut seeded: BTreeMap<String, String> = fs::read_to_string(&manifest_path)
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default();
        for (name, content) in BUNDLED_SKILLS {
            let dir = self.paths.skills_dir().join(name);
            if !dir.join("SKILL.md").exists() {
                fs::create_dir_all(&dir)?;
                atomic_write(&dir.join("SKILL.md"), content)?;
            }
            seeded.insert((*name).to_string(), crate::VERSION.to_string());
        }
        atomic_write(
            &manifest_path,
            &serde_json::to_string_pretty(&seeded).unwrap_or_else(|_| "{}".into()),
        )?;
        Ok(())
    }

    pub fn roots(&self, cwd: &Path) -> Vec<(PathBuf, SkillSource)> {
        let mut roots = Vec::new();
        if self.cfg.project_discovery {
            if let Some(project) = find_project_root(cwd) {
                roots.push((project.join(".d-agent/skills"), SkillSource::Project));
                roots.push((project.join(".agents/skills"), SkillSource::Project));
            }
        }
        roots.push((self.paths.skills_dir(), SkillSource::Local));
        if let Some(create_dir) = &self.cfg.create_dir {
            roots.push((create_dir.clone(), SkillSource::CreateDir));
        }
        for dir in &self.cfg.external_dirs {
            let expanded = expand_path(dir);
            roots.push((expanded, SkillSource::External));
        }
        roots
    }

    pub fn list(&self, cwd: &Path) -> Vec<SkillMeta> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for (root, source) in self.roots(cwd) {
            if !root.exists() {
                continue;
            }
            for entry in WalkDir::new(&root)
                .max_depth(8)
                .follow_links(true)
                .into_iter()
                .filter_entry(|e| !is_ignored_dir(e.path(), &root))
                .filter_map(Result::ok)
            {
                if !entry.file_type().is_file() || entry.file_name() != "SKILL.md" {
                    continue;
                }
                let Some(skill_dir) = entry.path().parent() else {
                    continue;
                };
                let Some(meta) = parse_skill(skill_dir, &root, source) else {
                    continue;
                };
                if !seen.insert(meta.name.clone()) {
                    continue;
                }
                out.push(meta);
            }
        }
        out
    }

    pub fn resolve(&self, name: &str, cwd: &Path) -> Result<SkillMeta> {
        let skills = self.list(cwd);
        let direct: Vec<&SkillMeta> = skills.iter().filter(|s| s.name == name).collect();
        if direct.len() == 1 {
            return Ok(direct[0].clone());
        }
        if direct.len() > 1 {
            bail!(
                "ambiguous skill name '{name}': {}",
                direct
                    .iter()
                    .map(|s| s.skill_dir.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        let normalized = name.trim_matches('/');
        let by_path: Vec<&SkillMeta> = skills
            .iter()
            .filter(|s| {
                let rel = s
                    .skill_dir
                    .strip_prefix(self.paths.skills_dir())
                    .unwrap_or(&s.skill_dir)
                    .to_string_lossy()
                    .replace('\\', "/");
                rel == normalized || rel.ends_with(&format!("/{normalized}"))
            })
            .collect();
        match by_path.len() {
            1 => Ok(by_path[0].clone()),
            0 => bail!("skill '{name}' not found. Use skills_list to see installed skills."),
            _ => bail!("ambiguous skill path '{name}'; use a full relative path"),
        }
    }

    pub fn view(&self, name: &str, file_path: Option<&str>, cwd: &Path) -> Result<SkillView> {
        let meta = self.resolve(name, cwd)?;
        let content = if let Some(rel) = file_path {
            let rel = validate_relative_support_path(rel)?;
            let path = meta.skill_dir.join(&rel);
            if !path.exists() {
                bail!(
                    "support file '{}' does not exist in skill '{}'",
                    rel.display(),
                    meta.name
                );
            }
            let raw =
                fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
            truncate_chars(&raw, 120_000)
        } else {
            let path = meta.skill_dir.join("SKILL.md");
            let raw =
                fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
            raw
        };
        let files = list_support_files(&meta.skill_dir);
        Ok(SkillView {
            meta,
            content,
            files,
        })
    }

    pub fn render_index(&self, cwd: &Path, usage: &HashMap<String, SkillStat>) -> String {
        let skills = self.list(cwd);
        if skills.is_empty() {
            return String::new();
        }
        let mut grouped: BTreeMap<String, Vec<&SkillMeta>> = BTreeMap::new();
        for skill in &skills {
            grouped
                .entry(skill.category.clone())
                .or_default()
                .push(skill);
        }
        let mut out = String::new();
        out.push_str("## Skills (mandatory)\n");
        out.push_str(
            "Before replying, scan the skills below. If one clearly matches your task, load it \
             with skill_view(name) and follow its instructions. The user can also invoke a skill \
             directly with /<skill-name>.\n\n<available_skills>\n",
        );
        for (category, mut items) in grouped {
            items.sort_by(|a, b| {
                let sa = usage.get(&a.name).map(SkillStat::score).unwrap_or(0.5);
                let sb = usage.get(&b.name).map(SkillStat::score).unwrap_or(0.5);
                sb.partial_cmp(&sa)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| a.name.cmp(&b.name))
            });
            out.push_str(&format!("  {category}:\n"));
            for skill in items {
                let desc = truncate_chars(&skill.description, self.cfg.index_desc_limit.max(20))
                    .replace('\n', " ");
                let source_tag = if skill.source == SkillSource::Project {
                    " [project]"
                } else {
                    ""
                };
                out.push_str(&format!("    - {}: {}{}\n", skill.name, desc, source_tag));
            }
        }
        out.push_str("</available_skills>\n");
        out.push_str(
            "\nWhen a skill is stale or wrong after you use it, patch it in place with skill_manage \
             instead of working around it. When you discover a non-trivial workflow that has no \
             skill, create a class-level skill — not a one-off task log.",
        );
        out
    }

    pub fn skills_summary(&self, cwd: &Path, usage: &HashMap<String, SkillStat>) -> String {
        let skills = self.list(cwd);
        if skills.is_empty() {
            return "No skills installed.".into();
        }
        let mut out = String::new();
        for skill in skills {
            let stat = usage.get(&skill.name);
            let uses = stat.map(|s| s.uses).unwrap_or(0);
            let successes = stat.map(|s| s.successes).unwrap_or(0);
            let failures = stat.map(|s| s.failures).unwrap_or(0);
            out.push_str(&format!(
                "{:<32} {:<22} uses={:<3} ok={:<3} fail={:<3} {}\n",
                skill.name, skill.category, uses, successes, failures, skill.description
            ));
        }
        out
    }

    pub fn manage(
        &self,
        operations: &Value,
        viewed: &mut HashSet<String>,
        cwd: &Path,
        autonomous: bool,
    ) -> ManageOutcome {
        let mut outcome = ManageOutcome {
            success: true,
            ..Default::default()
        };
        let ops = match operations.as_array() {
            Some(ops) => ops,
            None => {
                outcome.success = false;
                outcome
                    .messages
                    .push("operations must be an array (a single change is a list of one)".into());
                return outcome;
            }
        };
        if ops.is_empty() {
            outcome.success = false;
            outcome.messages.push("operations must not be empty".into());
            return outcome;
        }
        for (idx, value) in ops.iter().enumerate() {
            let op = match RawOp::from_value(value) {
                Ok(op) => op,
                Err(err) => {
                    outcome.success = false;
                    outcome.messages.push(format!("op {}: {err:#}", idx + 1));
                    return outcome;
                }
            };
            if let Err(err) = self.apply_op(&op, viewed, cwd, autonomous, &mut outcome) {
                outcome.success = false;
                outcome
                    .messages
                    .push(format!("op {} ({}) failed: {err:#}", idx + 1, op.action));
                return outcome;
            }
        }
        if outcome.messages.is_empty() {
            outcome.messages.push("Applied skill operations.".into());
        }
        outcome
    }

    fn apply_op(
        &self,
        op: &RawOp,
        viewed: &mut HashSet<String>,
        cwd: &Path,
        autonomous: bool,
        outcome: &mut ManageOutcome,
    ) -> Result<()> {
        let name = op.name.trim();
        if name.is_empty() {
            bail!("name is required");
        }
        match op.action.trim().to_ascii_lowercase().as_str() {
            "create" => self.create_skill(op, name, viewed, cwd, outcome),
            "patch" | "edit" => self.patch_skill(op, name, viewed, cwd, autonomous, outcome),
            "write_file" => self.write_support_file(op, name, viewed, cwd, autonomous, outcome),
            "remove_file" => self.remove_support_file(op, name, viewed, cwd, autonomous, outcome),
            "delete" => self.delete_skill(name, cwd, autonomous, outcome),
            other => bail!("unknown action '{other}'"),
        }
    }

    fn create_skill(
        &self,
        op: &RawOp,
        name: &str,
        viewed: &mut HashSet<String>,
        cwd: &Path,
        outcome: &mut ManageOutcome,
    ) -> Result<()> {
        let slug = sanitize_slug(name);
        if slug.is_empty() || slug != name.to_ascii_lowercase() {
            bail!("skill names must be lowercase letters, digits, '-' or '_' (max 64 chars)");
        }
        if self.resolve(name, cwd).is_ok() {
            bail!("skill '{name}' already exists — patch it instead");
        }
        let content = op
            .content
            .as_deref()
            .ok_or_else(|| anyhow!("content (full SKILL.md) is required for create"))?;
        let (parsed_name, description) = parse_frontmatter_required(content)?;
        if parsed_name != name {
            bail!("frontmatter name '{parsed_name}' does not match operation name '{name}'");
        }
        if self.cfg.guard_agent_created {
            if let Some(reason) = scan_untrusted_content(content) {
                bail!("skill content {reason}");
            }
        }
        let category = op
            .category
            .as_deref()
            .map(sanitize_slug)
            .filter(|c| !c.is_empty());
        let base = self
            .cfg
            .create_dir
            .as_ref()
            .map(|p| expand_path(p))
            .unwrap_or_else(|| self.paths.skills_dir());
        let dir = match category {
            Some(cat) => base.join(cat).join(&slug),
            None => base.join(&slug),
        };
        if dir.join("SKILL.md").exists() {
            bail!("directory {} already contains a SKILL.md", dir.display());
        }
        fs::create_dir_all(&dir)?;
        atomic_write(&dir.join("SKILL.md"), content)?;
        viewed.insert(name.to_string());
        outcome.changes.push(SkillChange {
            kind: "create".into(),
            name: name.into(),
            summary: format!(
                "created {}/SKILL.md — {}",
                dir.display(),
                truncate_chars(&description, 80)
            ),
        });
        outcome
            .messages
            .push(format!("Created skill '{name}' at {}", dir.display()));
        outcome
            .warnings
            .extend(lint_skill(content, self.cfg.index_desc_limit));
        Ok(())
    }

    fn patch_skill(
        &self,
        op: &RawOp,
        name: &str,
        viewed: &mut HashSet<String>,
        cwd: &Path,
        autonomous: bool,
        outcome: &mut ManageOutcome,
    ) -> Result<()> {
        let meta = self.resolve(name, cwd)?;
        if autonomous && meta.source == SkillSource::Project {
            bail!("refusing to modify a project-owned skill automatically");
        }
        let target_rel = op
            .file_path
            .as_deref()
            .map(validate_relative_support_path)
            .transpose()?;
        let target = match &target_rel {
            Some(rel) => meta.skill_dir.join(rel),
            None => meta.skill_dir.join("SKILL.md"),
        };
        let key = match &target_rel {
            Some(rel) => format!("{name}:{}", rel.to_string_lossy().replace('\\', "/")),
            None => name.to_string(),
        };
        if target.exists() && !viewed.contains(&key) {
            bail!(
                "read-before-write: call skill_view(name='{name}'{}) first",
                target_rel
                    .as_ref()
                    .map(|p| format!(", file_path='{}'", p.display()))
                    .unwrap_or_default()
            );
        }
        if let Some(content) = op.content.as_deref() {
            if target_rel.is_some() {
                bail!("content replaces SKILL.md and cannot be combined with file_path");
            }
            let (parsed_name, _) = parse_frontmatter_required(content)?;
            if parsed_name != meta.name {
                bail!(
                    "frontmatter name '{parsed_name}' does not match skill '{}'",
                    meta.name
                );
            }
            if self.cfg.guard_agent_created {
                if let Some(reason) = scan_untrusted_content(content) {
                    bail!("skill content {reason}");
                }
            }
            atomic_write(&target, content)?;
            outcome.changes.push(SkillChange {
                kind: "update".into(),
                name: meta.name.clone(),
                summary: "rewrote SKILL.md".into(),
            });
            outcome
                .messages
                .push(format!("Rewrote {}", target.display()));
            outcome
                .warnings
                .extend(lint_skill(content, self.cfg.index_desc_limit));
            return Ok(());
        }
        let old = op
            .old_string
            .as_deref()
            .ok_or_else(|| anyhow!("old_string is required for patch"))?;
        let new = op
            .new_string
            .as_deref()
            .ok_or_else(|| anyhow!("new_string is required for patch (empty deletes)"))?;
        let mut text =
            fs::read_to_string(&target).with_context(|| format!("reading {}", target.display()))?;
        let count = text.matches(old).count();
        if count == 0 {
            bail!(
                "old_string not found in {} ({} bytes). Read it with skill_view and retry with exact text.",
                target.display(),
                text.len()
            );
        }
        if count > 1 && !op.replace_all {
            bail!(
                "old_string occurs {count} times in {} — include more context or set replace_all=true",
                target.display()
            );
        }
        text = text.replace(old, new);
        if self.cfg.guard_agent_created {
            if let Some(reason) = scan_untrusted_content(&text) {
                bail!("patched skill content {reason}");
            }
        }
        atomic_write(&target, &text)?;
        viewed.insert(key);
        outcome.changes.push(SkillChange {
            kind: "patch".into(),
            name: meta.name.clone(),
            summary: format!(
                "patched {} in {}",
                truncate_chars(old, 40),
                target
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("file")
            ),
        });
        outcome
            .messages
            .push(format!("Patched {}", target.display()));
        outcome
            .warnings
            .extend(lint_skill(&text, self.cfg.index_desc_limit));
        Ok(())
    }

    fn write_support_file(
        &self,
        op: &RawOp,
        name: &str,
        viewed: &mut HashSet<String>,
        cwd: &Path,
        autonomous: bool,
        outcome: &mut ManageOutcome,
    ) -> Result<()> {
        let meta = self.resolve(name, cwd)?;
        if autonomous && meta.source == SkillSource::Project {
            bail!("refusing to modify a project-owned skill automatically");
        }
        let rel_raw = op
            .file_path
            .as_deref()
            .ok_or_else(|| anyhow!("file_path is required for write_file"))?;
        let rel = validate_relative_support_path(rel_raw)?;
        let key = format!("{name}:{}", rel.to_string_lossy().replace('\\', "/"));
        let target = meta.skill_dir.join(&rel);
        if target.exists() && !viewed.contains(&key) {
            bail!("read-before-write: call skill_view(name='{name}', file_path='{rel_raw}') first");
        }
        let content = op
            .file_content
            .as_deref()
            .ok_or_else(|| anyhow!("file_content is required for write_file"))?;
        if self.cfg.guard_agent_created {
            if let Some(reason) = scan_untrusted_content(content) {
                bail!("support file content {reason}");
            }
        }
        atomic_write(&target, content)?;
        viewed.insert(key);
        outcome.changes.push(SkillChange {
            kind: "write_file".into(),
            name: meta.name.clone(),
            summary: format!("wrote {}", rel.display()),
        });
        outcome.messages.push(format!("Wrote {}", target.display()));
        Ok(())
    }

    fn remove_support_file(
        &self,
        op: &RawOp,
        name: &str,
        viewed: &mut HashSet<String>,
        cwd: &Path,
        autonomous: bool,
        outcome: &mut ManageOutcome,
    ) -> Result<()> {
        let meta = self.resolve(name, cwd)?;
        if autonomous && meta.source == SkillSource::Project {
            bail!("refusing to modify a project-owned skill automatically");
        }
        let rel_raw = op
            .file_path
            .as_deref()
            .ok_or_else(|| anyhow!("file_path is required for remove_file"))?;
        let rel = validate_relative_support_path(rel_raw)?;
        let key = format!("{name}:{}", rel.to_string_lossy().replace('\\', "/"));
        if !viewed.contains(&key) {
            bail!("read-before-write: call skill_view(name='{name}', file_path='{rel_raw}') first");
        }
        let target = meta.skill_dir.join(&rel);
        if !target.exists() {
            bail!("support file '{}' does not exist", rel.display());
        }
        fs::remove_file(&target)?;
        outcome.changes.push(SkillChange {
            kind: "remove_file".into(),
            name: meta.name.clone(),
            summary: format!("removed {}", rel.display()),
        });
        outcome
            .messages
            .push(format!("Removed {}", target.display()));
        Ok(())
    }

    fn delete_skill(
        &self,
        name: &str,
        cwd: &Path,
        autonomous: bool,
        outcome: &mut ManageOutcome,
    ) -> Result<()> {
        let meta = self.resolve(name, cwd)?;
        if autonomous && meta.source == SkillSource::Project {
            bail!("refusing to delete a project-owned skill automatically");
        }
        if meta.source != SkillSource::Local && meta.source != SkillSource::CreateDir {
            bail!(
                "refusing to delete a {} skill; edit it instead",
                meta.source.as_str()
            );
        }
        let archive = self.paths.skill_archive_dir();
        fs::create_dir_all(&archive)?;
        let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
        let mut dest = archive.join(format!("{}-{stamp}", meta.name));
        if dest.exists() {
            dest = archive.join(format!("{}-{stamp}-{}", meta.name, new_id("arc")));
        }
        fs::rename(&meta.skill_dir, &dest)
            .with_context(|| format!("archiving {}", meta.skill_dir.display()))?;
        outcome.changes.push(SkillChange {
            kind: "delete".into(),
            name: meta.name.clone(),
            summary: format!("archived to {}", dest.display()),
        });
        outcome.messages.push(format!(
            "Archived skill '{}' to {}",
            meta.name,
            dest.display()
        ));
        Ok(())
    }

    /// CLI-side archive used by `d-agent skills archive`.
    pub fn archive(&self, name: &str, cwd: &Path) -> Result<PathBuf> {
        let meta = self.resolve(name, cwd)?;
        if meta.source != SkillSource::Local && meta.source != SkillSource::CreateDir {
            bail!("only local skills can be archived");
        }
        let archive = self.paths.skill_archive_dir();
        fs::create_dir_all(&archive)?;
        let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
        let dest = archive.join(format!("{}-{stamp}", meta.name));
        fs::rename(&meta.skill_dir, &dest)?;
        Ok(dest)
    }
}

fn is_ignored_dir(path: &Path, root: &Path) -> bool {
    if path == root {
        return false;
    }
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if name.starts_with('.') {
        return true;
    }
    matches!(name, "node_modules" | "target" | "dist" | "build")
}

fn parse_skill(skill_dir: &Path, root: &Path, source: SkillSource) -> Option<SkillMeta> {
    let path = skill_dir.join("SKILL.md");
    let raw = fs::read_to_string(&path).ok()?;
    let (front, _body) = split_frontmatter(&raw);
    let parsed: Frontmatter = front
        .as_deref()
        .and_then(|yaml| serde_yaml::from_str(yaml).ok())
        .unwrap_or_default();
    let name = parsed
        .name
        .filter(|n| !n.trim().is_empty())
        .unwrap_or_else(|| {
            skill_dir
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("unnamed")
                .to_string()
        });
    let description = parsed
        .description
        .filter(|d| !d.trim().is_empty())
        .unwrap_or_else(|| first_body_line(&raw));
    let platforms = parsed.platforms.unwrap_or_default();
    if !platforms.is_empty() && !platform_matches(&platforms) {
        return None;
    }
    let tags = parsed
        .tags
        .or_else(|| {
            parsed
                .metadata
                .as_ref()
                .and_then(|m| m.d_agent.as_ref().or(m.hermes.as_ref()))
                .and_then(|m| m.tags.clone())
        })
        .unwrap_or_default();
    let category = parsed
        .category
        .or_else(|| {
            parsed
                .metadata
                .as_ref()
                .and_then(|m| m.d_agent.as_ref().or(m.hermes.as_ref()))
                .and_then(|m| m.category.clone())
        })
        .unwrap_or_else(|| {
            let rel = skill_dir.strip_prefix(root).unwrap_or(skill_dir);
            let comps: Vec<_> = rel.components().collect();
            if comps.len() > 1 {
                comps[0].as_os_str().to_string_lossy().to_string()
            } else {
                "general".into()
            }
        });
    let modified = fs::metadata(&path).ok().and_then(|m| m.modified().ok());
    Some(SkillMeta {
        name,
        description,
        category,
        version: parsed.version.unwrap_or_else(|| "1.0.0".into()),
        path,
        skill_dir: skill_dir.to_path_buf(),
        source,
        platforms,
        tags,
        modified,
    })
}

#[derive(Debug, Default, Deserialize)]
struct Frontmatter {
    name: Option<String>,
    description: Option<String>,
    version: Option<String>,
    category: Option<String>,
    platforms: Option<Vec<String>>,
    tags: Option<Vec<String>>,
    metadata: Option<Metadata>,
}

#[derive(Debug, Default, Deserialize)]
struct Metadata {
    #[serde(rename = "d-agent", alias = "d_agent")]
    d_agent: Option<MetadataInner>,
    hermes: Option<MetadataInner>,
}

#[derive(Debug, Default, Deserialize)]
struct MetadataInner {
    category: Option<String>,
    tags: Option<Vec<String>>,
}

fn split_frontmatter(raw: &str) -> (Option<String>, String) {
    let trimmed = raw.trim_start_matches('\u{feff}');
    if !trimmed.starts_with("---") {
        return (None, raw.to_string());
    }
    let rest = &trimmed[3..];
    if let Some(end) = rest.find("\n---") {
        let front = rest[..end].trim().to_string();
        let body = rest[end + 4..].trim_start_matches(['\r', '\n']).to_string();
        (Some(front), body)
    } else {
        (None, raw.to_string())
    }
}

fn parse_frontmatter_required(content: &str) -> Result<(String, String)> {
    let (front, _) = split_frontmatter(content);
    let front = front.ok_or_else(|| {
        anyhow!("SKILL.md must start with YAML frontmatter between --- delimiters")
    })?;
    let parsed: Frontmatter = serde_yaml::from_str(&front)
        .context("invalid YAML frontmatter (need at least name and description)")?;
    let name = parsed
        .name
        .filter(|n| !n.trim().is_empty())
        .ok_or_else(|| anyhow!("frontmatter is missing 'name'"))?;
    let description = parsed
        .description
        .filter(|d| !d.trim().is_empty())
        .ok_or_else(|| anyhow!("frontmatter is missing 'description'"))?;
    Ok((name, description))
}

fn first_body_line(raw: &str) -> String {
    let (_, body) = split_frontmatter(raw);
    body.lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with('#'))
        .unwrap_or("No description")
        .chars()
        .take(120)
        .collect()
}

fn platform_matches(platforms: &[String]) -> bool {
    let current = if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else {
        "linux"
    };
    platforms
        .iter()
        .any(|p| p.eq_ignore_ascii_case(current) || p.eq_ignore_ascii_case("all"))
}

fn list_support_files(skill_dir: &Path) -> Vec<String> {
    let mut files = Vec::new();
    for entry in WalkDir::new(skill_dir)
        .max_depth(4)
        .into_iter()
        .filter_map(Result::ok)
    {
        if !entry.file_type().is_file() || entry.file_name() == "SKILL.md" {
            continue;
        }
        if let Ok(rel) = entry.path().strip_prefix(skill_dir) {
            let rel = rel.to_string_lossy().replace('\\', "/");
            if SUPPORT_DIRS.iter().any(|d| rel.starts_with(d)) {
                files.push(rel);
            }
        }
        if files.len() >= 100 {
            break;
        }
    }
    files.sort();
    files
}

fn validate_relative_support_path(raw: &str) -> Result<PathBuf> {
    let normalized = raw.trim().replace('\\', "/");
    if normalized.is_empty() {
        bail!("file_path must not be empty");
    }
    let path = PathBuf::from(&normalized);
    if path.is_absolute() {
        bail!("file_path must be relative to the skill directory");
    }
    for component in path.components() {
        match component {
            Component::Normal(_) => {}
            Component::CurDir => {}
            _ => bail!("file_path may not contain '..', root or drive components"),
        }
    }
    let first = path
        .components()
        .next()
        .map(|c| c.as_os_str().to_string_lossy().to_string())
        .unwrap_or_default();
    if !SUPPORT_DIRS.contains(&first.as_str()) {
        bail!(
            "support files must live under one of: {}",
            SUPPORT_DIRS.join(", ")
        );
    }
    Ok(path)
}

fn lint_skill(content: &str, desc_limit: usize) -> Vec<String> {
    let mut warnings = Vec::new();
    if let Ok((name, description)) = parse_frontmatter_required(content) {
        let _ = name;
        if description.chars().count() > desc_limit {
            warnings.push(format!(
                "description is {} chars; keep it under {} so the index stays cheap",
                description.chars().count(),
                desc_limit
            ));
        }
    } else {
        warnings.push("SKILL.md frontmatter could not be parsed".into());
    }
    let body_len = content.chars().count();
    if body_len > 24_000 {
        warnings.push(format!(
            "SKILL.md is {body_len} chars; split depth into references/ to keep skill_view cheap"
        ));
    }
    if !content.contains("## When to Use") && !content.contains("## When to use") {
        warnings.push(
            "no '## When to Use' section; the trigger may be hard for future sessions to spot"
                .into(),
        );
    }
    warnings
}

fn expand_path(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    if let Some(rest) = raw.strip_prefix("~/") {
        crate::util::home_dir().join(rest)
    } else {
        path.to_path_buf()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn store() -> (SkillsStore, TempDir) {
        let tmp = TempDir::new().unwrap();
        let paths = Paths::discover(Some(tmp.path().to_path_buf()), None).unwrap();
        let cfg = SkillsConfig {
            auto_seed: true,
            ..Default::default()
        };
        let store = SkillsStore::new(paths, cfg);
        store.seed_bundled().unwrap();
        (store, tmp)
    }

    #[test]
    fn bundled_skills_are_seeded_and_parsed() {
        let (store, tmp) = store();
        let skills = store.list(tmp.path());
        assert!(skills.iter().any(|s| s.name == "d-agent-help"));
        assert!(skills.iter().any(|s| s.name == "systematic-debugging"));
        let view = store.view("d-agent-help", None, tmp.path()).unwrap();
        assert!(view.content.contains("D Agent"));
    }

    #[test]
    fn create_patch_and_view_support_file() {
        let (store, tmp) = store();
        let mut viewed = HashSet::new();
        let content = "---\nname: my-skill\ndescription: Test skill\n---\n\n# My Skill\n\n## When to Use\nAlways.\n\n## Procedure\n1. Do it.\n";
        let ops =
            serde_json::json!([{ "action": "create", "name": "my-skill", "content": content }]);
        let out = store.manage(&ops, &mut viewed, tmp.path(), false);
        assert!(out.success, "{:?}", out.messages);
        assert!(tmp.path().join("skills/my-skill/SKILL.md").exists());
        let view = store.view("my-skill", None, tmp.path()).unwrap();
        assert!(view.content.contains("Do it"));
        // patch without read is refused after the view cache is cleared
        let mut fresh = HashSet::new();
        let ops = serde_json::json!([{
            "action":"patch","name":"my-skill","old_string":"Do it.","new_string":"Do it twice."
        }]);
        assert!(!store.manage(&ops, &mut fresh, tmp.path(), false).success);
        viewed.insert("my-skill".into());
        let out = store.manage(&ops, &mut viewed, tmp.path(), false);
        assert!(out.success, "{:?}", out.messages);
        let view = store.view("my-skill", None, tmp.path()).unwrap();
        assert!(view.content.contains("twice"));
    }

    #[test]
    fn write_support_file_requires_prefix() {
        let (store, tmp) = store();
        let mut viewed = HashSet::new();
        let ops = serde_json::json!([{
            "action":"write_file","name":"d-agent-help","file_path":"../escape.md","file_content":"x"
        }]);
        assert!(!store.manage(&ops, &mut viewed, tmp.path(), false).success);
    }

    #[test]
    fn index_renders_categories() {
        let (store, tmp) = store();
        let index = store.render_index(tmp.path(), &HashMap::new());
        assert!(index.contains("<available_skills>"));
        assert!(index.contains("d-agent-help"));
        assert!(index.contains("general") || index.contains("devops"));
    }
}
