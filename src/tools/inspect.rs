//! Read-only inspection tools: a directory listing with metadata and a compact
//! environment report. Both are cheap, cross-platform and safe to run in
//! parallel with other read-only calls.

use super::{object_schema, resolve_path, Tool, ToolContext, ToolResult};
use crate::message::ToolSchema;
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::fs;
use std::time::SystemTime;

pub struct ListDirTool;
pub struct SystemInfoTool;

fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

fn timestamp(modified: Option<SystemTime>) -> String {
    modified
        .map(|time| {
            chrono::DateTime::<chrono::Utc>::from(time)
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        })
        .unwrap_or_else(|| "—".into())
}

#[async_trait]
impl Tool for ListDirTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema::new(
            "list_dir",
            "List one directory with type, size and modification time. Directories come first. \
             Unlike search_files this does not walk the tree, so it is the cheap way to see what \
             exists before reading or editing. Hidden entries are skipped unless include_hidden.",
            object_schema(
                json!({
                    "path": {"type": "string", "description": "Directory path (default: working directory)."},
                    "include_hidden": {"type": "boolean", "description": "Include dotfiles (default false)."},
                    "limit": {"type": "integer", "description": "Maximum entries (default 200, max 1000).", "minimum": 1}
                }),
                &[],
            ),
        )
    }

    fn toolset(&self) -> &'static str {
        "files"
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> ToolResult {
        match self.list(&args, ctx) {
            Ok(out) => ToolResult::ok(out),
            Err(err) => ToolResult::error(format!("{err:#}")),
        }
    }
}

impl ListDirTool {
    fn list(&self, args: &Value, ctx: &ToolContext) -> Result<String> {
        let raw = args
            .get("path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|path| !path.is_empty())
            .unwrap_or(".");
        let dir = resolve_path(&ctx.cwd, raw)?;
        if !dir.exists() {
            return Err(anyhow!("directory {} does not exist", dir.display()));
        }
        if !dir.is_dir() {
            return Err(anyhow!("{} is not a directory", dir.display()));
        }
        let include_hidden = args
            .get("include_hidden")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(200)
            .clamp(1, 1_000) as usize;

        let mut entries: Vec<(String, bool, bool, u64, Option<SystemTime>)> = Vec::new();
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().to_string();
            if !include_hidden && name.starts_with('.') {
                continue;
            }
            let path = entry.path();
            let Ok(link_meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            // `entry.metadata()` follows symlinks, so a link to a directory
            // would be reported as a plain directory. Record the link itself
            // and never let it count as a directory entry.
            let is_symlink = link_meta.file_type().is_symlink();
            let meta = if is_symlink {
                link_meta
            } else {
                match entry.metadata() {
                    Ok(meta) => meta,
                    Err(_) => continue,
                }
            };
            entries.push((
                name,
                !is_symlink && meta.is_dir(),
                is_symlink,
                meta.len(),
                meta.modified().ok(),
            ));
        }
        entries.sort_by(|a, b| {
            b.1.cmp(&a.1)
                .then_with(|| a.0.to_lowercase().cmp(&b.0.to_lowercase()))
        });

        let total = entries.len();
        let mut out = format!("{}/ — {total} entries\n", dir.display());
        for (name, is_dir, is_symlink, size, modified) in entries.iter().take(limit) {
            let kind = if *is_dir {
                "dir"
            } else if *is_symlink {
                "link"
            } else {
                "file"
            };
            let size = if *is_dir {
                "-".to_string()
            } else {
                human_size(*size)
            };
            let suffix = if *is_dir {
                "/"
            } else if *is_symlink {
                "@"
            } else {
                ""
            };
            out.push_str(&format!(
                "{kind:<5} {size:>9}  {}  {name}{suffix}\n",
                timestamp(*modified)
            ));
        }
        if total > limit {
            out.push_str(&format!(
                "… {} more entr{} (raise limit or list a subdirectory)\n",
                total - limit,
                if total - limit == 1 { "y" } else { "ies" }
            ));
        }
        Ok(out)
    }
}

#[async_trait]
impl Tool for SystemInfoTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema::new(
            "system_info",
            "Report the runtime environment: OS and architecture, shell used for terminal calls, \
             working directory, home and temp directories, CPU count, and whether this is Termux. \
             Use it instead of guessing platform details from an error message.",
            object_schema(json!({}), &[]),
        )
    }

    fn toolset(&self) -> &'static str {
        "utility"
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, _args: Value, ctx: &ToolContext) -> ToolResult {
        ToolResult::ok(self.report(ctx))
    }
}

