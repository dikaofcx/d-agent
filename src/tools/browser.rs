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

pub struct BrowserTool {
    session: tokio::sync::Mutex<Option<BrowserSession>>,
}

const CANDIDATES: &[&str] = &["chromium", "chromium-browser", "google-chrome", "chrome"];

fn browser_binary() -> Option<&'static str> {
    CANDIDATES.iter().copied().find(|name| command_exists(name))
}

#[async_trait]
impl Tool for BrowserTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema::new(
            "browser",
            "Drive a headless Chromium browser. Legacy mode=text dumps the rendered DOM; \
             mode=screenshot saves a PNG. With action, uses CDP (navigate/text/screenshot/\
             evaluate/click/type) against media.browser_cdp_url or a locally spawned \
             Chromium. Requires a local chromium/chrome binary unless a CDP URL is set.",
            object_schema(
                json!({
                    "url": {"type": "string", "description": "http(s) URL to open."},
                    "mode": {"type": "string", "description": "text (default) or screenshot.", "enum": ["text", "screenshot"]},
                    "path": {"type": "string", "description": "Screenshot destination (default: screenshot.png in cwd)."},
                    "timeout_secs": {"type": "integer", "description": "Page load budget in seconds (default 30, max 120).", "minimum": 1},
                    "action": {"type": "string", "description": "CDP action: navigate, text, screenshot, evaluate, click, type.", "enum": ["navigate", "text", "screenshot", "evaluate", "click", "type"]},
                    "selector": {"type": "string", "description": "CSS selector for click/type actions."},
                    "text": {"type": "string", "description": "Text to type (type action)."},
                    "expression": {"type": "string", "description": "JavaScript expression (evaluate action; needs approval)."}
                }),
                &[],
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
        if args.get("action").is_some() {
            return self.run_cdp(args, ctx).await;
        }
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

// ------------------------------------------------------------- CDP mode

type CdpSocket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

struct CdpClient {
    socket: CdpSocket,
    next_id: u64,
}

fn ws_url_from_version(value: &Value) -> Option<String> {
    value
        .get("webSocketDebuggerUrl")
        .and_then(Value::as_str)
        .map(str::to_string)
}

impl CdpClient {
    async fn call(
        &mut self,
        method: &str,
        params: Value,
        session_id: Option<&str>,
    ) -> Result<Value> {
        use futures::{SinkExt, StreamExt};
        self.next_id += 1;
        let id = self.next_id;
        let mut payload = json!({"id": id, "method": method, "params": params});
        if let Some(session) = session_id {
            payload["sessionId"] = json!(session);
        }
        self.socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                payload.to_string().into(),
            ))
            .await
            .map_err(|e| anyhow!("CDP send {method}: {e}"))?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(anyhow!("CDP {method} timed out"));
            }
            let message = tokio::time::timeout(remaining, self.socket.next())
                .await
                .map_err(|_| anyhow!("CDP {method} timed out"))?
                .ok_or_else(|| anyhow!("CDP websocket closed during {method}"))?
                .map_err(|e| anyhow!("CDP read during {method}: {e}"))?;
            let tokio_tungstenite::tungstenite::Message::Text(text) = message else {
                continue;
            };
            let Ok(value) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            if value.get("id").and_then(Value::as_u64) != Some(id) {
                continue;
            }
            if let Some(error) = value.get("error") {
                return Err(anyhow!("CDP {method} failed: {error}"));
            }
            return Ok(value.get("result").cloned().unwrap_or(Value::Null));
        }
    }

    async fn wait_for_load(&mut self, timeout: Duration) {
        use futures::StreamExt;
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return;
            }
            let next = tokio::time::timeout(remaining, self.socket.next()).await;
            let Ok(Some(Ok(message))) = next else {
                return;
            };
            let tokio_tungstenite::tungstenite::Message::Text(text) = message else {
                continue;
            };
            let Ok(value) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            if value.get("method").and_then(Value::as_str) == Some("Page.loadEventFired") {
                return;
            }
        }
    }

    async fn evaluate(&mut self, session: &str, expression: &str) -> Result<Value> {
        let result = self
            .call(
                "Runtime.evaluate",
                json!({"expression": expression, "returnByValue": true, "awaitPromise": true}),
                Some(session),
            )
            .await?;
        if let Some(exception) = result.get("exceptionDetails") {
            let text = exception
                .pointer("/exception/description")
                .or_else(|| exception.get("text"))
                .and_then(Value::as_str)
                .unwrap_or("page evaluation failed");
            return Err(anyhow!("page evaluation failed: {text}"));
        }
        Ok(result
            .pointer("/result/value")
            .cloned()
            .unwrap_or(Value::Null))
    }
}

async fn free_port() -> Result<u16> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")
        .map_err(|e| anyhow!("binding a free port for Chromium: {e}"))?;
    let port = listener.local_addr()?.port();
    drop(listener);
    Ok(port)
}

