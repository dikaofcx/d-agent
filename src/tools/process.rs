//! Background process management.
//!
//! `terminal` runs a command to completion. This tool starts long-running
//! commands (dev servers, watchers, test loops), then lists them, reads their
//! output and stops them by id. Output is captured in bounded buffers so a
//! chatty server cannot exhaust memory.

use super::{object_schema, resolve_path, Tool, ToolContext, ToolResult};
use crate::config::ApprovalMode;
use crate::message::ToolSchema;
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};
use tokio::sync::Mutex as AsyncMutex;

/// Keep at most this many bytes per stream and process.
const OUTPUT_LIMIT: usize = 256 * 1024;
const MAX_RUNNING: usize = 8;

#[derive(Clone, Debug)]
enum ProcStatus {
    Running,
    Exited(Option<i32>),
    Failed(String),
}

impl ProcStatus {
    fn label(&self) -> String {
        match self {
            ProcStatus::Running => "running".into(),
            ProcStatus::Exited(Some(code)) => format!("exited({code})"),
            ProcStatus::Exited(None) => "exited".into(),
            ProcStatus::Failed(err) => format!("failed({err})"),
        }
    }

    fn finished(&self) -> bool {
        !matches!(self, ProcStatus::Running)
    }
}

struct ProcInner {
    child: Option<Child>,
    status: ProcStatus,
}

struct Proc {
    id: String,
    command: String,
    started: Instant,
    stdout: Arc<Mutex<Vec<u8>>>,
    stderr: Arc<Mutex<Vec<u8>>>,
    inner: AsyncMutex<ProcInner>,
}

#[derive(Default)]
pub struct ProcessManager {
    procs: Mutex<Vec<Arc<Proc>>>,
    next: AtomicU64,
}

impl ProcessManager {
    pub fn new() -> Self {
        Self::default()
    }

    async fn start(&self, command: &str, workdir: PathBuf) -> Result<(String, u64)> {
        {
            let procs = self.procs.lock().unwrap_or_else(|p| p.into_inner());
            let running = procs.iter().filter(|p| {
                p.inner
                    .try_lock()
                    .map(|inner| !inner.status.finished())
                    .unwrap_or(true)
            });
            if running.count() >= MAX_RUNNING {
                return Err(anyhow!(
                    "already at the limit of {MAX_RUNNING} tracked processes; stop one first"
                ));
            }
        }

        let shell = crate::util::shell_command_line();
        let mut cmd = {
            let mut cmd = Command::new(&shell.program);
            cmd.args(&shell.args).arg(command);
            cmd
        };

        cmd.current_dir(&workdir)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut child = cmd
            .spawn()
            .map_err(|err| anyhow!("failed to start: {err}"))?;
        let pid = child.id().unwrap_or(0);
        let stdout = Arc::new(Mutex::new(Vec::new()));
        let stderr = Arc::new(Mutex::new(Vec::new()));
        if let Some(stream) = child.stdout.take() {
            spawn_reader(stream, Arc::clone(&stdout));
        }
        if let Some(stream) = child.stderr.take() {
            spawn_reader(stream, Arc::clone(&stderr));
        }

        let id = format!("proc_{}", self.next.fetch_add(1, Ordering::Relaxed) + 1);
        let proc = Arc::new(Proc {
            id: id.clone(),
            command: command.to_string(),
            started: Instant::now(),
            stdout,
            stderr,
            inner: AsyncMutex::new(ProcInner {
                child: Some(child),
                status: ProcStatus::Running,
            }),
        });
        self.procs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(proc);
        Ok((id, u64::from(pid)))
    }

    async fn refresh(&self) {
        let procs: Vec<Arc<Proc>> = {
            let guard = self.procs.lock().unwrap_or_else(|p| p.into_inner());
            guard.iter().cloned().collect()
        };
        for proc in procs {
            let mut inner = proc.inner.lock().await;
            if let ProcStatus::Running = inner.status {
                if let Some(child) = inner.child.as_mut() {
                    match child.try_wait() {
                        Ok(Some(status)) => {
                            inner.status = ProcStatus::Exited(status.code());
                            inner.child = None;
                        }
                        Ok(None) => {}
                        Err(err) => {
                            inner.status = ProcStatus::Failed(err.to_string());
                            inner.child = None;
                        }
                    }
                }
            }
        }
    }

