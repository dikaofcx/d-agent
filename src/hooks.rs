//! Lifecycle hooks: user shell commands fired at well-known agent events.
//!
//! Each hook command runs through `sh -c` (or `cmd /C` on Windows) with a
//! JSON payload describing the event on stdin. Hooks are fire-and-observe:
//! output is captured for diagnostics, a non-zero exit or timeout is reported
//! but never aborts the agent turn.

use anyhow::Result;
use serde_json::{json, Value};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

#[derive(Debug, Clone)]
pub struct HookOutcome {
    pub command: String,
    pub ok: bool,
    pub detail: String,
}

/// Build the standard event payload.
pub fn payload(event: &str, session_id: &str, provider: &str, model: &str) -> Value {
    json!({
        "event": event,
        "session_id": session_id,
        "provider": provider,
        "model": model,
        "timestamp": chrono::Utc::now().to_rfc3339(),
    })
}

/// Run every command for an event. An empty command list returns instantly.
pub async fn fire(
    commands: &[String],
    event: &str,
    payload: &Value,
    timeout: Duration,
) -> Vec<HookOutcome> {
    let mut outcomes = Vec::new();
    for command in commands {
        if command.trim().is_empty() {
            continue;
        }
        outcomes.push(run_one(command, event, payload, timeout).await);
    }
    outcomes
}

async fn run_one(command: &str, event: &str, payload: &Value, timeout: Duration) -> HookOutcome {
    let mut child = match shell_command(command).spawn() {
        Ok(child) => child,
        Err(err) => {
            return HookOutcome {
                command: command.to_string(),
                ok: false,
                detail: format!("hook {event} failed to spawn: {err}"),
            }
        }
    };

    if let Some(mut stdin) = child.stdin.take() {
        let body = serde_json::to_string(payload).unwrap_or_else(|_| "{}".into());
        if let Err(err) = stdin.write_all(body.as_bytes()).await {
            return HookOutcome {
                command: command.to_string(),
                ok: false,
                detail: format!("hook {event} failed writing stdin: {err}"),
            };
        }
        // Dropping stdin closes the pipe so the hook can observe EOF.
    }

    let result = tokio::time::timeout(timeout, child.wait_with_output()).await;
    match result {
        Err(_) => HookOutcome {
            command: command.to_string(),
            ok: false,
            detail: format!("hook {event} timed out after {}s", timeout.as_secs()),
        },
        Ok(Err(err)) => HookOutcome {
            command: command.to_string(),
            ok: false,
            detail: format!("hook {event} failed: {err}"),
        },
        Ok(Ok(output)) => {
            let mut detail = String::from_utf8_lossy(&output.stdout).trim().to_string();
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            if !stderr.is_empty() {
                if !detail.is_empty() {
                    detail.push_str(" | ");
                }
                detail.push_str(&stderr);
            }
            let ok = output.status.success();
            if !ok && detail.is_empty() {
                detail = format!("exit code {}", output.status.code().unwrap_or(-1));
            }
            HookOutcome {
                command: command.to_string(),
                ok,
                detail: truncate(&detail, 400),
            }
        }
    }
}

fn shell_command(command: &str) -> Command {
    #[cfg(target_family = "unix")]
    {
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg(command);
        cmd.stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        cmd
    }
    #[cfg(target_family = "windows")]
    {
        let mut cmd = Command::new("cmd");
        cmd.arg("/C").arg(command);
        cmd.stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        cmd
    }
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let cut: String = text.chars().take(max).collect();
    format!("{cut}…")
}

/// Format outcomes for a status/notice line. `Ok(())` when nothing failed.
pub fn summarize(event: &str, outcomes: &[HookOutcome]) -> Result<()> {
    let failures: Vec<_> = outcomes.iter().filter(|o| !o.ok).collect();
    if failures.is_empty() {
        return Ok(());
    }
    let lines = failures
        .iter()
        .map(|o| format!("  • {} — {}", o.command, o.detail))
        .collect::<Vec<_>>()
        .join("\n");
    anyhow::bail!("hook(s) failed for {event}:\n{lines}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn sample() -> Value {
        super::payload("turn_end", "ses_test", "prov", "model")
    }
    #[tokio::test]
    async fn runs_commands_and_feeds_payload() {
        // Prints the event name parsed from stdin to prove the payload arrived.
        // Unix pipes need `tr`/`grep`; cmd has neither, so Windows matches the
        // raw JSON line with `findstr`.
        let command = if cfg!(windows) {
            "findstr /C:\"turn_end\""
        } else {
            "tr ',\"{}' '\\n' | grep -o 'turn_end' | head -1"
        };
        let commands = vec![command.to_string()];
        let outcomes = fire(&commands, "turn_end", &sample(), Duration::from_secs(5)).await;
        assert_eq!(outcomes.len(), 1);
        assert!(outcomes[0].ok, "outcome: {:?}", outcomes[0].detail);
        assert!(
            outcomes[0].detail.contains("turn_end"),
            "{:?}",
            outcomes[0].detail
        );
    }

    #[tokio::test]
    async fn non_zero_exit_is_reported_not_fatal() {
        let commands = vec!["exit 3".to_string()];
        let outcomes = fire(&commands, "turn_end", &sample(), Duration::from_secs(5)).await;
        assert!(!outcomes[0].ok);
        assert!(outcomes[0].detail.contains("exit code 3"));
        summarize("turn_end", &outcomes).unwrap_err();
    }

    #[tokio::test]
    async fn timeout_is_reported() {
        // `sleep` is not a cmd builtin; ping blocks on every supported platform.
        let command = if cfg!(windows) {
            "ping -n 10 127.0.0.1 > nul"
        } else {
            "sleep 5"
        };
        let commands = vec![command.to_string()];
        let outcomes = fire(
            &commands,
            "session_start",
            &sample(),
            Duration::from_millis(120),
        )
        .await;
        assert!(!outcomes[0].ok);
        assert!(
            outcomes[0].detail.contains("timed out"),
            "{:?}",
            outcomes[0].detail
        );
    }

    #[tokio::test]
    async fn empty_and_blank_commands_are_skipped() {
        let commands = vec![String::new(), "   ".to_string()];
        let outcomes = fire(&commands, "turn_end", &sample(), Duration::from_secs(5)).await;
        assert!(outcomes.is_empty());
        summarize("turn_end", &outcomes).unwrap();
    }

    #[test]
    fn payload_is_valid_json() {
        let value = sample();
        assert_eq!(value["event"], "turn_end");
        assert_eq!(value["session_id"], "ses_test");
        assert!(value["timestamp"].as_str().unwrap().contains('T'));
    }
}
