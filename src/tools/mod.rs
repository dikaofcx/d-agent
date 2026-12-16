//! Tool registry and execution context.
//!
//! Every tool is a small, self-contained unit with a JSON schema and a single
//! async method. Tools never own conversation state: they receive a shared
//! [`ToolContext`] with the stores they are allowed to touch. That keeps the
//! learning reviewer safely restricted to memory/skills/read tools without
//! duplicating implementations.

pub mod browser;
pub mod cron_tool;
pub mod delegate;
pub mod files;
pub mod git;
pub mod inspect;
pub mod media;
pub mod memory_tool;
pub mod notify;
pub mod process;
pub mod search;
pub mod send_message;
pub mod session_search;
pub mod skills_tool;
pub mod terminal;
pub mod todo;
pub mod web;

use crate::config::{ApprovalMode, Config};
use crate::memory::MemoryStore;
use crate::message::{ToolCall, ToolSchema};
use crate::paths::Paths;
use crate::session::{SessionStore, TodoItem};
use crate::skills::SkillsStore;
use crate::util::truncate_chars;
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[derive(Debug, Clone)]
pub struct ToolResult {
    pub output: String,
    pub is_error: bool,
}

impl ToolResult {
    pub fn ok(output: impl Into<String>) -> Self {
        Self {
            output: output.into(),
            is_error: false,
        }
    }

    pub fn error(output: impl Into<String>) -> Self {
        Self {
            output: output.into(),
            is_error: true,
        }
    }

    pub fn to_message(&self) -> String {
        if self.is_error {
            format!("ERROR: {}", self.output)
        } else {
            self.output.clone()
        }
    }
}

/// Synchronous approval hook. Called only from tools that mutate the machine;
/// the CLI implementation reads a line from the terminal. Test contexts leave
/// it unset.
pub trait Approver: Send + Sync {
    fn approve(&self, call_id: &str, prompt: &str) -> bool;
}

/// Receives tool output while the tool is still running. Headless mode turns
/// these chunks into `tool.output` events; other front ends leave it unset.
pub trait ToolOutput: Send + Sync {
    fn chunk(&self, call_id: &str, tool: &str, chunk: &str);
}

/// Lets the delegate tool start a child agent without making the tools crate
/// module depend on the agent loop (the agent implements this trait).
#[async_trait]
pub trait DelegateRunner: Send + Sync {
    async fn run(&self, goal: &str, context: Option<&str>, parent: &ToolContext) -> Result<String>;
}

#[derive(Clone)]
pub struct ToolContext {
    pub paths: Paths,
    pub cwd: PathBuf,
    pub session_id: String,
    pub cfg: Arc<Config>,
    /// Skill names viewed during this turn. `skill_manage` enforces that a
    /// patch is based on a fresh `skill_view`.
    pub viewed_skills: Arc<Mutex<HashSet<String>>>,
    pub sessions: Arc<SessionStore>,
    pub memory: Arc<Mutex<MemoryStore>>,
    pub skills: Arc<SkillsStore>,
    pub todos: Arc<Mutex<Vec<TodoItem>>>,
    pub autonomous: bool,
    pub interactive: bool,
    pub approver: Option<Arc<dyn Approver>>,
    pub delegate: Option<Arc<dyn DelegateRunner>>,
    pub output: Option<Arc<dyn ToolOutput>>,
    /// Provider id of the tool call this view belongs to. `None` outside the
    /// agent loop; tools pass it through when they stream output or ask for
    /// approval so a consumer can pair the events of one call.
    pub call_id: Option<String>,
    /// Provider chain for tools offering an optional model summary
    /// (`session_search` with `summarize=true`). `None` in unit tests.
    pub providers: Option<Arc<crate::provider::ProviderChain>>,
}

impl ToolContext {
    /// A shallow copy bound to one provider tool call id. Shared state stays
    /// shared; only `call_id` changes.
    pub fn for_call(&self, call_id: &str) -> ToolContext {
        let mut ctx = self.clone();
        ctx.call_id = Some(call_id.to_string());
        ctx
    }

    pub fn approve(&self, prompt: &str) -> bool {
        let decision = if self.cfg.security.approval_mode == ApprovalMode::Never {
            true
        } else if self.autonomous {
            false
        } else {
            match &self.approver {
                Some(approver) => approver.approve(self.call_id.as_deref().unwrap_or(""), prompt),
                None => self.interactive,
            }
        };
        if self.cfg.security.approval_audit {
            self.record_approval(prompt, decision);
        }
        decision
    }