    async fn list(&self) -> String {
        self.refresh().await;
        let procs: Vec<Arc<Proc>> = {
            let guard = self.procs.lock().unwrap_or_else(|p| p.into_inner());
            guard.iter().cloned().collect()
        };
        if procs.is_empty() {
            return "No background processes.".into();
        }
        let mut out = String::from("ID           STATUS          ELAPSED  COMMAND\n");
        for proc in procs {
            let inner = proc.inner.lock().await;
            out.push_str(&format!(
                "{:<12} {:<15} {:>6.1}s  {}\n",
                proc.id,
                inner.status.label(),
                proc.started.elapsed().as_secs_f64(),
                proc.command
            ));
        }
        out
    }

    async fn output(&self, id: &str, lines: usize) -> Result<String> {
        self.refresh().await;
        let proc = self.find(id)?;
        let inner = proc.inner.lock().await;
        let stdout = read_bounded(&proc.stdout);
        let stderr = read_bounded(&proc.stderr);
        let mut body = String::new();
        body.push_str(&format!(
            "[{}] {} ({})\n",
            proc.id,
            inner.status.label(),
            proc.command
        ));
        if !stdout.trim().is_empty() {
            body.push_str("--- stdout ---\n");
            body.push_str(&tail_lines(&stdout, lines));
            if !body.ends_with('\n') {
                body.push('\n');
            }
        }
        if !stderr.trim().is_empty() {
            body.push_str("--- stderr ---\n");
            body.push_str(&tail_lines(&stderr, lines));
            if !body.ends_with('\n') {
                body.push('\n');
            }
        }
        if stdout.trim().is_empty() && stderr.trim().is_empty() {
            body.push_str("(no output yet)");
        }
        Ok(body)
    }

    async fn kill(&self, id: &str) -> Result<String> {
        let proc = self.find(id)?;
        let mut inner = proc.inner.lock().await;
        match inner.status {
            ProcStatus::Running => {}
            _ => return Ok(format!("{} is already {}", proc.id, inner.status.label())),
        }
        let Some(mut child) = inner.child.take() else {
            return Ok(format!("{} has no running child", proc.id));
        };
        let _ = child.start_kill();
        let status =
            match tokio::time::timeout(std::time::Duration::from_secs(5), child.wait()).await {
                Ok(Ok(status)) => ProcStatus::Exited(status.code()),
                Ok(Err(err)) => ProcStatus::Failed(err.to_string()),
                Err(_) => {
                    let _ = child.kill().await;
                    ProcStatus::Failed("timed out waiting after kill".into())
                }
            };
        let label = status.label();
        inner.status = status;
        Ok(format!("{} stopped ({})", proc.id, label))
    }

    fn find(&self, id: &str) -> Result<Arc<Proc>> {
        let guard = self.procs.lock().unwrap_or_else(|p| p.into_inner());
        guard
            .iter()
            .find(|proc| proc.id == id)
            .cloned()
            .ok_or_else(|| anyhow!("unknown process id '{id}'"))
    }
}

fn spawn_reader<R>(mut stream: R, buffer: Arc<Mutex<Vec<u8>>>)
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut chunk = [0u8; 8192];
        loop {
            match stream.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let mut buf = buffer.lock().unwrap_or_else(|p| p.into_inner());
                    buf.extend_from_slice(&chunk[..n]);
                    if buf.len() > OUTPUT_LIMIT {
                        let excess = buf.len() - OUTPUT_LIMIT;
                        buf.drain(..excess);
                    }
                }
            }
        }
    });
}

fn read_bounded(buffer: &Arc<Mutex<Vec<u8>>>) -> String {
    let buf = buffer.lock().unwrap_or_else(|p| p.into_inner());
    String::from_utf8_lossy(&buf).to_string()
}

/// Keep the last `lines` lines of a stream, preserving partial trailing text.
fn tail_lines(text: &str, lines: usize) -> String {
    let lines = lines.clamp(1, 2000);
    let mut tail: VecDeque<&str> = VecDeque::new();
    for line in text.lines() {
        if tail.len() == lines {
            tail.pop_front();
        }
        tail.push_back(line);
    }
    tail.into_iter().collect::<Vec<_>>().join("\n")
}

/// Process-wide manager so the tool can be called from any turn.
pub fn manager() -> &'static ProcessManager {
    static MANAGER: OnceLock<ProcessManager> = OnceLock::new();
    MANAGER.get_or_init(ProcessManager::new)
}

pub struct ProcessTool;