async fn wait_for_devtools(port: u16, timeout: Duration) -> Result<String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()?;
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if tokio::time::Instant::now() >= deadline {
            return Err(anyhow!(
                "Chromium did not expose DevTools on port {port} within {}s",
                timeout.as_secs()
            ));
        }
        match client
            .get(format!("http://127.0.0.1:{port}/json/version"))
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => {
                if let Ok(value) = resp.json::<Value>().await {
                    if let Some(url) = ws_url_from_version(&value) {
                        return Ok(url);
                    }
                }
            }
            _ => {}
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// One live CDP browser session, kept across tool calls for the life of
/// the agent (the registry owns one BrowserTool per Agent). Navigation
/// state therefore survives between `navigate` and `text`/`click` calls,
/// like a real browser tab.
struct BrowserSession {
    // Held only for its Drop/kill_on_drop lifetime; never read directly.
    #[allow(dead_code)]
    child: Option<tokio::process::Child>,
    cdp: CdpClient,
    session_id: String,
}

impl Default for BrowserTool {
    fn default() -> Self {
        Self {
            session: tokio::sync::Mutex::new(None),
        }
    }
}

impl BrowserTool {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the live session, spawning/connecting on first use (or
    /// after the previous browser died).
    async fn ensure_session(
        &self,
        cfg: &crate::config::Config,
    ) -> Result<tokio::sync::MutexGuard<'_, Option<BrowserSession>>> {
        let mut guard = self.session.lock().await;
        if guard.is_some() {
            return Ok(guard);
        }
        *guard = Some(self.open_session(cfg).await?);
        Ok(guard)
    }

