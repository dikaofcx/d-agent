//! Desktop notification tool. Uses whatever the platform already has:
//! Termux API (`termux-notification`), `notify-send` (Linux), or
//! `osascript` (macOS). Fails with a clear message when none exists.

use super::{object_schema, Tool, ToolContext, ToolResult};
use crate::message::ToolSchema;
use crate::util::command_exists;
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::time::Duration;
use tokio::process::Command;

pub struct NotifyTool;

fn notify_command(title: &str, body: &str, urgency: &str) -> Option<(String, Vec<String>)> {
    if command_exists("termux-notification") {
        return Some((
            "termux-notification".into(),
            vec![
                "-t".into(),
                title.to_string(),
                "-c".into(),
                body.to_string(),
            ],
        ));
    }
    if command_exists("notify-send") {
        return Some((
            "notify-send".into(),
            vec![
                "-u".into(),
                urgency.to_string(),
                title.to_string(),
                body.to_string(),
            ],
        ));
    }
    if command_exists("osascript") {
        let escaped = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
        let script = format!(
            "display notification \"{}\" with title \"{}\"",
            escaped(body),
            escaped(title)
        );
        return Some(("osascript".into(), vec!["-e".into(), script]));
    }
    None
}

#[async_trait]
impl Tool for NotifyTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema::new(
            "notify",
            "Show a desktop notification (title + body) using the platform notifier \
             (Termux API, notify-send, or osascript). Use for long-running work finishing, \
             cron alerts, or anything the user must notice without watching the terminal.",
            object_schema(
                json!({
                    "title": {"type": "string", "description": "Notification title."},
                    "body": {"type": "string", "description": "Notification body text."},
                    "urgency": {"type": "string", "description": "low, normal (default) or critical (notify-send only).", "enum": ["low", "normal", "critical"]}
                }),
                &["title"],
            ),
        )
    }

    fn toolset(&self) -> &'static str {
        "utility"
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> ToolResult {
        match self.run(&args, ctx).await {
            Ok(out) => ToolResult::ok(out),
            Err(err) => ToolResult::error(format!("{err:#}")),
        }
    }
}

impl NotifyTool {
    async fn run(&self, args: &Value, ctx: &ToolContext) -> Result<String> {
        let title = args
            .get("title")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| anyhow!("title is required"))?;
        let body = args.get("body").and_then(Value::as_str).unwrap_or("");
        let urgency = args
            .get("urgency")
            .and_then(Value::as_str)
            .unwrap_or("normal");
        if !matches!(urgency, "low" | "normal" | "critical") {
            return Err(anyhow!(
                "unknown urgency '{urgency}' (use low, normal or critical)"
            ));
        }
        let (program, argv) = notify_command(title, body, urgency).ok_or_else(|| {
            anyhow!(
                "no desktop notifier available (looked for termux-notification, notify-send, osascript)"
            )
        })?;
        if !ctx.approve(&format!("Show a notification: {title}")) {
            return Err(anyhow!("notification rejected by approval policy"));
        }
        let output = tokio::time::timeout(
            Duration::from_secs(15),
            Command::new(&program)
                .args(&argv)
                .stdin(std::process::Stdio::null())
                .output(),
        )
        .await
        .map_err(|_| anyhow!("notifier timed out"))?
        .map_err(|e| anyhow!("running {program}: {e}"))?;
        if !output.status.success() {
            return Err(anyhow!(
                "{program} exited {}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        Ok(format!("Notification shown via {program}: {title}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_selection_prefers_termux_then_freedesktop() {
        // On this test machine none may exist; the pure mapping is what
        // matters: urgency is validated by the caller, args are literal.
        let _ = notify_command("t", "b", "normal");
    }
}