#[async_trait]
impl Tool for ProcessTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema::new(
            "process",
            "Manage long-running background commands. Use action=start to launch a dev server or \
             watcher, action=list to see tracked processes, action=output to read recent stdout/\
             stderr, and action=kill to stop one. Output is capped at 256 KiB per stream and at \
             most 8 processes are tracked.",
            object_schema(
                json!({
                    "action": {
                        "type": "string",
                        "enum": ["start", "list", "output", "kill"],
                        "description": "Operation to perform."
                    },
                    "command": {"type": "string", "description": "Shell command for action=start."},
                    "workdir": {"type": "string", "description": "Working directory for action=start (default: workspace)."},
                    "id": {"type": "string", "description": "Process id for action=output or action=kill."},
                    "lines": {"type": "integer", "description": "Tail line count for action=output (default 50, max 2000).", "minimum": 1}
                }),
                &["action"],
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

impl ProcessTool {
    async fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolResult> {
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("action is required"))?;
        let manager = manager();
        match action {
            "start" => {
                let command = args
                    .get("command")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow!("command is required for action=start"))?
                    .trim();
                if command.is_empty() {
                    return Err(anyhow!("command must not be empty"));
                }
                // Starting a background server deserves the same approval
                // policy as terminal; it can outlive the turn.
                let danger = super::terminal::dangerous_command(command);
                let needs_approval = match ctx.approval_mode() {
                    ApprovalMode::Never => false,
                    ApprovalMode::All => true,
                    ApprovalMode::Dangerous => danger.is_some(),
                };
                if needs_approval
                    && !ctx.approve(&format!(
                        "Start this command in the background{}?\n  {command}\n[y/N] ",
                        danger
                            .map(|r| format!(" ({r})"))
                            .unwrap_or_else(|| " (approval mode is 'all')".into())
                    ))
                {
                    return Err(anyhow!(
                        "command rejected by approval policy (chat: /yolo on to auto-approve; CLI: --yolo)"
                    ));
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
                let (id, pid) = manager.start(command, workdir).await?;
                Ok(ToolResult::ok(format!(
                    "Started {id} (pid {pid}): {command}\nUse action=output with id={id} to read it."
                )))
            }
            "list" => Ok(ToolResult::ok(manager.list().await)),
            "output" => {
                let id = args
                    .get("id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow!("id is required for action=output"))?;
                let lines = args.get("lines").and_then(Value::as_u64).unwrap_or(50) as usize;
                Ok(ToolResult::ok(manager.output(id, lines).await?))
            }
            "kill" => {
                let id = args
                    .get("id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow!("id is required for action=kill"))?;
                Ok(ToolResult::ok(manager.kill(id).await?))
            }
            other => Err(anyhow!(
                "unknown action '{other}' — use start, list, output or kill"
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn wait_for_output(manager: &ProcessManager, id: &str, needle: &str) -> String {
        for _ in 0..100 {
            let out = manager.output(id, 50).await.unwrap();
            if out.contains(needle) {
                return out;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("output never contained {needle:?}");
    }

    #[tokio::test]
    async fn starts_reads_and_reports_exit() {
        let manager = ProcessManager::new();
        let command = if cfg!(windows) {
            "Write-Output hello; [Console]::Error.WriteLine('oops'); exit 3"
        } else {
            "echo hello; echo oops >&2; exit 3"
        };
        let (id, pid) = manager.start(command, std::env::temp_dir()).await.unwrap();
        assert!(pid > 0);
        wait_for_output(&manager, &id, "hello").await;
        wait_for_output(&manager, &id, "oops").await;
        // Windows CI can take several seconds to reap the child; poll up
        // to ten seconds before declaring the exit status missing.
        let mut list = manager.list().await;
        for _ in 0..500 {
            if list.contains("exited(3)") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            list = manager.list().await;
        }
        assert!(list.contains(&id));
        assert!(list.contains("exited(3)"), "{list}");
        assert!(manager.output(&id, 10).await.unwrap().contains("hello"));
    }

    #[tokio::test]
    async fn kills_a_running_process() {
        let manager = ProcessManager::new();
        let command = if cfg!(windows) {
            "Start-Sleep -Seconds 30"
        } else {
            "sleep 30"
        };
        let (id, _) = manager.start(command, std::env::temp_dir()).await.unwrap();
        assert!(manager.list().await.contains("running"));
        let stopped = manager.kill(&id).await.unwrap();
        assert!(stopped.contains("stopped"), "{stopped}");
        assert!(!manager.list().await.contains("running"));
        assert!(manager.output(&id, 10).await.unwrap().contains("exited"));
    }

    #[tokio::test]
    async fn unknown_ids_and_empty_lists_are_clear() {
        let manager = ProcessManager::new();
        assert!(manager.list().await.contains("No background processes"));
        assert!(manager.output("proc_missing", 10).await.is_err());
        assert!(manager.kill("proc_missing").await.is_err());
    }
}
