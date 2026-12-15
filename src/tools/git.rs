//! Read-only git inspection. A structured call beats `terminal("git diff")`:
//! no shell quoting, no platform shell differences, and the output is capped.

use super::{object_schema, resolve_path, Tool, ToolContext, ToolResult};
use crate::message::ToolSchema;
use crate::util::truncate_head_tail;
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::path::Path;
use std::process::Command;

pub struct GitStatusTool;
pub struct GitDiffTool;

/// Runs git without a shell. `-C` keeps the working directory explicit, and
/// `--no-pager` avoids a pager waiting for input on an inherited terminal.
fn run_git(dir: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .arg("--no-pager")
        .args(args)
        .output()
        .map_err(|err| anyhow!("could not start git: {err}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if !output.status.success() {
        return Err(anyhow!(
            "git {} failed: {}",
            args.join(" "),
            if stderr.is_empty() {
                format!("exit {}", output.status)
            } else {
                stderr
            }
        ));
    }
    Ok(if stdout.trim().is_empty() {
        stderr
    } else {
        stdout
    })
}

fn workdir(raw: Option<&Value>, ctx: &ToolContext) -> Result<std::path::PathBuf> {
    let raw = raw
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .unwrap_or(".");
    let dir = resolve_path(&ctx.cwd, raw)?;
    if !dir.is_dir() {
        return Err(anyhow!("{} is not a directory", dir.display()));
    }
    Ok(dir)
}

#[async_trait]
impl Tool for GitStatusTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema::new(
            "git_status",
            "Show the git branch and working-tree state as porcelain entries (staged, unstaged, \
             untracked, conflicts). Use this before editing files so you know what is already \
             modified. Read-only; it does not stage or commit.",
            object_schema(
                json!({
                    "path": {"type": "string", "description": "Repository directory (default: working directory)."}
                }),
                &[],
            ),
        )
    }

    fn toolset(&self) -> &'static str {
        "git"
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> ToolResult {
        match self.status(&args, ctx) {
            Ok(out) => ToolResult::ok(out),
            Err(err) => ToolResult::error(format!("{err:#}")),
        }
    }
}

impl GitStatusTool {
    fn status(&self, args: &Value, ctx: &ToolContext) -> Result<String> {
        let dir = workdir(args.get("path"), ctx)?;
        let raw = run_git(&dir, &["status", "--porcelain=v1", "--branch"])?;
        let mut branch = String::from("(detached)");
        let mut lines = Vec::new();
        for line in raw.lines() {
            if let Some(rest) = line.strip_prefix("## ") {
                branch = rest.to_string();
            } else if !line.trim().is_empty() {
                lines.push(line.to_string());
            }
        }
        let mut out = format!("branch {branch}\n");
        if lines.is_empty() {
            out.push_str("clean working tree\n");
        } else {
            out.push_str(&format!("{} change(s):\n", lines.len()));
            for line in lines.iter().take(400) {
                out.push_str(&format!("{line}\n"));
            }
            if lines.len() > 400 {
                out.push_str(&format!("… {} more\n", lines.len() - 400));
            }
        }
        Ok(out)
    }
}

#[async_trait]
impl Tool for GitDiffTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema::new(
            "git_diff",
            "Show an unstaged or staged git diff with controlled context. Prefer this over piping \
             `git diff` through the terminal: output is capped and no pager runs. Read-only.",
            object_schema(
                json!({
                    "path": {"type": "string", "description": "Repository directory (default: working directory)."},
                    "staged": {"type": "boolean", "description": "Diff the index against HEAD instead of the worktree (default false)."},
                    "file": {"type": "string", "description": "Limit the diff to one path."},
                    "context": {"type": "integer", "description": "Context lines (default 3, max 40).", "minimum": 0}
                }),
                &[],
            ),
        )
    }

    fn toolset(&self) -> &'static str {
        "git"
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> ToolResult {
        match self.diff(&args, ctx) {
            Ok(out) => ToolResult::ok(out),
            Err(err) => ToolResult::error(format!("{err:#}")),
        }
    }
}

impl GitDiffTool {
    fn diff(&self, args: &Value, ctx: &ToolContext) -> Result<String> {
        let dir = workdir(args.get("path"), ctx)?;
        let context = args
            .get("context")
            .and_then(Value::as_u64)
            .unwrap_or(3)
            .min(40);
        let unified = format!("--unified={context}");
        let staged = args.get("staged").and_then(Value::as_bool).unwrap_or(false);
        let file = args
            .get("file")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|file| !file.is_empty());

        let mut git_args = vec!["diff", "--no-color", unified.as_str()];
        if staged {
            git_args.push("--cached");
        }
        if let Some(file) = file {
            git_args.push("--");
            git_args.push(file);
        }
        let raw = run_git(&dir, &git_args)?;
        if raw.trim().is_empty() {
            return Ok("no changes".into());
        }
        Ok(truncate_head_tail(&raw, 40_000))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::paths::Paths;
    use crate::session::SessionStore;
    use crate::skills::SkillsStore;
    use std::fs;
    use std::sync::{Arc, Mutex};
    use tempfile::TempDir;

    fn context(cwd: &Path, home: &Path) -> ToolContext {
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

    fn init_repo(dir: &Path) {
        for args in [
            vec!["init", "-q"],
            vec!["config", "user.email", "test@example.com"],
            vec!["config", "user.name", "Test"],
        ] {
            let ok = Command::new("git")
                .current_dir(dir)
                .args(&args)
                .status()
                .map(|status| status.success())
                .unwrap_or(false);
            assert!(ok, "git {:?} failed", args);
        }
    }

    #[tokio::test]
    async fn reports_branch_and_changes() {
        if !crate::util::command_exists("git") {
            return;
        }
        let repo = TempDir::new().unwrap();
        let home = TempDir::new().unwrap();
        init_repo(repo.path());
        fs::write(repo.path().join("tracked.txt"), "one\n").unwrap();
        let ctx = context(repo.path(), home.path());

        let clean = GitStatusTool.execute(json!({}), &ctx).await;
        assert!(!clean.is_error, "{}", clean.output);
        assert!(clean.output.contains("untracked") || clean.output.contains("??"));

        Command::new("git")
            .current_dir(repo.path())
            .args(["add", "tracked.txt"])
            .status()
            .unwrap();
        let staged = GitStatusTool.execute(json!({}), &ctx).await;
        assert!(
            staged.output.contains("A  tracked.txt") || staged.output.contains("A tracked.txt")
        );

        fs::write(repo.path().join("tracked.txt"), "one\ntwo\n").unwrap();
        let diff = GitDiffTool.execute(json!({"staged": true}), &ctx).await;
        assert!(!diff.is_error, "{}", diff.output);
        assert!(diff.output.contains("+one"));
    }

    #[tokio::test]
    async fn non_repository_is_an_error_not_a_panic() {
        if !crate::util::command_exists("git") {
            return;
        }
        let dir = TempDir::new().unwrap();
        let home = TempDir::new().unwrap();
        let ctx = context(dir.path(), home.path());
        let out = GitStatusTool.execute(json!({}), &ctx).await;
        assert!(out.is_error);
        assert!(out.output.contains("failed"));
    }
}
