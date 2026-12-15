//! Agent-facing cron tool: list, add, remove, enable/disable and run
//! scheduled prompts. This is how a Hermes-style agent schedules its own
//! automations from inside a conversation ("every weekday at 9am, run
//! the daily report") instead of only from the CLI.

use super::{object_schema, Tool, ToolContext, ToolResult};
use crate::agent::{Agent, AgentOptions, NoopCallbacks};
use crate::cron::{CronJob, CronSchedule, CronStore};
use crate::message::ToolSchema;
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use chrono::Local;
use serde_json::{json, Value};

pub struct CronTool;

#[async_trait]
impl Tool for CronTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema::new(
            "cron",
            "Manage scheduled prompts (cron jobs). action=list shows jobs; add creates one \
             (name, prompt, and exactly one of every_secs, daily_at HH:MM, or cron_expr \
             five-field expression; optional deliver telegram:<chat>|webhook:<url>); \
             remove/enable/disable/run act on a job by name or id. Runs happen via \
             `d-agent cron daemon`/`tick`.",
            object_schema(
                json!({
                    "action": {"type": "string", "enum": ["list", "add", "remove", "enable", "disable", "run"], "description": "Operation to perform."},
                    "name": {"type": "string", "description": "Job name for add (unique) or key for remove/enable/disable/run."},
                    "prompt": {"type": "string", "description": "Prompt sent to the agent on every run (add only)."},
                    "every_secs": {"type": "integer", "description": "Run every N seconds (add only).", "minimum": 1},
                    "daily_at": {"type": "string", "description": "Run daily at HH:MM local time (add only)."},
                    "cron_expr": {"type": "string", "description": "Five-field cron expression (add only)."},
                    "deliver": {"type": "string", "description": "Result delivery: telegram:<chat_id>, webhook:<url>, or stdout."},
                    "cwd": {"type": "string", "description": "Working directory for the run (default: session cwd)."}
                }),
                &["action"],
            ),
        )
    }

    fn toolset(&self) -> &'static str {
        "cron"
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> ToolResult {
        match self.run(&args, ctx).await {
            Ok(out) => ToolResult::ok(out),
            Err(err) => ToolResult::error(format!("{err:#}")),
        }
    }
}