impl SystemInfoTool {
    fn report(&self, ctx: &ToolContext) -> String {
        let shell = crate::util::shell_command_line();
        let cpus = std::thread::available_parallelism()
            .map(|count| count.get().to_string())
            .unwrap_or_else(|_| "unknown".into());
        let mut rows: Vec<(String, String)> = vec![
            ("d-agent".into(), crate::VERSION.to_string()),
            (
                "os".into(),
                format!("{} {}", std::env::consts::OS, std::env::consts::ARCH),
            ),
            ("family".into(), std::env::consts::FAMILY.to_string()),
            ("shell".into(), shell.program),
            ("termux".into(), crate::util::is_termux().to_string()),
            ("cpus".into(), cpus),
            (
                "path_separator".into(),
                std::path::MAIN_SEPARATOR.to_string(),
            ),
            ("cwd".into(), ctx.cwd.display().to_string()),
            ("home".into(), crate::util::home_dir().display().to_string()),
            ("temp".into(), std::env::temp_dir().display().to_string()),
        ];
        // Prefix environment entries so they can never collide with the
        // structural keys above (SHELL used to duplicate `shell`).
        for key in ["TERM", "LANG", "CI", "SHELL", "TERMUX_VERSION"] {
            if let Ok(value) = std::env::var(key) {
                let value = value.trim();
                if !value.is_empty() {
                    rows.push((
                        format!("env_{}", key.to_ascii_lowercase()),
                        value.to_string(),
                    ));
                }
            }
        }
        rows.iter()
            .map(|(key, value)| format!("{key}: {value}"))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::paths::Paths;
    use crate::session::SessionStore;
    use crate::skills::SkillsStore;
    use std::sync::{Arc, Mutex};
    use tempfile::TempDir;

    fn context(cwd: &std::path::Path, home: &std::path::Path) -> ToolContext {
        let paths = Paths::discover(Some(home.to_path_buf()), None).unwrap();
        let cfg = Arc::new(Config::defaults());
        ToolContext {
            paths: paths.clone(),
            cwd: cwd.to_path_buf(),
            session_id: "ses_test".into(),
            cfg: cfg.clone(),
            viewed_skills: Arc::new(Mutex::new(Default::default())),
            sessions: Arc::new(SessionStore::open_in_memory().unwrap()),
            memory: Arc::new(Mutex::new(crate::memory::MemoryStore::load(
                paths.clone(),
                cfg.memory.clone(),
            ))),
            skills: Arc::new(SkillsStore::new(paths, cfg.skills.clone())),
            todos: Arc::new(Mutex::new(Vec::new())),
            autonomous: true,
            interactive: false,
            approver: None,
            output: None,
            delegate: None,
            call_id: None,
            providers: None,
        }
    }

    #[tokio::test]
    async fn lists_entries_with_metadata_and_hides_dotfiles() {
        let workspace = TempDir::new().unwrap();
        let home = TempDir::new().unwrap();
        fs::create_dir(workspace.path().join("src")).unwrap();
        fs::write(workspace.path().join("main.rs"), "fn main() {}\n").unwrap();
        fs::write(workspace.path().join(".secret"), "x").unwrap();
        let ctx = context(workspace.path(), home.path());
        let out = ListDirTool.execute(json!({}), &ctx).await;
        assert!(!out.is_error, "{}", out.output);
        assert!(out.output.contains("src/"), "{}", out.output);
        assert!(out.output.contains("main.rs"));
        assert!(!out.output.contains(".secret"));
        assert!(out.output.find("src/").unwrap() < out.output.find("main.rs").unwrap());

        let out = ListDirTool
            .execute(json!({"include_hidden": true}), &ctx)
            .await;
        assert!(out.output.contains(".secret"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlink_to_directory_is_reported_as_a_link() {
        let workspace = TempDir::new().unwrap();
        let home = TempDir::new().unwrap();
        fs::create_dir(workspace.path().join("real")).unwrap();
        std::os::unix::fs::symlink("real", workspace.path().join("dirlink")).unwrap();
        let ctx = context(workspace.path(), home.path());
        let out = ListDirTool.execute(json!({}), &ctx).await;
        assert!(!out.is_error, "{}", out.output);
        let line = out
            .output
            .lines()
            .find(|line| line.contains("dirlink"))
            .expect("dirlink entry");
        assert!(line.starts_with("link"), "{line}");
        assert!(line.ends_with("dirlink@"), "{line}");
        let real = out
            .output
            .lines()
            .find(|line| line.contains("real"))
            .expect("real entry");
        assert!(real.starts_with("dir"), "{real}");
    }

    #[tokio::test]
    async fn reports_platform_details() {
        let workspace = TempDir::new().unwrap();
        let home = TempDir::new().unwrap();
        let ctx = context(workspace.path(), home.path());
        let out = SystemInfoTool.execute(json!({}), &ctx).await;
        assert!(!out.is_error);
        assert!(out.output.contains("os:"));
        assert!(out.output.contains("shell:"));
        assert!(out.output.contains("termux:"));
        assert!(out.output.contains("d-agent:"));

        // Every key is printed once: SHELL used to duplicate `shell`.
        let mut keys = std::collections::HashSet::new();
        for line in out.output.lines() {
            let key = line.split(':').next().unwrap_or_default();
            assert!(
                keys.insert(key.to_string()),
                "duplicate key {key:?} in:\n{}",
                out.output
            );
        }
    }
}