    async fn open_session(&self, cfg: &crate::config::Config) -> Result<BrowserSession> {
        let mut child: Option<tokio::process::Child> = None;
        let ws_url = match cfg
            .media
            .browser_cdp_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(url) => url.to_string(),
            None => {
                let binary = browser_binary().ok_or_else(|| {
                    anyhow!(
                        "no chromium-family browser found on PATH (looked for {}); install chromium, use web_fetch, or set media.browser_cdp_url",
                        CANDIDATES.join(", ")
                    )
                })?;
                let port = free_port().await?;
                let spawned = Command::new(binary)
                    .args([
                        "--headless=new",
                        "--no-sandbox",
                        "--disable-gpu",
                        "--hide-scrollbars",
                        &format!("--remote-debugging-port={port}"),
                        "--remote-debugging-address=127.0.0.1",
                        "about:blank",
                    ])
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .kill_on_drop(true)
                    .spawn()
                    .with_context(|| format!("spawning {binary}"))?;
                child = Some(spawned);
                wait_for_devtools(port, Duration::from_secs(20)).await?
            }
        };
        let (socket, _) = tokio_tungstenite::connect_async(&ws_url)
            .await
            .map_err(|e| anyhow!("connecting to DevTools at {ws_url}: {e}"))?;
        let mut cdp = CdpClient { socket, next_id: 0 };
        let target = cdp
            .call("Target.createTarget", json!({"url": "about:blank"}), None)
            .await?;
        let target_id = target
            .get("targetId")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("Target.createTarget returned no targetId: {target}"))?
            .to_string();
        let attached = cdp
            .call(
                "Target.attachToTarget",
                json!({"targetId": target_id, "flatten": true}),
                None,
            )
            .await?;
        let session_id = attached
            .get("sessionId")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("Target.attachToTarget returned no sessionId: {attached}"))?
            .to_string();
        cdp.call("Page.enable", json!({}), Some(&session_id))
            .await?;
        cdp.call("Runtime.enable", json!({}), Some(&session_id))
            .await?;
        Ok(BrowserSession {
            child,
            cdp,
            session_id,
        })
    }

    async fn run_cdp(&self, args: &Value, ctx: &ToolContext) -> Result<ToolResult> {
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("text")
            .to_ascii_lowercase();
        let timeout_secs = args
            .get("timeout_secs")
            .and_then(Value::as_u64)
            .unwrap_or(30)
            .clamp(1, 120);
        // The session lock is held by run_cdp_inner via ensure_session;
        // the outer timeout drops the future and thus the guard.
        match tokio::time::timeout(
            Duration::from_secs(timeout_secs + 30),
            self.run_cdp_inner(args, ctx, &action),
        )
        .await
        {
            Ok(result) => result,
            Err(_) => Err(anyhow!("browser CDP action timed out")),
        }
    }

    async fn run_cdp_inner(
        &self,
        args: &Value,
        ctx: &ToolContext,
        action: &str,
    ) -> Result<ToolResult> {
        let mut guard = self.ensure_session(&ctx.cfg).await?;
        let session = guard.as_mut().expect("session just ensured");
        let session_id = session.session_id.clone();
        let cdp = &mut session.cdp;

        let url_arg = args
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(url) = url_arg {
            if !(url.starts_with("http://") || url.starts_with("https://") || url == "about:blank")
            {
                return Err(anyhow!("only http:// and https:// URLs are supported"));
            }
            cdp.call("Page.navigate", json!({"url": url}), Some(&session_id))
                .await?;
            cdp.wait_for_load(Duration::from_secs(15)).await;
        }

        let result = match action {
            "navigate" => {
                let Some(url) = url_arg else {
                    return Err(anyhow!("navigate requires a url"));
                };
                let title = cdp
                    .evaluate(&session_id, "document.title")
                    .await?
                    .as_str()
                    .unwrap_or("")
                    .to_string();
                ToolResult::ok(format!("Navigated to {url} (title: {title})"))
            }
            "text" => {
                let value = cdp
                    .evaluate(&session_id, "document.body ? document.body.innerText : ''")
                    .await?;
                let text = value.as_str().unwrap_or("").to_string();
                if text.trim().is_empty() {
                    ToolResult::error(
                        "page text is empty — navigate to a URL first (browser sessions persist across calls)",
                    )
                } else {
                    ToolResult::ok(truncate_chars(&text, 30_000))
                }
            }
            "screenshot" => {
                let target_path = match args.get("path").and_then(Value::as_str) {
                    Some(p) if !p.trim().is_empty() => resolve_path(&ctx.cwd, p)?,
                    _ => ctx.cwd.join("screenshot.png"),
                };
                if !ctx.approve(&format!(
                    "Capture a browser screenshot to {}?",
                    target_path.display()
                )) {
                    return Err(anyhow!("browser screenshot rejected by approval policy"));
                }
                let shot = cdp
                    .call(
                        "Page.captureScreenshot",
                        json!({"format": "png"}),
                        Some(&session_id),
                    )
                    .await?;
                let data = shot
                    .get("data")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow!("captureScreenshot returned no data"))?;
                let bytes = super::media::base64_decode(data)?;
                if let Some(parent) = target_path.parent() {
                    std::fs::create_dir_all(parent).ok();
                }
                std::fs::write(&target_path, &bytes)
                    .with_context(|| format!("writing {}", target_path.display()))?;
                ToolResult::ok(format!(
                    "Saved screenshot ({} bytes) to {}",
                    bytes.len(),
                    target_path.display()
                ))
            }
            "evaluate" => {
                let expression = args
                    .get("expression")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| anyhow!("evaluate requires an expression"))?;
                if !ctx.approve(&format!(
                    "Evaluate JavaScript in the browser: {}?",
                    truncate_chars(expression, 200)
                )) {
                    return Err(anyhow!("browser evaluate rejected by approval policy"));
                }
                let value = cdp.evaluate(&session_id, expression).await?;
                match value.as_str() {
                    Some(text) => ToolResult::ok(truncate_chars(text, 30_000)),
                    None => ToolResult::ok(truncate_chars(&value.to_string(), 30_000)),
                }
            }
            "click" => {
                let selector = args
                    .get("selector")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| anyhow!("click requires a selector"))?;
                if !ctx.approve(&format!("Click selector '{selector}' in the browser?")) {
                    return Err(anyhow!("browser click rejected by approval policy"));
                }
                let expr = format!(
                    "(() => {{ const el = document.querySelector({}); if (!el) return false; el.scrollIntoView(); el.click(); return true; }})()",
                    serde_json::to_string(selector)?
                );
                let clicked = cdp.evaluate(&session_id, &expr).await?;
                if clicked.as_bool() == Some(true) {
                    ToolResult::ok(format!("Clicked '{selector}'"))
                } else {
                    ToolResult::error(format!("no element matches selector '{selector}'"))
                }
            }
            "type" => {
                let selector = args
                    .get("selector")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| anyhow!("type requires a selector"))?;
                let text = args
                    .get("text")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow!("type requires text"))?;
                if !ctx.approve(&format!("Type into selector '{selector}' in the browser?")) {
                    return Err(anyhow!("browser type rejected by approval policy"));
                }
                let focus = format!(
                    "(() => {{ const el = document.querySelector({}); if (!el) return false; el.focus(); return true; }})()",
                    serde_json::to_string(selector)?
                );
                let focused = cdp.evaluate(&session_id, &focus).await?;
                if focused.as_bool() != Some(true) {
                    return Ok(ToolResult::error(format!(
                        "no element matches selector '{selector}'"
                    )));
                }
                cdp.call("Input.insertText", json!({"text": text}), Some(&session_id))
                    .await?;
                ToolResult::ok(format!(
                    "Typed {} char(s) into '{selector}'",
                    text.chars().count()
                ))
            }
            other => {
                return Err(anyhow!(
                    "unknown browser action '{other}' (use navigate, text, screenshot, evaluate, click or type)"
                ));
            }
        };
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn devtools_version_url_is_extracted() {
        let value = serde_json::json!({
            "Browser": "Chrome/159",
            "webSocketDebuggerUrl": "ws://127.0.0.1:9222/devtools/browser/abc"
        });
        assert_eq!(
            ws_url_from_version(&value).as_deref(),
            Some("ws://127.0.0.1:9222/devtools/browser/abc")
        );
        assert!(ws_url_from_version(&serde_json::json!({})).is_none());
    }

    #[test]
    fn candidates_are_named() {
        assert!(CANDIDATES.contains(&"chromium"));
        assert!(CANDIDATES.contains(&"google-chrome"));
    }
}
