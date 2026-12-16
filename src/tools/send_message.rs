//! Outbound message tool: lets the agent post to a configured channel
//! (Telegram chat or a webhook) without a human relaying it. Mirrors
//! Hermes' `send_message` capability used by cron jobs and automations.
//!
//! Targets: `telegram:<chat_id>` (or bare numeric id) and
//! `webhook:<https URL>`. Telegram uses the same Markdown→HTML renderer
//! and 4k chunking as the channel loop, so formatting is identical.

use super::{object_schema, Tool, ToolContext, ToolResult};
use crate::message::ToolSchema;
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::time::Duration;

pub struct SendMessageTool;

#[async_trait]
impl Tool for SendMessageTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema::new(
            "send_message",
            "Send a message to a configured channel. target is `telegram:<chat_id>` (numeric id) \
             or `webhook:<https URL>`. Telegram text is rendered as HTML (markdown supported) and \
             chunked at 4k. Asks for approval before sending.",
            object_schema(
                json!({
                    "target": {"type": "string", "description": "telegram:<chat_id> or webhook:<https URL>."},
                    "text": {"type": "string", "description": "Message body (markdown allowed)."},
                    "reply_to": {"type": "integer", "description": "Optional Telegram message id to reply to.", "minimum": 1}
                }),
                &["target", "text"],
            ),
        )
    }

    fn toolset(&self) -> &'static str {
        "web"
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> ToolResult {
        match self.run(&args, ctx).await {
            Ok(out) => ToolResult::ok(out),
            Err(err) => ToolResult::error(format!("{err:#}")),
        }
    }
}

impl SendMessageTool {
    async fn run(&self, args: &Value, ctx: &ToolContext) -> Result<String> {
        let target = args
            .get("target")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .ok_or_else(|| anyhow!("target is required"))?;
        let text = args
            .get("text")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .ok_or_else(|| anyhow!("text is required"))?;
        if !ctx.approve(&format!(
            "Send a message to {target}: {}?",
            crate::util::truncate_chars(text, 160)
        )) {
            return Err(anyhow!("message rejected by approval policy"));
        }
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .user_agent(format!("d-agent/{}", crate::VERSION))
            .build()?;
        if let Some(chat_id) = target.strip_prefix("telegram:") {
            return send_telegram(&client, ctx, chat_id.trim(), text, args).await;
        }
        if target.chars().all(|c| c.is_ascii_digit() || c == '-') {
            return send_telegram(&client, ctx, target, text, args).await;
        }
        if let Some(url) = target.strip_prefix("webhook:") {
            if !(url.starts_with("http://") || url.starts_with("https://")) {
                return Err(anyhow!("webhook target needs an http(s) URL"));
            }
            send_webhook(&client, url.trim(), text).await
        } else {
            Err(anyhow!(
                "unknown target '{target}' (use telegram:<chat_id> or webhook:<https URL>)"
            ))
        }
    }
}

async fn send_telegram(
    client: &reqwest::Client,
    ctx: &ToolContext,
    chat_id: &str,
    text: &str,
    args: &Value,
) -> Result<String> {
    if chat_id.is_empty() {
        return Err(anyhow!("telegram target needs a chat id"));
    }
    let var = &ctx.cfg.channels.telegram_token_env;
    let token = std::env::var(var)
        .ok()
        .filter(|t| !t.trim().is_empty())
        .ok_or_else(|| anyhow!("no Telegram token in env var {var}"))?;
    let base = Some(ctx.cfg.channels.telegram_api_base.trim().to_string())
        .filter(|v| !v.is_empty())
        .or_else(|| {
            std::env::var("D_AGENT_TELEGRAM_API")
                .ok()
                .map(|v| v.trim().trim_end_matches('/').to_string())
                .filter(|v| !v.is_empty())
        })
        .unwrap_or_else(|| "https://api.telegram.org".to_string());
    let api = format!("{base}/bot{token}");
    let html = crate::channels::markdown_to_telegram_html(text);
    let chunks = crate::channels::chunk_telegram_html(&html, 4000);
    let reply_to = args.get("reply_to").and_then(Value::as_i64);
    let mut sent = 0usize;
    for (index, chunk) in chunks.iter().enumerate() {
        let mut body = json!({
            "chat_id": chat_id,
            "text": chunk,
            "parse_mode": "HTML",
            "link_preview_options": {"is_disabled": true},
        });
        if let Some(reply) = reply_to {
            if index == 0 {
                body["reply_parameters"] = json!({"message_id": reply});
            }
        }
        let resp = client
            .post(format!("{api}/sendMessage"))
            .json(&body)
            .send()
            .await
            .map_err(|e| anyhow!("Telegram send failed: {e}"))?;
        let status = resp.status();
        let value: Value = resp.json().await.unwrap_or(Value::Null);
        if value.get("ok").and_then(Value::as_bool) != Some(true) {
            let description = value
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("unknown error");
            return Err(anyhow!("Telegram returned HTTP {status}: {description}"));
        }
        sent += 1;
    }
    Ok(format!(
        "Sent {sent} Telegram message chunk(s) to {chat_id} ({text_len} chars).",
        text_len = text.chars().count()
    ))
}

