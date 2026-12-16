use super::{object_schema, resolve_path, Tool, ToolContext, ToolResult};
use crate::config::ApprovalMode;
use crate::message::ToolSchema;
use crate::util::{truncate_chars, truncate_head_tail};
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use regex::Regex;
use serde_json::{json, Value};
use std::sync::OnceLock;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::Command;

pub struct TerminalTool;

#[async_trait]
impl Tool for TerminalTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema::new(
            "terminal",
            "Run a shell command and return stdout, stderr and the exit code. The backend comes from \
             security.terminal_backend: local (bash -lc / PowerShell), docker (throwaway container, \
             workspace mounted at /workspace), or ssh (remote host). Dangerous commands ask for \
             approval according to the security policy. Prefer dedicated file tools for edits.",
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
                return Err(anyhow!(
                    "command rejected by approval policy (chat: /yolo on to auto-approve; CLI: --yolo)"
                ));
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

        let (program, argv, child_cwd) = backend_command(&ctx.cfg.security, &workdir, command)?;
        let mut child = {
            let mut cmd = Command::new(&program);
            cmd.args(&argv);
            cmd
        };
        if let Some(dir) = &child_cwd {
            child.current_dir(dir);
        }
        child
            .kill_on_drop(true)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());

        let mut child = child
            .spawn()
            .map_err(|err| anyhow!("failed to run command: {err}"))?;
        let (mut stdout, mut stderr) = match (child.stdout.take(), child.stderr.take()) {
            (Some(stdout), Some(stderr)) => (stdout, stderr),
            _ => return Err(anyhow!("failed to capture command output")),
        };

        let started = std::time::Instant::now();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut streamed = 0usize;
        let mut out_tail = Vec::new();
        let mut err_tail = Vec::new();
        let mut out_open = true;
        let mut err_open = true;
        let mut out_buf = [0u8; 8192];
        let mut err_buf = [0u8; 8192];
        let read_all = async {
            while out_open || err_open {
                tokio::select! {
                    read = stdout.read(&mut out_buf), if out_open => {
                        let n = read?;
                        if n == 0 {
                            out_open = false;
                            let text = drain_tail(&mut out_tail);
                            emit_chunk(ctx, &text, &mut streamed);
                        } else {
                            out.extend_from_slice(&out_buf[..n]);
                            let text = take_text(&mut out_tail, &out_buf[..n]);
                            emit_chunk(ctx, &text, &mut streamed);
                        }
                    }
                    read = stderr.read(&mut err_buf), if err_open => {
                        let n = read?;
                        if n == 0 {
                            err_open = false;
                            let text = drain_tail(&mut err_tail);
                            emit_chunk(ctx, &text, &mut streamed);
                        } else {
                            err.extend_from_slice(&err_buf[..n]);
                            let text = take_text(&mut err_tail, &err_buf[..n]);
                            emit_chunk(ctx, &text, &mut streamed);
                        }
                    }
                }
            }
            child.wait().await
        };
        let status = match tokio::time::timeout(Duration::from_secs(timeout_secs), read_all).await {
            Ok(Ok(status)) => status,
            Ok(Err(err)) => return Err(anyhow!("failed to run command: {err}")),
            Err(_) => {
                return Ok(ToolResult::error(format!(
                    "command timed out after {timeout_secs}s and was killed:\n  {command}"
                )))
            }
        };
        let elapsed = started.elapsed().as_secs_f64();
        let stdout = String::from_utf8_lossy(&out).to_string();
        let stderr = String::from_utf8_lossy(&err).to_string();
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
        let code = status.code();
        let header = format!(
            "[exit {} — {:.2}s — {} · {}]\n",
            code.map(|c| c.to_string())
                .unwrap_or_else(|| "signal".into()),
            elapsed,
            workdir.display(),
            ctx.cfg
                .security
                .terminal_backend
                .trim()
                .to_ascii_lowercase()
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
            is_error: !status.success(),
        })
    }
}

/// Streamed output stops here so a chatty command cannot flood the event
/// stream; `tool.end` still carries the captured output.
const MAX_STREAMED_CHARS: usize = 64 * 1024;

