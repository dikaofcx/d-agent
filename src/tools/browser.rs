//! Headless browser tool backed by a locally installed Chromium-family
//! binary (`chromium`, `chromium-browser`, `google-chrome`). No embedded
//! browser engine and no Playwright download: the agent shells out to the
//! browser the machine already has, in `--headless=new` dump-dom /
//! screenshot modes. Hermes drives a full CDP browser via its cloud
//! browser backend; this is the local, zero-dependency equivalent for the
//! common cases (read a JS-rendered page, capture a screenshot).

use super::{object_schema, resolve_path, Tool, ToolContext, ToolResult};
use crate::message::ToolSchema;
use crate::util::{command_exists, html_to_text, truncate_chars};
use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::time::Duration;
use tokio::process::Command;

pub struct BrowserTool;

const CANDIDATES: &[&str] = &["chromium", "chromium-browser", "google-chrome", "chrome"];

fn browser_binary() -> Option<&'static str> {
    CANDIDATES.iter().copied().find(|name| command_exists(name))
}

#[async_trait]
impl Tool for BrowserTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema::new(
            "browser",
            "Drive a headless Chromium browser. mode=text dumps the rendered DOM and returns \
             readable text (JS pages included); mode=screenshot saves a PNG. Requires a local \
             chromium/chrome binary.",
            object_schema(
                json!({
                    "url": {"type": "string", "description": "http(s) URL to open."},
                    "mode": {"type": "string", "description": "text (default) or screenshot.", "enum": ["text", "screenshot"]},
                    "path": {"type": "string", "description": "Screenshot destination (default: screenshot.png in cwd)."},
                    "timeout_secs": {"type": "integer", "description": "Page load budget in seconds (default 30, max 120).", "minimum": 1}
                }),
                &["url"],
            ),
        )
    }

    fn toolset(&self) -> &'static str {
        "web"
    }

    fn read_only(&self) -> bool {
        false
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> ToolResult {
        match self.run(&args, ctx).await {
            Ok(out) => out,
            Err(err) => ToolResult::error(format!("{err:#}")),
        }
    }
}

impl BrowserTool {
    async fn run(&self, args: &Value, ctx: &ToolContext) -> Result<ToolResult> {
        let url = args
            .get("url")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("url is required"))?
            .trim()
            .to_string();
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return Err(anyhow!("only http:// and https:// URLs are supported"));
        }
        let mode = args
            .get("mode")
            .and_then(Value::as_str)
            .unwrap_or("text")
            .to_ascii_lowercase();
        let binary = browser_binary().ok_or_else(|| {
            anyhow!(
                "no chromium-family browser found on PATH (looked for {}); install chromium or use web_fetch",
                CANDIDATES.join(", ")
            )
        })?;
        let timeout_secs = args
            .get("timeout_secs")
            .and_then(Value::as_u64)
            .unwrap_or(30)
            .clamp(1, 120);

        let mut argv: Vec<String> = vec![
            "--headless=new".into(),
            "--no-sandbox".into(),
            "--disable-gpu".into(),
            "--hide-scrollbars".into(),
            format!("--virtual-time-budget={}", timeout_secs * 1000),
        ];
        let screenshot_path = if mode == "screenshot" {
            let target = match args.get("path").and_then(Value::as_str) {
                Some(p) if !p.trim().is_empty() => resolve_path(&ctx.cwd, p)?,
                _ => ctx.cwd.join("screenshot.png"),
            };
            argv.push(format!("--screenshot={}", target.display()));
            argv.push("--window-size=1280,900".into());
            Some(target)
        } else if mode == "text" {
            argv.push("--dump-dom".into());
            None
        } else {
            return Err(anyhow!("unknown mode '{mode}' (use text or screenshot)"));
        };
        argv.push(url.clone());

        if screenshot_path.is_some()
            && !ctx.approve(&format!(
                "Open {url} in a headless browser and save a screenshot?"
            ))
        {
            return Err(anyhow!("browser screenshot rejected by approval policy"));
        }

        let output = tokio::time::timeout(
            Duration::from_secs(timeout_secs + 15),
            Command::new(binary)
                .args(&argv)
                .kill_on_drop(true)
                .stdin(std::process::Stdio::null())
                .output(),
        )
        .await
        .map_err(|_| anyhow!("browser timed out after {}s", timeout_secs + 15))?
        .with_context(|| format!("running {binary}"))?;

        if mode == "screenshot" {
            let target = screenshot_path.unwrap();
            if target.exists() {
                let size = std::fs::metadata(&target).map(|m| m.len()).unwrap_or(0);
                return Ok(ToolResult::ok(format!(
                    "Saved screenshot of {url} to {} ({size} bytes)",
                    target.display()
                )));
            }
            return Ok(ToolResult::error(format!(
                "browser exited {} without writing a screenshot. stderr: {}",
                output.status,
                truncate_chars(&String::from_utf8_lossy(&output.stderr), 800)
            )));
        }
        let dom = String::from_utf8_lossy(&output.stdout).to_string();
        if dom.trim().is_empty() {
            return Ok(ToolResult::error(format!(
                "browser returned no DOM for {url} (exit {}). stderr: {}",
                output.status,
                truncate_chars(&String::from_utf8_lossy(&output.stderr), 800)
            )));
        }
        let text = html_to_text(&dom);
        Ok(ToolResult::ok(format!(
            "[{url} via {binary} headless]\n{}",
            truncate_chars(&text, 30_000)
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidates_are_named() {
        assert!(CANDIDATES.contains(&"chromium"));
        assert!(CANDIDATES.contains(&"google-chrome"));
    }
}