async fn send_webhook(client: &reqwest::Client, url: &str, text: &str) -> Result<String> {
    let resp = client
        .post(url)
        .json(&json!({ "text": text }))
        .send()
        .await
        .map_err(|e| anyhow!("webhook POST failed: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(anyhow!("webhook returned HTTP {status}"));
    }
    Ok(format!("Posted {status} to {url}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::memory::MemoryStore;
    use crate::paths::Paths;
    use crate::session::SessionStore;
    use crate::skills::SkillsStore;
    use std::sync::{Arc, Mutex};
    use tempfile::TempDir;

    async fn context() -> (TempDir, crate::tools::ToolContext) {
        let home = TempDir::new().unwrap();
        let paths = Paths::discover(Some(home.path().to_path_buf()), None).unwrap();
        let cfg = Arc::new(Config::defaults());
        let sessions = Arc::new(SessionStore::open(&paths.state_db()).unwrap());
        let session = sessions
            .create_session("test", "m", "p", home.path(), "cli", None)
            .unwrap();
        let ctx = crate::tools::ToolContext {
            paths: paths.clone(),
            cwd: home.path().to_path_buf(),
            session_id: session.id,
            cfg,
            viewed_skills: Arc::new(Mutex::new(Default::default())),
            sessions,
            memory: Arc::new(Mutex::new(MemoryStore::load(paths, Default::default()))),
            skills: Arc::new(SkillsStore::new(
                Paths::discover(Some(home.path().to_path_buf()), None).unwrap(),
                Default::default(),
            )),
            todos: Arc::new(Mutex::new(Vec::new())),
            autonomous: false,
            interactive: true,
            approver: None,
            delegate: None,
            output: None,
            call_id: None,
            providers: None,
        };
        (home, ctx)
    }

    #[tokio::test]
    async fn rejects_unknown_targets() {
        let (_home, ctx) = context().await;
        let err = SendMessageTool
            .run(&json!({"target": "carrier-pigeon", "text": "hi"}), &ctx)
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("unknown target"));
    }

    #[tokio::test]
    async fn telegram_send_renders_html_against_a_fake_api() {
        use axum::{routing::post, Json, Router};
        let seen: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        let app = Router::new().route(
            "/bot{*path}",
            post(move |Json(body): Json<Value>| {
                let sink = sink.clone();
                async move {
                    sink.lock().unwrap().push(body);
                    Json(json!({"ok": true, "result": {"message_id": 1}}))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        std::env::set_var("D_AGENT_TEST_TG_TOKEN", "TEST:TOKEN");
        let (_home, mut ctx) = context().await;
        let mut cfg = (*ctx.cfg).clone();
        cfg.channels.telegram_token_env = "D_AGENT_TEST_TG_TOKEN".into();
        cfg.channels.telegram_api_base = format!("http://{addr}");
        cfg.security.approval_mode = crate::config::ApprovalMode::Never;
        ctx.cfg = Arc::new(cfg);

        let out = SendMessageTool
            .run(
                &json!({"target": "telegram:424242", "text": "**bold** and `code`"}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(out.contains("Sent 1"), "{out}");
        {
            let calls = seen.lock().unwrap();
            let body = calls.first().expect("one sendMessage call");
            assert_eq!(body["chat_id"], "424242");
            assert_eq!(body["parse_mode"], "HTML");
            let text = body["text"].as_str().unwrap();
            assert!(text.contains("<b>bold</b>"), "{text}");
            assert!(text.contains("<code>code</code>"), "{text}");
        }
        std::env::remove_var("D_AGENT_TEST_TG_TOKEN");
        server.abort();
    }
}