    /// Append one JSONL audit line. Best-effort: logging must never break a
    /// tool call, and the prompt is truncated before it reaches disk.
    fn record_approval(&self, prompt: &str, decision: bool) {
        use std::io::Write;
        let line = serde_json::json!({
            "ts": crate::util::now_rfc3339(),
            "session_id": self.session_id,
            "decision": if decision { "approved" } else { "denied" },
            "call_id": self.call_id,
            "prompt": truncate_chars(prompt, 400),
        });
        let path = self.paths.approval_log();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
        {
            let _ = writeln!(file, "{line}");
        }
    }

    pub fn approval_mode(&self) -> ApprovalMode {
        self.cfg.security.approval_mode
    }

    /// Reports output from a running tool. A no-op unless a front end asked
    /// for it, so interactive runs are unchanged.
    pub fn emit_output(&self, tool: &str, chunk: &str) {
        if let Some(output) = &self.output {
            output.chunk(self.call_id.as_deref().unwrap_or(""), tool, chunk);
        }
    }

    pub fn record_learning_event(&self, kind: &str, summary: &str, detail: Option<&str>) {
        let _ = self
            .sessions
            .record_learning_event(Some(&self.session_id), kind, summary, detail);
    }

    pub fn mark_viewed(&self, key: &str) {
        lock(&self.viewed_skills).insert(key.to_string());
    }

    pub fn was_viewed(&self, key: &str) -> bool {
        lock(&self.viewed_skills).contains(key)
    }

    pub fn add_todo_state(&self, todos: Vec<TodoItem>) {
        *lock(&self.todos) = todos;
    }
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn schema(&self) -> ToolSchema;
    fn toolset(&self) -> &'static str;
    fn read_only(&self) -> bool {
        false
    }
    async fn execute(&self, args: Value, ctx: &ToolContext) -> ToolResult;
}

#[derive(Default)]
pub struct ToolRegistry {
    tools: BTreeMap<String, Arc<dyn Tool>>,
}

impl ToolRegistry {
    pub fn standard(cfg: &Config) -> Self {
        let mut registry = Self::default();
        // Machine and files.
        registry.add(Arc::new(terminal::TerminalTool));
        registry.add(Arc::new(process::ProcessTool));
        registry.add(Arc::new(files::ReadFileTool));
        registry.add(Arc::new(files::WriteFileTool));
        registry.add(Arc::new(files::PatchTool));
        registry.add(Arc::new(inspect::ListDirTool));
        registry.add(Arc::new(search::SearchFilesTool));
        registry.add(Arc::new(search::SymbolsTool));
        registry.add(Arc::new(inspect::SystemInfoTool));
        registry.add(Arc::new(notify::NotifyTool));
        registry.add(Arc::new(git::GitStatusTool));
        registry.add(Arc::new(git::GitDiffTool));
        // Web.
        registry.add(Arc::new(web::WebFetchTool));
        registry.add(Arc::new(web::WebSearchTool));
        registry.add(Arc::new(web::DownloadFileTool));
        registry.add(Arc::new(send_message::SendMessageTool));
        registry.add(Arc::new(send_message::SendPhotoTool));
        registry.add(Arc::new(browser::BrowserTool::new()));
        // Media (vision / image / audio) against the active provider.
        registry.add(Arc::new(media::VisionTool));
        registry.add(Arc::new(media::GenerateImageTool));
        registry.add(Arc::new(media::EditImageTool));
        registry.add(Arc::new(media::TranscribeAudioTool));
        registry.add(Arc::new(media::SpeakTextTool));
        // Learning.
        if cfg.memory.memory_enabled || cfg.memory.user_profile_enabled {
            registry.add(Arc::new(memory_tool::MemoryTool));
        }
        if cfg.skills.enabled {
            registry.add(Arc::new(skills_tool::SkillsListTool));
            registry.add(Arc::new(skills_tool::SkillViewTool));
            registry.add(Arc::new(skills_tool::SkillManageTool));
        }
        registry.add(Arc::new(session_search::SessionSearchTool));
        registry.add(Arc::new(session_search::SessionReadTool));
        registry.add(Arc::new(todo::TodoTool));
        registry.add(Arc::new(cron_tool::CronTool));
        registry.add(Arc::new(delegate::DelegateTool));

        registry.apply_config(cfg);
        registry
    }

