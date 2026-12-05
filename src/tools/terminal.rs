use super::{object_schema, resolve_path, Tool, ToolContext, ToolResult};
use crate::config::ApprovalMode;
use crate::message::ToolSchema;
use crate::util::truncate_head_tail;
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use regex::Regex;
use serde_json::{json, Value};
use std::sync::OnceLock;
use std::time::Duration;
use tokio::process::Command;

pub struct TerminalTool;

#[async_trait]
impl Tool for TerminalTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema::new(
            "terminal",
            "Run a shell command on the local machine and return stdout, stderr and the exit code. \
             Commands run through bash -lc on Unix (PowerShell on Windows). Dangerous commands ask \
             for approval according to the security policy. Prefer dedicated file tools for edits.",
            object_schema(
                json!({
                    "command": {"type": "string", "description": "Shell command to execute."},
                    "workdir": {"type": "string", "description": "Working directory (default: current workspace)."},
                    "timeout": {"type": "integer", "description": "Timeout in seconds (default from config, max 600).", "minimum": 1}
                }),
                &["command"],
            ),
        )
    }

    fn toolset(&self) -> &'static str {
        "terminal"
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> ToolResult {
        match self.run(&args, ctx).await {
            Ok(out) => out,
            Err(err) => ToolResult::error(format!("{err:#}")),
        }
    }
}

impl TerminalTool {
    async fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolResult> {
        let command = args
            .get("command")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("command is required"))?
            .trim();
        if command.is_empty() {
            return Err(anyhow!("command must not be empty"));
        }
        let danger = dangerous_command(command);
        let needs_approval = match ctx.approval_mode() {
            ApprovalMode::Never => false,
            ApprovalMode::All => true,
            ApprovalMode::Dangerous => danger.is_some(),
        };
        if needs_approval {
            if ctx.autonomous {
                return Err(anyhow!(
                    "command requires approval but this is an autonomous context: {command}"
                ));
            }
            let reason = danger
                .map(|r| format!(" ({r})"))
                .unwrap_or_else(|| " (approval mode is 'all')".into());
            if !ctx.approve(&format!("Run this command{reason}?\n  {command}\n[y/N] ")) {
                return Err(anyhow!("command rejected by approval policy"));
            }
        }
        let workdir = match args.get("workdir").and_then(Value::as_str) {
            Some(raw) if !raw.trim().is_empty() => resolve_path(&ctx.cwd, raw)?,
            _ => ctx.cwd.clone(),
        };
        if !workdir.is_dir() {
            return Err(anyhow!(
                "working directory {} does not exist",
                workdir.display()
            ));
        }
        let timeout_secs = args
            .get("timeout")
            .and_then(Value::as_u64)
            .unwrap_or(ctx.cfg.security.terminal_timeout_secs)
            .clamp(1, 600);

        #[cfg(unix)]
        let mut child = {
            let mut cmd = Command::new("bash");
            cmd.arg("-lc").arg(command);
            cmd
        };
        #[cfg(windows)]
        let mut child = {
            let mut cmd = Command::new("powershell");
            cmd.arg("-NoProfile").arg("-Command").arg(command);
            cmd
        };

        child
            .current_dir(&workdir)
            .kill_on_drop(true)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());

        let started = std::time::Instant::now();
        let output =
            match tokio::time::timeout(Duration::from_secs(timeout_secs), child.output()).await {
                Ok(Ok(output)) => output,
                Ok(Err(err)) => return Err(anyhow!("failed to run command: {err}")),
                Err(_) => {
                    return Ok(ToolResult::error(format!(
                        "command timed out after {timeout_secs}s and was killed:\n  {command}"
                    )))
                }
            };
        let elapsed = started.elapsed().as_secs_f64();
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        let mut body = String::new();
        if !stdout.trim().is_empty() {
            body.push_str(&stdout);
            if !body.ends_with('\n') {
                body.push('\n');
            }
        }
        if !stderr.trim().is_empty() {
            if !body.is_empty() {
                body.push_str("\n[stderr]\n");
            }
            body.push_str(&stderr);
            if !body.ends_with('\n') {
                body.push('\n');
            }
        }
        if body.trim().is_empty() {
            body.push_str("(no output)\n");
        }
        let code = output.status.code();
        let header = format!(
            "[exit {} — {:.2}s — {}]\n",
            code.map(|c| c.to_string())
                .unwrap_or_else(|| "signal".into()),
            elapsed,
            workdir.display()
        );
        let full = format!("{header}{body}");
        let cap = ctx
            .cfg
            .security
            .max_tool_output_chars
            .saturating_mul(2)
            .max(8_000);
        let out = truncate_head_tail(&full, cap);
        Ok(ToolResult {
            output: out,
            is_error: !output.status.success(),
        })
    }
}

pub(crate) fn dangerous_command(command: &str) -> Option<&'static str> {
    static RE: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    let patterns = RE.get_or_init(|| {
        vec![
            (
                Regex::new(r"(?i)(^|[;&|]\s*)sudo\b").unwrap(),
                "privilege escalation",
            ),
            (
                Regex::new(r"(?i)\brm\s+(-[a-z]*[rf][a-z]*\s+)+(\/|~|\*|\.)").unwrap(),
                "recursive force delete",
            ),
            (
                Regex::new(r"(?i)\b(mkfs|shred|wipefs)\b").unwrap(),
                "disk destruction",
            ),
            (
                Regex::new(r"(?i)\bdd\s+.*\bof=/dev/").unwrap(),
                "raw disk write",
            ),
            (
                Regex::new(r"(?i)\b(shutdown|reboot|halt|poweroff)\b").unwrap(),
                "system shutdown",
            ),
            (
                Regex::new(
                    r"(?i)\bgit\s+(push\s+--force|push\s+-f|reset\s+--hard|clean\s+-[a-z]*f)",
                )
                .unwrap(),
                "destructive git operation",
            ),
            (
                Regex::new(r"(?i)\b(drop\s+database|truncate\s+table)\b").unwrap(),
                "destructive database operation",
            ),
            (
                Regex::new(r"(?i)\bchmod\s+-R\s+777\s+/").unwrap(),
                "world-writable root permissions",
            ),
            (
                Regex::new(r"(?i)\bcurl\b[^|]*\|\s*(bash|sh)\b").unwrap(),
                "piping a download into a shell",
            ),
            (
                Regex::new(r"(?i)\bwget\b[^|]*\|\s*(bash|sh)\b").unwrap(),
                "piping a download into a shell",
            ),
        ]
    });
    patterns
        .iter()
        .find(|(re, _)| re.is_match(command))
        .map(|(_, reason)| *reason)
}