/// Appends freshly read bytes and returns the text that is now complete,
/// keeping a split UTF-8 sequence for the next read.
fn take_text(pending: &mut Vec<u8>, bytes: &[u8]) -> String {
    pending.extend_from_slice(bytes);
    match std::str::from_utf8(pending) {
        Ok(text) => {
            let text = text.to_string();
            pending.clear();
            text
        }
        Err(err) => {
            let valid = err.valid_up_to();
            let text = String::from_utf8_lossy(&pending[..valid]).to_string();
            pending.drain(..valid);
            text
        }
    }
}

fn drain_tail(pending: &mut Vec<u8>) -> String {
    let text = String::from_utf8_lossy(pending).to_string();
    pending.clear();
    text
}

/// Forwards one chunk while the streamed budget lasts. Values are characters,
/// matching the truncation the rest of the stream uses.
fn emit_chunk(ctx: &ToolContext, text: &str, streamed: &mut usize) {
    if text.is_empty() || *streamed >= MAX_STREAMED_CHARS {
        return;
    }
    let room = MAX_STREAMED_CHARS - *streamed;
    let text = truncate_chars(text, room);
    *streamed += text.chars().count();
    if !text.is_empty() {
        ctx.emit_output("terminal", &text);
    }
}

fn shell_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Builds `(program, args, cwd)` for the configured terminal backend.
/// Pure so every backend's argv can be unit-tested without docker/ssh.
fn backend_command(
    security: &crate::config::SecurityConfig,
    workdir: &std::path::Path,
    command: &str,
) -> Result<(String, Vec<String>, Option<std::path::PathBuf>)> {
    match security
        .terminal_backend
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "" | "local" => {
            let shell = crate::util::shell_command_line();
            let mut argv = shell.args;
            argv.push(command.to_string());
            Ok((shell.program, argv, Some(workdir.to_path_buf())))
        }
        "docker" => Ok((
            "docker".into(),
            vec![
                "run".into(),
                "--rm".into(),
                "-i".into(),
                "-v".into(),
                format!("{}:/workspace", workdir.display()),
                "-w".into(),
                "/workspace".into(),
                "-e".into(),
                "HOME=/tmp".into(),
                security.terminal_docker_image.clone(),
                "sh".into(),
                "-lc".into(),
                command.to_string(),
            ],
            None,
        )),
        "ssh" => {
            let target = security
                .terminal_ssh_target
                .as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .ok_or_else(|| anyhow!("ssh backend requires security.terminal_ssh_target"))?;
            let remote = format!(
                "cd {} && {}",
                shell_single_quote(&workdir.display().to_string()),
                command
            );
            Ok((
                "ssh".into(),
                vec![
                    "-o".into(),
                    "BatchMode=yes".into(),
                    target.to_string(),
                    remote,
                ],
                None,
            ))
        }
        other => Err(anyhow!(
            "unknown terminal backend '{other}' (use local, docker or ssh)"
        )),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SecurityConfig;
    use std::path::Path;

    #[test]
    fn docker_argv_mounts_workspace() {
        let sec = SecurityConfig {
            terminal_backend: "docker".into(),
            ..Default::default()
        };
        let (prog, argv, cwd) = backend_command(&sec, Path::new("/tmp/ws"), "echo hi").unwrap();
        assert_eq!(prog, "docker");
        assert!(argv.contains(&"/tmp/ws:/workspace".to_string()));
        assert_eq!(argv.last().unwrap(), "echo hi");
        assert!(cwd.is_none());
    }

    #[test]
    fn ssh_argv_quotes_workdir() {
        let sec = SecurityConfig {
            terminal_backend: "ssh".into(),
            terminal_ssh_target: Some("me@example.com".into()),
            ..Default::default()
        };
        let (prog, argv, _) = backend_command(&sec, Path::new("/tmp/a'b"), "ls").unwrap();
        assert_eq!(prog, "ssh");
        assert!(argv.iter().any(|a| a == "me@example.com"));
        assert!(argv.last().unwrap().contains("'\\''"));
    }
}