impl CronTool {
    async fn run(&self, args: &Value, ctx: &ToolContext) -> Result<String> {
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let store = CronStore::new(ctx.paths.cron_file());
        match action.as_str() {
            "list" => {
                let file = store.load()?;
                if file.jobs.is_empty() {
                    return Ok("No cron jobs. Add one with action=add.".into());
                }
                let now = Local::now();
                let mut out = String::new();
                for job in &file.jobs {
                    let next = job
                        .next_run(now)
                        .map(|t| t.format("%Y-%m-%d %H:%M").to_string())
                        .unwrap_or_else(|| "-".into());
                    out.push_str(&format!(
                        "{}  {}  {}  next {next}  {}\n",
                        job.name,
                        job.schedule.label(),
                        if job.enabled { "enabled" } else { "paused" },
                        job.prompt
                    ));
                }
                Ok(out)
            }
            "add" => {
                let name = args
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| anyhow!("add requires a name"))?;
                let prompt = args
                    .get("prompt")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| anyhow!("add requires a prompt"))?;
                let schedule = if let Some(secs) = args.get("every_secs").and_then(Value::as_u64) {
                    CronSchedule::Every { secs }
                } else if let Some(at) = args.get("daily_at").and_then(Value::as_str) {
                    CronSchedule::Daily { at: at.to_string() }
                } else if let Some(expr) = args.get("cron_expr").and_then(Value::as_str) {
                    CronSchedule::Cron {
                        expr: expr.to_string(),
                    }
                } else {
                    return Err(anyhow!(
                        "add requires exactly one of every_secs, daily_at or cron_expr"
                    ));
                };
                schedule.validate()?;
                let deliver = args
                    .get("deliver")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                if let Some(target) = &deliver {
                    validate_deliver(target)?;
                }
                if (args.get("every_secs").is_some() as u8
                    + args.get("daily_at").is_some() as u8
                    + args.get("cron_expr").is_some() as u8)
                    > 1
                {
                    return Err(anyhow!(
                        "pass only one of every_secs, daily_at or cron_expr"
                    ));
                }
                let cwd = match args.get("cwd").and_then(Value::as_str) {
                    Some(raw) if !raw.trim().is_empty() => super::resolve_path(&ctx.cwd, raw)?,
                    _ => ctx.cwd.clone(),
                };
                if !ctx.approve(&format!(
                    "Schedule cron job '{name}' ({})?",
                    schedule.label()
                )) {
                    return Err(anyhow!("cron add rejected by approval policy"));
                }
                let mut job = CronJob::new(name, prompt, schedule, &cwd.display().to_string())?;
                job.deliver = deliver;
                let saved = store.add(job)?;
                Ok(format!(
                    "Added cron job '{}' ({}) — id {}. Next run via `d-agent cron daemon` or `cron tick`.",
                    saved.name,
                    saved.schedule.label(),
                    saved.id
                ))
            }
            "remove" | "enable" | "disable" | "run" => {
                let key = args
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| anyhow!("{action} requires a name"))?;
                if (action == "remove" || action == "run")
                    && !ctx.approve(&format!("{action} cron job '{key}'?"))
                {
                    return Err(anyhow!("cron {action} rejected by approval policy"));
                }
                match action.as_str() {
                    "remove" => {
                        let job = store.remove(key)?;
                        Ok(format!("Removed cron job '{}'", job.name))
                    }
                    "enable" => {
                        let job = store.set_enabled(key, true)?;
                        Ok(format!("Enabled cron job '{}'", job.name))
                    }
                    "disable" => {
                        let job = store.set_enabled(key, false)?;
                        Ok(format!("Paused cron job '{}'", job.name))
                    }
                    _ => {
                        let file = store.load()?;
                        let job = file
                            .jobs
                            .iter()
                            .find(|j| j.id == key || j.name == key)
                            .ok_or_else(|| anyhow!("cron job '{key}' not found"))?
                            .clone();
                        let options = AgentOptions {
                            interactive: false,
                            automatic_learning: ctx.cfg.learning.enabled,
                            approver: ctx.approver.clone(),
                            tool_output: None,
                            delegate_depth: 0,
                            cwd: Some(
                                super::resolve_path(&ctx.cwd, &job.cwd)
                                    .unwrap_or_else(|_| ctx.cwd.clone()),
                            ),
                            title: Some(format!("cron: {}", job.name)),
                            quiet: true,
                            platform: "cron".into(),
                        };
                        let mut agent = Agent::new((*ctx.cfg).clone(), ctx.paths.clone(), options)?;
                        let started = std::time::Instant::now();
                        let result = agent.run_turn(&job.prompt, &NoopCallbacks).await;
                        let status = match &result {
                            Ok(turn) => format!(
                                "ok — {} turn(s), {} tool call(s)",
                                turn.turns, turn.tool_calls
                            ),
                            Err(err) => format!("error — {err:#}"),
                        };
                        let session_id = result.as_ref().ok().map(|turn| turn.session_id.clone());
                        let _ = store.mark_run(&job.id, &status, session_id.as_deref());
                        match result {
                            Ok(turn) => Ok(format!(
                                "Cron job '{}' ran: {status} in {}s\n\n{}",
                                job.name,
                                started.elapsed().as_secs(),
                                turn.text.trim()
                            )),
                            Err(err) => Err(anyhow!("cron job '{}' failed: {err:#}", job.name)),
                        }
                    }
                }
            }
            _ => Err(anyhow!(
                "unknown cron action '{action}' (use list, add, remove, enable, disable or run)"
            )),
        }
    }
}

fn validate_deliver(target: &str) -> Result<()> {
    let target = target.trim();
    if target == "stdout" || target == "none" {
        return Ok(());
    }
    if let Some(chat_id) = target.strip_prefix("telegram:") {
        if chat_id.trim().is_empty() {
            return Err(anyhow!("deliver telegram:<chat_id> needs a chat id"));
        }
        return Ok(());
    }
    if let Some(url) = target.strip_prefix("webhook:") {
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return Err(anyhow!("deliver webhook:<url> needs an http(s) URL"));
        }
        return Ok(());
    }
    Err(anyhow!(
        "unknown deliver target '{target}' — use telegram:<chat_id>, webhook:<url> or stdout"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deliver_targets_validate() {
        assert!(validate_deliver("stdout").is_ok());
        assert!(validate_deliver("telegram:123").is_ok());
        assert!(validate_deliver("webhook:https://example.com/hook").is_ok());
        assert!(validate_deliver("telegram:").is_err());
        assert!(validate_deliver("carrier-pigeon").is_err());
    }
}