    /// Whitelist used by the post-turn reviewer. Read-only file access is
    /// included so a skill patch can be grounded in the repository, but no
    /// terminal, web, session or delegation tools are exposed.
    pub fn for_review(cfg: &Config) -> Self {
        let allowed: HashSet<&str> = [
            "memory",
            "skills_list",
            "skill_view",
            "skill_manage",
            "read_file",
            "search_files",
        ]
        .into_iter()
        .collect();
        let mut registry = Self::default();
        let standard = Self::standard(cfg);
        for (name, tool) in standard.tools {
            if allowed.contains(name.as_str()) {
                registry.tools.insert(name, tool);
            }
        }
        registry
    }

    fn add(&mut self, tool: Arc<dyn Tool>) {
        let name = tool.schema().name;
        self.tools.insert(name, tool);
    }

    /// Adds a tool discovered at runtime (MCP servers). Config filtering for
    /// these is the caller's job, since tool names are not known in advance.
    pub fn add_tool(&mut self, tool: Arc<dyn Tool>) {
        self.add(tool);
    }

    fn apply_config(&mut self, cfg: &Config) {
        if !cfg.agent.toolsets.is_empty() {
            let allowed: HashSet<&str> = cfg.agent.toolsets.iter().map(String::as_str).collect();
            self.tools
                .retain(|_, tool| allowed.contains(tool.toolset()));
        }
        for disabled in &cfg.agent.disabled_tools {
            self.tools.remove(disabled);
        }
    }

    pub fn schemas(&self) -> Vec<ToolSchema> {
        self.tools.values().map(|tool| tool.schema()).collect()
    }

    pub fn schemas_without(&self, without: &[&str]) -> Vec<ToolSchema> {
        self.tools
            .iter()
            .filter(|(name, _)| !without.contains(&name.as_str()))
            .map(|(_, tool)| tool.schema())
            .collect()
    }

    pub fn names(&self) -> Vec<String> {
        self.tools.keys().cloned().collect()
    }

    pub fn tools(&self) -> impl Iterator<Item = (&str, &Arc<dyn Tool>)> {
        self.tools.iter().map(|(name, tool)| (name.as_str(), tool))
    }

    pub fn contains(&self, name: &str) -> bool {
        self.tools.contains_key(name)
    }

    pub fn is_read_only(&self, name: &str) -> bool {
        self.tools
            .get(name)
            .map(|tool| tool.read_only())
            .unwrap_or(false)
    }

    /// Executes one call with schema-level validation. Output is capped here so
    /// a runaway command cannot flood the context window.
    pub async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolResult {
        let Some(tool) = self.tools.get(&call.name) else {
            return ToolResult::error(format!(
                "unknown tool '{}'. Available tools: {}",
                call.name,
                self.tools.keys().cloned().collect::<Vec<_>>().join(", ")
            ));
        };
        let args = match call.parsed_args() {
            Ok(args) => args,
            Err(err) => return ToolResult::error(err.to_string()),
        };
        let result = tool.execute(args, &ctx.for_call(&call.id)).await;
        let cap = ctx.cfg.security.max_tool_output_chars.max(1_000);
        ToolResult {
            output: truncate_chars(&result.output, cap),
            is_error: result.is_error,
        }
    }

    /// Executes every call from one assistant message. If all calls are
    /// read-only they run concurrently (order preserved); otherwise the batch
    /// is sequential so dependent edits stay deterministic.
    pub async fn execute_all(&self, calls: &[ToolCall], ctx: &ToolContext) -> Vec<ToolResult> {
        if calls.len() > 1 && calls.iter().all(|call| self.is_read_only(&call.name)) {
            let futures = calls.iter().map(|call| self.execute(call, ctx));
            futures::future::join_all(futures).await
        } else {
            let mut out = Vec::with_capacity(calls.len());
            for call in calls {
                out.push(self.execute(call, ctx).await);
            }
            out
        }
    }
}

/// Shared schema helpers.
pub(crate) fn object_schema(properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false
    })
}

pub(crate) fn resolve_path(cwd: &std::path::Path, raw: &str) -> Result<PathBuf> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(anyhow!("path must not be empty"));
    }
    let path = std::path::Path::new(raw);
    let expanded = if let Some(rest) = raw.strip_prefix("~/") {
        crate::util::home_dir().join(rest)
    } else {
        path.to_path_buf()
    };
    Ok(if expanded.is_absolute() {
        expanded
    } else {
        cwd.join(expanded)
    })
}
