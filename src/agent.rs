//! The agent loop.
//!
//! One user turn is a tool-calling conversation against the provider chain.
//! The system prompt is rendered once at session start and frozen; memory and
//! skill changes reach disk immediately but never mutate the live prefix. After
//! a meaningful turn the loop optionally forks a restricted learning review.

use crate::config::Config;
use crate::learning::{
    review_transcript, review_trigger, run_review, ReviewJob, ReviewOutcome, ReviewSignals,
};
use crate::memory::MemoryStore;
use crate::message::{estimate_request_tokens, ChatRequest, Message, Role, Usage};
use crate::paths::Paths;
use crate::prompt::{build_system_prompt, PromptInput};
use crate::provider::{build_chain, ProviderChain};
use crate::session::{LearningState, Session, SessionStore, TurnMetric};
use crate::skills::SkillsStore;
use crate::tools::{lock, Approver, DelegateRunner, ToolContext, ToolOutput, ToolRegistry};
use crate::util::{looks_like_correction, new_id, now_rfc3339, truncate_chars, truncate_head_tail};
use anyhow::{anyhow, bail, Result};
use async_trait::async_trait;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

pub trait AgentCallbacks: Send + Sync {
    fn on_assistant_text(&self, _text: &str) {}
    /// A chunk of the assistant answer as it arrives. Providers without a
    /// streaming transport deliver the whole answer once, immediately before
    /// [`AgentCallbacks::on_assistant_text`].
    fn on_assistant_delta(&self, _text: &str) {}
    fn on_reasoning(&self, _text: &str) {}
    /// One provider round is about to start. `index` counts from 1 within the
    /// current `run_turn` call.
    fn on_turn_start(&self, _index: usize) {}
    /// One provider round finished; `tool_calls` is how many it requested.
    fn on_turn_end(&self, _index: usize, _tool_calls: usize) {}
    fn on_tool_start(&self, _call_id: &str, _name: &str, _args: &str) {}
    fn on_tool_result(&self, _call_id: &str, _name: &str, _output: &str, _is_error: bool) {}
    fn on_status(&self, _text: &str) {}
    fn on_learning(&self, _text: &str) {}
}

pub struct NoopCallbacks;

impl AgentCallbacks for NoopCallbacks {}

pub struct ConsoleCallbacks {
    color: bool,
    show_tool_args: bool,
    show_reasoning: bool,
    show_learning: bool,
    quiet: bool,
    /// Set while a streamed answer is on screen, so the finished answer is not
    /// printed a second time.
    streamed: AtomicBool,
}

impl ConsoleCallbacks {
    pub fn new(cfg: &Config) -> Self {
        Self {
            color: cfg.ui.color && console::colors_enabled(),
            show_tool_args: cfg.ui.show_tool_args,
            show_reasoning: cfg.ui.show_reasoning,
            show_learning: cfg.ui.show_learning,
            quiet: false,
            streamed: AtomicBool::new(false),
        }
    }

    pub fn quiet() -> Self {
        Self {
            color: false,
            show_tool_args: false,
            show_reasoning: false,
            show_learning: false,
            quiet: true,
            streamed: AtomicBool::new(false),
        }
    }

    fn dim(&self, text: &str) -> String {
        if self.color {
            console::style(text).dim().to_string()
        } else {
            text.to_string()
        }
    }

    fn red(&self, text: &str) -> String {
        if self.color {
            console::style(text).red().to_string()
        } else {
            text.to_string()
        }
    }

    fn cyan(&self, text: &str) -> String {
        if self.color {
            console::style(text).cyan().to_string()
        } else {
            text.to_string()
        }
    }
}

impl AgentCallbacks for ConsoleCallbacks {
    fn on_assistant_text(&self, text: &str) {
        if text.trim().is_empty() {
            return;
        }
        if self.streamed.swap(false, Ordering::Relaxed) {
            // The answer was already written token by token; just end the line.
            println!();
        } else {
            println!("\n{text}");
        }
    }

    fn on_assistant_delta(&self, text: &str) {
        if text.is_empty() {
            return;
        }
        use std::io::Write;
        self.streamed.store(true, Ordering::Relaxed);
        print!("{text}");
        let _ = std::io::stdout().flush();
    }

    fn on_reasoning(&self, text: &str) {
        if self.show_reasoning && !text.trim().is_empty() {
            eprintln!(
                "{}",
                self.dim(&format!("[thinking] {}", truncate_chars(text, 800)))
            );
        }
    }

    fn on_tool_start(&self, _call_id: &str, name: &str, args: &str) {
        if self.quiet {
            return;
        }
        let preview = args.replace('\n', " ");
        let preview = truncate_chars(&preview, 260);
        if self.show_tool_args {
            eprintln!(
                "\n  {} {}{}",
                self.dim("→"),
                self.cyan(name),
                self.dim(&format!(" {preview}"))
            );
        } else {
            eprintln!("\n  {} {}", self.dim("→"), self.cyan(name));
        }
    }

    fn on_tool_result(&self, _call_id: &str, name: &str, output: &str, is_error: bool) {
        if self.quiet {
            return;
        }
        let first = output
            .lines()
            .find(|line| !line.trim().is_empty())
            .unwrap_or("(no output)");
        let line = truncate_chars(first.trim(), 220);
        if is_error {
            eprintln!("  {} {}: {}", self.red("✗"), name, self.red(&line));
        } else {
            eprintln!("  {} {}: {}", self.dim("✓"), name, self.dim(&line));
        }
    }

    fn on_status(&self, text: &str) {
        if !self.quiet {
            eprintln!("{}", self.dim(&format!("  {text}")));
        }
    }

    fn on_learning(&self, text: &str) {
        if self.show_learning && !self.quiet {
            eprintln!("\n{}", self.dim(text));
        }
    }
}

#[derive(Clone)]
pub struct AgentOptions {
    pub interactive: bool,
    pub automatic_learning: bool,
    pub approver: Option<Arc<dyn Approver>>,
    /// Only headless mode sets this: tool output becomes `tool.output` events
    /// while the tool still runs.
    pub tool_output: Option<Arc<dyn ToolOutput>>,
    pub delegate_depth: usize,
    pub cwd: Option<PathBuf>,
    pub title: Option<String>,
    pub quiet: bool,
    /// Session platform label stored with the session (cli, telegram, webhook…).
    pub platform: String,
}

impl Default for AgentOptions {
    fn default() -> Self {
        Self {
            interactive: false,
            automatic_learning: true,
            approver: None,
            tool_output: None,
            delegate_depth: 0,
            cwd: None,
            title: None,
            quiet: false,
            platform: "cli".into(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct TurnResult {
    pub text: String,
    pub session_id: String,
    pub turns: usize,
    pub tool_calls: usize,
    pub usage: Usage,
    pub provider: String,
    pub model: String,
    pub duration_ms: u64,
    pub learning: Option<ReviewOutcome>,
}

pub struct Agent {
    cfg: Arc<Config>,
    paths: Paths,
    sessions: Arc<SessionStore>,
    memory: Arc<Mutex<MemoryStore>>,
    skills: Arc<SkillsStore>,
    providers: Arc<ProviderChain>,
    tools: ToolRegistry,
    session: Session,
    cwd: PathBuf,
    system_prompt: String,
    history: Vec<Message>,
    options: AgentOptions,
    learning_state: LearningState,
    /// Skills the user explicitly loaded with `/skill` or `/skill-name`.
    /// Their content is injected into the transcript; they are seeded into the
    /// next turn's viewed set so usage is counted and patching is allowed.
    loaded_skills: HashSet<String>,
    /// Most recent user input, for `/retry`.
    last_input: Option<String>,
    /// True while the session title is still the auto-derived placeholder
    /// (eligible for `agent.auto_title` replacement on the first turn).
    title_placeholder: bool,
}

impl Agent {
    pub fn new(cfg: Config, paths: Paths, options: AgentOptions) -> Result<Self> {
        Self::new_inner(Arc::new(cfg), paths, options, None, None, None)
    }

    pub fn resume(
        cfg: Config,
        paths: Paths,
        options: AgentOptions,
        session_id: &str,
    ) -> Result<Self> {
        Self::new_inner(
            Arc::new(cfg),
            paths,
            options,
            Some(session_id.to_string()),
            None,
            None,
        )
    }

    pub fn resume_latest(cfg: Config, paths: Paths, options: AgentOptions) -> Result<Self> {
        let store = SessionStore::open(&paths.state_db())?;
        let session = store
            .latest_session()?
            .ok_or_else(|| anyhow!("no previous session found"))?;
        drop(store);
        Self::resume(cfg, paths, options, &session.id)
    }

    fn new_inner(
        cfg: Arc<Config>,
        paths: Paths,
        options: AgentOptions,
        resume_id: Option<String>,
        providers: Option<Arc<ProviderChain>>,
        parent_id: Option<String>,
    ) -> Result<Self> {
        cfg.validate()?;
        let sessions = Arc::new(SessionStore::open(&paths.state_db())?);
        let memory = Arc::new(Mutex::new(MemoryStore::load(
            paths.clone(),
            cfg.memory.clone(),
        )));
        let skills = Arc::new(SkillsStore::new(paths.clone(), cfg.skills.clone()));
        skills.seed_bundled().ok();
        let providers = match providers {
            Some(providers) => providers,
            None => Arc::new(build_chain(&cfg, None)?),
        };
        let cwd = match resume_id.as_deref() {
            Some(id) => {
                let session = sessions
                    .get_session(id)?
                    .ok_or_else(|| anyhow!("session '{id}' not found"))?;
                PathBuf::from(&session.cwd)
            }
            None => options
                .cwd
                .clone()
                .or_else(|| std::env::current_dir().ok())
                .unwrap_or_else(|| PathBuf::from(".")),
        };
        let cwd = if cwd.exists() {
            cwd.canonicalize().unwrap_or(cwd)
        } else {
            std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
        };

        let session = match resume_id.as_deref() {
            Some(id) => sessions
                .get_session(id)?
                .ok_or_else(|| anyhow!("session '{id}' not found"))?,
            None => sessions.create_session(
                options.title.as_deref().unwrap_or("New session"),
                &providers.primary_model(),
                &providers.primary_provider(),
                &cwd,
                if options.platform.trim().is_empty() {
                    "cli"
                } else {
                    options.platform.trim()
                },
                parent_id.as_deref(),
            )?,
        };
        let learning_state = sessions.learning_state(&session.id).unwrap_or_default();
        let skills_index = skills.render_index(
            &cwd,
            &sessions
                .all_skill_stats()
                .unwrap_or_default()
                .into_iter()
                .map(|stat| (stat.name.clone(), stat))
                .collect::<HashMap<_, _>>(),
        );
        let memory_block = lock(&memory).render_prompt();
        let system_prompt = build_system_prompt(
            &cfg,
            &paths,
            &PromptInput {
                session_id: session.id.clone(),
                model: providers.primary_model(),
                provider: providers.primary_provider(),
                cwd: cwd.clone(),
                memory_block,
                skills_index,
            },
        );

        let mut history = Vec::new();
        if resume_id.is_some() {
            let active = sessions.load_active_history(&session.id)?;
            if let Some(summary) = active.summary {
                history.push(summary_message(&summary));
            }
            history.extend(active.messages);
        }

        let mut tools = ToolRegistry::standard(&cfg);
        // MCP tools are discovered at runtime, so they are appended after the
        // configured toolset/disabled-tool filtering has run.
        crate::mcp::attach(&cfg, &mut tools);
        Ok(Self {
            cfg,
            paths,
            sessions,
            memory,
            skills,
            providers,
            tools,
            session,
            cwd,
            system_prompt,
            history,
            options,
            learning_state,
            loaded_skills: HashSet::new(),
            last_input: None,
            title_placeholder: resume_id.is_none(),
        })
    }

    pub fn session(&self) -> &Session {
        &self.session
    }

    pub fn session_id(&self) -> &str {
        &self.session.id
    }

    pub fn system_prompt(&self) -> &str {
        &self.system_prompt
    }

    pub fn cwd(&self) -> &std::path::Path {
        &self.cwd
    }

    pub fn last_input(&self) -> Option<&str> {
        self.last_input.as_deref()
    }

    /// Re-runs the most recent user prompt as a fresh turn (`/retry`).
    pub async fn retry_last(&mut self, callbacks: &dyn AgentCallbacks) -> Result<TurnResult> {
        let input = self
            .last_input
            .clone()
            .ok_or_else(|| anyhow!("nothing to retry yet — no user turn in this session"))?;
        self.run_turn(&input, callbacks).await
    }

    /// Removes the most recent user exchange from the live history and
    /// the store (`/undo`). Learning events from that turn are kept:
    /// they describe what was learned, not what was said.
    /// Renames the session (`/title`). Clears the auto-title placeholder.
    pub fn set_title(&mut self, title: &str) -> Result<()> {
        let title = title.trim();
        if title.is_empty() {
            return Err(anyhow!("title must not be empty"));
        }
        self.sessions.set_title(&self.session.id, title)?;
        self.session.title = title.to_string();
        self.title_placeholder = false;
        Ok(())
    }

    /// One tiny completion to name the session from the first prompt.
    /// Best-effort: any failure keeps the derived placeholder title.
    async fn maybe_auto_title(&mut self, first_input: &str) {
        if !self.title_placeholder || !self.cfg.agent.auto_title {
            return;
        }
        let request = ChatRequest {
            model: self.providers.primary_model(),
            system: "Write a short session title (max 6 words) for the conversation the user is starting. Reply with the title only, no quotes, no preamble.".into(),
            messages: vec![Message::user(truncate_chars(first_input, 500))],
            tools: Vec::new(),
            max_tokens: 32,
            temperature: Some(0.0),
        };
        let Ok(response) = self.providers.complete(request).await else {
            return;
        };
        let raw = response.response.content;
        let title = raw
            .lines()
            .next()
            .unwrap_or("")
            .trim()
            .trim_matches(['"', '\'', '`', '#'])
            .trim()
            .to_string();
        if title.is_empty() {
            return;
        }
        let title = truncate_chars(&title, 72);
        let _ = self.set_title(&title);
    }

    /// Rewinds the session to its first `keep` stored messages
    /// (compaction summary excluded), reloading the live history.
    pub fn rewind_to(&mut self, keep: usize) -> Result<usize> {
        let removed = self.sessions.truncate_after(&self.session.id, keep)?;
        if removed > 0 {
            let active = self.sessions.load_active_history(&self.session.id)?;
            self.history.clear();
            if let Some(summary) = active.summary {
                self.history.push(summary_message(&summary));
            }
            self.history.extend(active.messages);
            self.last_input = self
                .history
                .iter()
                .rev()
                .find(|m| m.role == Role::User)
                .map(|m| m.content.clone());
        }
        Ok(removed)
    }

    pub fn undo_last_turn(&mut self) -> Result<usize> {
        let removed = self.sessions.delete_last_exchange(&self.session.id)?;
        if removed > 0 {
            let active = self.sessions.load_active_history(&self.session.id)?;
            self.history.clear();
            if let Some(summary) = active.summary {
                self.history.push(summary_message(&summary));
            }
            self.history.extend(active.messages);
            self.last_input = self
                .history
                .iter()
                .rev()
                .find(|m| m.role == Role::User)
                .map(|m| m.content.clone());
        }
        Ok(removed)
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    pub fn paths(&self) -> &Paths {
        &self.paths
    }

    pub fn history(&self) -> &[Message] {
        &self.history
    }

    pub fn model(&self) -> String {
        self.providers.primary_model()
    }

    pub fn provider(&self) -> String {
        self.providers.primary_provider()
    }

    pub fn skills_count(&self) -> usize {
        self.skills.list(&self.cwd).len()
    }

    pub fn tool_registry(&self) -> &ToolRegistry {
        &self.tools
    }

    pub fn learning_state(&self) -> &LearningState {
        &self.learning_state
    }

    /// Loads a skill into the live conversation at the user's request.
    /// The system prompt's skill index stays frozen, but the full procedure is
    /// now present for the next model turn and the load is counted in stats.
    pub fn inject_skill(&mut self, name: &str) -> Result<String> {
        let view = self.skills.view(name, None, &self.cwd)?;
        let content = truncate_head_tail(&view.content, 40_000);
        self.persist(Message::user(format!(
            "[The user loaded skill '{}' into this conversation. Follow it when relevant.]\n\n{}",
            view.meta.name, content
        )))?;
        let _ = self.sessions.bump_skill_view(&view.meta.name);
        self.loaded_skills.insert(view.meta.name.clone());
        Ok(view.meta.name)
    }

    fn make_tool_context(&mut self) -> Result<ToolContext> {
        let preloaded = std::mem::take(&mut self.loaded_skills);
        let todos = self.sessions.todos(&self.session.id).unwrap_or_default();
        let delegate = if self.options.delegate_depth < 2 {
            Some(Arc::new(SubagentRunner {
                cfg: self.cfg.clone(),
                paths: self.paths.clone(),
                providers: self.providers.clone(),
                depth: self.options.delegate_depth,
            }) as Arc<dyn DelegateRunner>)
        } else {
            None
        };
        Ok(ToolContext {
            paths: self.paths.clone(),
            cwd: self.cwd.clone(),
            session_id: self.session.id.clone(),
            cfg: self.cfg.clone(),
            viewed_skills: Arc::new(Mutex::new(preloaded)),
            sessions: self.sessions.clone(),
            memory: self.memory.clone(),
            skills: self.skills.clone(),
            todos: Arc::new(Mutex::new(todos)),
            autonomous: false,
            interactive: self.options.interactive,
            approver: self.options.approver.clone(),
            delegate,
            output: self.options.tool_output.clone(),
            call_id: None,
            providers: Some(self.providers.clone()),
        })
    }

    fn persist(&mut self, message: Message) -> Result<()> {
        self.sessions.append_message(&self.session.id, &message)?;
        self.history.push(message);
        Ok(())
    }

    pub async fn run_turn(
        &mut self,
        input: &str,
        callbacks: &dyn AgentCallbacks,
    ) -> Result<TurnResult> {
        let started = Instant::now();
        let input = input.trim();
        if input.is_empty() {
            bail!("empty input");
        }
        if self.session.title == "New session" {
            self.title_placeholder = true;
            let title =
                truncate_chars(input.lines().next().unwrap_or(input), 72).replace('\n', " ");
            self.sessions.set_title(&self.session.id, &title)?;
            self.session.title = title;
        }
        let session_baseline_tokens = self
            .sessions
            .usage_totals(&self.session.id)
            .map(|totals| totals.prompt_tokens + totals.completion_tokens)
            .unwrap_or(0);
        self.last_input = Some(input.to_string());
        let turn_id = new_id("turn");
        let user_message = Message::user(input);
        self.sessions
            .begin_turn(&self.session.id, &turn_id, &user_message)?;
        self.history.push(user_message);

        let ctx = self.make_tool_context()?;
        let mut usage = Usage::default();
        let mut turns = 0usize;
        let mut tool_calls_total = 0usize;
        let mut tool_errors = 0usize;
        let final_text;
        let mut last_provider;
        let mut last_model;
        let max_turns = self.cfg.agent.max_turns.max(1);
        let turn_deadline = turn_deadline(self.cfg.agent.max_turn_seconds);
        let stall_limit = stall_limit(self.cfg.agent.provider_stall_seconds);

        loop {
            turns += 1;
            if let Some(deadline) = turn_deadline {
                if Instant::now() >= deadline {
                    bail!(
                        "turn exceeded agent.max_turn_seconds = {}s (raise it in dagent.json or \
                         with `d-agent config set agent.max_turn_seconds 3600`). The session and \
                         all tool results so far are saved; resume with a narrower request.",
                        self.cfg.agent.max_turn_seconds
                    );
                }
            }
            if turns > max_turns {
                return Err(anyhow!(
                    "agent reached the maximum of {max_turns} tool turns without a final answer. \
                     The session is saved; raise agent.max_turns or ask the agent to continue."
                ));
            }
            callbacks.on_turn_start(turns);
            self.maybe_compress(callbacks, false).await?;
            let request = ChatRequest {
                model: self.providers.primary_model(),
                system: self.system_prompt.clone(),
                messages: self.history.clone(),
                tools: self.tools.schemas(),
                max_tokens: self.cfg.agent.max_tokens,
                temperature: self.cfg.agent.temperature,
            };
            let response = match stall_limit {
                Some(limit) => match tokio::time::timeout(
                    limit,
                    self.providers
                        .complete_stream(request, &mut |delta| callbacks.on_assistant_delta(delta)),
                )
                .await
                {
                    Ok(result) => result?,
                    Err(_) => {
                        callbacks.on_status(&format!(
                            "provider stalled for {}s; aborting this call",
                            self.cfg.agent.provider_stall_seconds
                        ));
                        bail!(
                            "provider made no progress for {}s (agent.provider_stall_seconds); \
                             retry, switch model, or raise the limit",
                            self.cfg.agent.provider_stall_seconds
                        );
                    }
                },
                None => {
                    self.providers
                        .complete_stream(request, &mut |delta| callbacks.on_assistant_delta(delta))
                        .await?
                }
            };
            last_provider = response.provider.clone();
            last_model = response.model.clone();
            let assistant = response.response;
            usage += assistant.usage.clone();
            let budget = self.cfg.limits.max_tokens_per_turn;
            if token_budget_exceeded(&usage, budget) {
                let used = usage.prompt_tokens + usage.completion_tokens;
                return Err(anyhow!(
                    "turn token budget exceeded: {used} tokens used, \
                     limits.max_tokens_per_turn = {budget}. The session is saved; raise the \
                     limit to continue."
                ));
            }
            let session_tokens = session_baseline_tokens
                .saturating_add(usage.prompt_tokens)
                .saturating_add(usage.completion_tokens);
            if session_budget_exceeded(session_tokens, self.cfg.limits.max_tokens_per_session) {
                return Err(anyhow!(
                    "session token budget exceeded: {session_tokens} tokens used in this session, \
                     limits.max_tokens_per_session = {}. The session is saved; raise the \
                     limit or start a new session.",
                    self.cfg.limits.max_tokens_per_session
                ));
            }
            let price = self.cfg.limits.price_usd_per_mtok;
            let cost_cap = self.cfg.limits.max_cost_usd_per_session;
            if cost_cap > 0.0 && price > 0.0 {
                let estimated = estimate_cost_usd(session_tokens, price);
                if estimated > cost_cap {
                    return Err(anyhow!(
                        "session cost budget exceeded: estimated ${estimated:.4} used in this \
                         session (price ${price}/Mtok), limits.max_cost_usd_per_session = \
                         ${cost_cap:.4}. The session is saved; raise the limit or start a new session."
                    ));
                }
            }
            if let Some(reasoning) = &assistant.reasoning {
                callbacks.on_reasoning(reasoning);
            }
            if !assistant.content.trim().is_empty() {
                callbacks.on_assistant_text(&assistant.content);
            }
            let message = Message {
                role: Role::Assistant,
                content: assistant.content.clone(),
                tool_calls: if assistant.tool_calls.is_empty() {
                    None
                } else {
                    Some(assistant.tool_calls.clone())
                },
                tool_call_id: None,
                name: None,
                reasoning: assistant.reasoning.clone(),
            };
            self.persist(message)?;

            if assistant.tool_calls.is_empty() {
                callbacks.on_turn_end(turns, 0);
                final_text = assistant.content;
                break;
            }
            tool_calls_total += assistant.tool_calls.len();
            for call in &assistant.tool_calls {
                callbacks.on_tool_start(&call.id, &call.name, &call.arguments);
            }
            let results = self.tools.execute_all(&assistant.tool_calls, &ctx).await;
            for (call, result) in assistant.tool_calls.iter().zip(results) {
                if result.is_error {
                    tool_errors += 1;
                }
                callbacks.on_tool_result(&call.id, &call.name, &result.output, result.is_error);
                self.persist(Message::tool(call, result.to_message()))?;
            }
            callbacks.on_turn_end(turns, assistant.tool_calls.len());
        }

        let viewed = {
            let set = lock(&ctx.viewed_skills);
            set.iter()
                .filter(|key| !key.contains(':'))
                .cloned()
                .collect::<Vec<_>>()
        };
        for name in &viewed {
            let _ = self.sessions.record_skill_outcome(name, tool_errors == 0);
        }
        let duration_ms = started.elapsed().as_millis() as u64;
        // Metric, turn learning events and the completion marker commit in one
        // transaction. A crash before this leaves the journal marker open and
        // the next open rolls the turn's messages back.
        let _ = self.sessions.complete_turn(
            &self.session.id,
            &turn_id,
            Some(&TurnMetric {
                session_id: self.session.id.clone(),
                turn: turns,
                prompt_tokens: usage.prompt_tokens,
                completion_tokens: usage.completion_tokens,
                tool_calls: tool_calls_total as u64,
                duration_ms,
                model: last_model.clone(),
                created_at: now_rfc3339(),
            }),
            &[],
        );

        if self.title_placeholder {
            self.maybe_auto_title(input).await;
        }
        let mut learning = None;
        if self.options.automatic_learning && self.cfg.learning.enabled {
            let user_turns = self
                .sessions
                .count_user_turns(&self.session.id)
                .unwrap_or(1);
            let signals = ReviewSignals {
                correction: looks_like_correction(input),
                tool_calls: tool_calls_total,
                tool_errors,
                skills_used: !viewed.is_empty(),
                user_turns,
            };
            if let Some(reason) = review_trigger(&self.cfg.learning, &self.learning_state, &signals)
            {
                if self.cfg.learning.verbose {
                    callbacks.on_status(&format!("Learning review triggered ({reason})…"));
                }
                match self.run_review_with_reason(&reason, Some(user_turns)).await {
                    Ok(outcome) => {
                        self.mark_review_done(user_turns);
                        callbacks.on_learning(&outcome.notice());
                        learning = Some(outcome);
                    }
                    Err(err) => {
                        callbacks.on_status(&format!("Learning review failed: {err:#}"));
                    }
                }
            }
        }

        let duration_ms = started.elapsed().as_millis() as u64;
        if self.cfg.hooks.enabled && !self.cfg.hooks.turn_end.is_empty() {
            let payload = serde_json::json!({
                "event": "turn_end",
                "session_id": self.session.id,
                "provider": last_provider,
                "model": last_model,
                "turns": turns,
                "tool_calls": tool_calls_total,
                "input_tokens": usage.prompt_tokens,
                "output_tokens": usage.completion_tokens,
                "duration_ms": duration_ms,
                "timestamp": crate::util::now_rfc3339(),
            });
            let outcomes = crate::hooks::fire(
                &self.cfg.hooks.turn_end,
                "turn_end",
                &payload,
                std::time::Duration::from_secs(self.cfg.hooks.timeout_secs),
            )
            .await;
            if let Err(err) = crate::hooks::summarize("turn_end", &outcomes) {
                callbacks.on_learning(&format!("hook: {err:#}"));
            }
        }
        Ok(TurnResult {
            text: final_text,
            session_id: self.session.id.clone(),
            turns,
            tool_calls: tool_calls_total,
            usage,
            provider: last_provider,
            model: last_model,
            duration_ms,
            learning,
        })
    }

    async fn run_review_with_reason(
        &self,
        reason: &str,
        trigger_turn: Option<usize>,
    ) -> Result<ReviewOutcome> {
        let transcript = review_transcript(&self.history, self.cfg.learning.transcript_chars);
        run_review(ReviewJob {
            cfg: self.cfg.clone(),
            paths: self.paths.clone(),
            cwd: self.cwd.clone(),
            sessions: self.sessions.clone(),
            memory: self.memory.clone(),
            skills: self.skills.clone(),
            providers: self.providers.clone(),
            parent_session: self.session.id.clone(),
            transcript,
            reason: reason.to_string(),
            approver: self.options.approver.clone(),
            trigger_turn,
        })
        .await
    }

    fn mark_review_done(&mut self, user_turns: usize) {
        self.learning_state.last_review_turn = user_turns;
        self.learning_state.reviews += 1;
        let _ = self
            .sessions
            .set_learning_state(&self.session.id, &self.learning_state);
    }

    pub async fn manual_review(&mut self, callbacks: &dyn AgentCallbacks) -> Result<ReviewOutcome> {
        if !self.cfg.memory.memory_enabled
            && !self.cfg.memory.user_profile_enabled
            && !self.cfg.skills.enabled
        {
            bail!("memory and skills are both disabled; nothing to review into");
        }
        callbacks.on_status("Running a learning review on the current session…");
        let user_turns = self
            .sessions
            .count_user_turns(&self.session.id)
            .unwrap_or(0);
        let outcome = self
            .run_review_with_reason("manual /refine", Some(user_turns))
            .await?;
        self.mark_review_done(user_turns);
        callbacks.on_learning(&outcome.notice());
        Ok(outcome)
    }

    pub async fn compact(&mut self, callbacks: &dyn AgentCallbacks) -> Result<bool> {
        self.maybe_compress(callbacks, true).await
    }

    async fn maybe_compress(
        &mut self,
        callbacks: &dyn AgentCallbacks,
        force: bool,
    ) -> Result<bool> {
        let window = self
            .providers
            .context_window()
            .min(self.cfg.agent.context_window)
            .max(8_000);
        let limit = (window as f64 * self.cfg.agent.compress_at).max(2_000.0) as usize;
        let estimated = estimate_request_tokens(&self.system_prompt, &self.history);
        if !force && estimated < limit {
            return Ok(false);
        }
        let protect = self.cfg.agent.protect_last_n.max(4);
        if self.history.len() <= protect + 1 {
            return Ok(false);
        }
        let mut split = self.history.len().saturating_sub(protect);
        while split > 0 && self.history[split].role == Role::Tool {
            split -= 1;
        }
        if split == 0 {
            return Ok(false);
        }
        if self.cfg.learning.verbose || force {
            callbacks.on_status(&format!(
                "Compacting {} earlier messages (context ~{} tokens)…",
                split, estimated
            ));
        }
        let transcript = review_transcript(&self.history[..split], (window * 3).max(12_000));
        let summary = self.summarize_for_compaction(&transcript).await;
        let Some(_cutoff) = self
            .sessions
            .commit_compaction(&self.session.id, &summary, protect)?
        else {
            return Ok(false);
        };
        let active = self.sessions.load_active_history(&self.session.id)?;
        self.history.clear();
        if let Some(summary) = active.summary {
            self.history.push(summary_message(&summary));
        }
        self.history.extend(active.messages);
        Ok(true)
    }

    async fn summarize_for_compaction(&self, transcript: &str) -> String {
        let request = ChatRequest {
            model: self.providers.primary_model(),
            system: "You compress conversations for an AI agent. Write a dense, factual summary that \
                     preserves: the user's requests and stated preferences, decisions and their reasons, \
                     files and paths touched, commands run and their results, errors fixed, and any \
                     unfinished work. No commentary, no markdown headings, no invented facts. Use short \
                     labeled bullets."
                .to_string(),
            messages: vec![Message::user(format!(
                "Summarize this conversation excerpt:\n\n{transcript}"
            ))],
            tools: vec![],
            max_tokens: 2_000,
            temperature: Some(0.2),
        };
        match self.providers.complete(request).await {
            Ok(response) if !response.response.content.trim().is_empty() => {
                response.response.content.trim().to_string()
            }
            Ok(_) => local_summary(transcript),
            Err(_) => local_summary(transcript),
        }
    }
}

struct SubagentRunner {
    cfg: Arc<Config>,
    paths: Paths,
    providers: Arc<ProviderChain>,
    depth: usize,
}

#[async_trait]
impl DelegateRunner for SubagentRunner {
    async fn run(
        &self,
        goal: &str,
        context: Option<&str>,
        _parent: &ToolContext,
    ) -> Result<String> {
        if self.depth >= 2 {
            bail!("delegation depth limit reached");
        }
        let mut prompt = format!(
            "You are a child agent working on one self-contained subtask. Do not ask the user \
             questions; make reasonable decisions and verify your work. When finished, return a \
             concise report: what you did, what you found, and anything the parent must know.\n\n\
             Goal:\n{goal}"
        );
        if let Some(context) = context.map(str::trim).filter(|c| !c.is_empty()) {
            prompt.push_str(&format!("\n\nContext from the parent:\n{context}"));
        }
        let options = AgentOptions {
            interactive: false,
            automatic_learning: false,
            approver: _parent.approver.clone(),
            tool_output: None,
            delegate_depth: self.depth + 1,
            cwd: Some(_parent.cwd.clone()),
            title: Some(format!("Subagent: {}", truncate_chars(goal, 60))),
            quiet: true,
            platform: "cli".into(),
        };
        let providers = match (
            &self.cfg.agent.delegate_provider,
            &self.cfg.agent.delegate_model,
        ) {
            (Some(provider), Some(model)) => {
                match crate::provider::build_named_chain(&self.cfg, provider, model) {
                    Ok(chain) => Arc::new(chain),
                    Err(_) => self.providers.clone(),
                }
            }
            _ => self.providers.clone(),
        };
        let mut agent = Agent::new_inner(
            self.cfg.clone(),
            self.paths.clone(),
            options,
            None,
            Some(providers),
            Some(_parent.session_id.clone()),
        )?;
        let result = match stall_limit(self.cfg.agent.delegate_timeout_secs) {
            Some(limit) => {
                match tokio::time::timeout(limit, agent.run_turn(&prompt, &NoopCallbacks)).await {
                    Ok(result) => result?,
                    Err(_) => bail!(
                    "child agent exceeded agent.delegate_timeout_secs = {}s; the parent continues",
                    self.cfg.agent.delegate_timeout_secs
                ),
                }
            }
            None => agent.run_turn(&prompt, &NoopCallbacks).await?,
        };
        if result.text.trim().is_empty() {
            bail!("child agent produced no report");
        }
        Ok(result.text)
    }
}

/// True when a turn has spent more than its token budget. `0` disables the
/// check. Prompt and completion are summed because some providers leave
/// `total_tokens` at zero.
/// Wall-clock deadline for one turn (`0` disables).
pub(crate) fn turn_deadline(max_turn_seconds: u64) -> Option<Instant> {
    if max_turn_seconds == 0 {
        None
    } else {
        Some(Instant::now() + std::time::Duration::from_secs(max_turn_seconds))
    }
}

/// Per-provider-call stall limit (`0` disables).
pub(crate) fn stall_limit(seconds: u64) -> Option<std::time::Duration> {
    (seconds > 0).then(|| std::time::Duration::from_secs(seconds))
}

pub(crate) fn token_budget_exceeded(usage: &Usage, limit: u64) -> bool {
    limit > 0 && usage.prompt_tokens.saturating_add(usage.completion_tokens) > limit
}

pub(crate) fn session_budget_exceeded(session_tokens: u64, limit: u64) -> bool {
    limit > 0 && session_tokens > limit
}

/// Blended cost estimate: tokens are priced per million (USD/Mtok).
pub fn estimate_cost_usd(tokens: u64, price_usd_per_mtok: f64) -> f64 {
    tokens as f64 / 1_000_000.0 * price_usd_per_mtok
}

fn summary_message(summary: &str) -> Message {
    Message::user(format!(
        "[Earlier conversation summary — older messages were compacted and remain searchable with \
         session_search]\n\n{summary}"
    ))
}

fn local_summary(transcript: &str) -> String {
    let tail = transcript
        .lines()
        .rev()
        .take(80)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "[Compaction summary generated locally because the provider was unavailable. Recent excerpt:]\n{}",
        truncate_head_tail(&tail, 4_000)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::{ChatResponse, ToolCall, Usage};
    use crate::provider::{Provider, ProviderError};
    use crate::session::SessionStore;
    use serde_json::Value;
    use std::collections::VecDeque;
    use tempfile::TempDir;

    struct MockProvider {
        script: Mutex<VecDeque<ChatResponse>>,
        requests: Mutex<Vec<ChatRequest>>,
    }

    impl MockProvider {
        fn new(script: Vec<ChatResponse>) -> Self {
            Self {
                script: Mutex::new(script.into()),
                requests: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl Provider for MockProvider {
        fn name(&self) -> &str {
            "mock"
        }

        fn model(&self) -> &str {
            "mock-1"
        }

        fn context_window(&self) -> usize {
            32_768
        }

        async fn complete(&self, request: &ChatRequest) -> Result<ChatResponse, ProviderError> {
            self.requests.lock().unwrap().push(request.clone());
            Ok(self
                .script
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| text_response("(mock script exhausted)")))
        }
    }

    #[derive(Default)]
    struct RecordingCallbacks {
        answers: Mutex<Vec<String>>,
        tool_events: Mutex<Vec<(String, bool)>>,
        deltas: Mutex<Vec<String>>,
    }

    impl AgentCallbacks for RecordingCallbacks {
        fn on_assistant_text(&self, text: &str) {
            self.answers.lock().unwrap().push(text.to_string());
        }

        fn on_assistant_delta(&self, text: &str) {
            self.deltas.lock().unwrap().push(text.to_string());
        }

        fn on_tool_result(&self, _call_id: &str, name: &str, _output: &str, is_error: bool) {
            self.tool_events
                .lock()
                .unwrap()
                .push((name.to_string(), is_error));
        }
    }

    fn text_response(content: impl Into<String>) -> ChatResponse {
        ChatResponse {
            content: content.into(),
            reasoning: None,
            tool_calls: Vec::new(),
            usage: Usage {
                prompt_tokens: 10,
                completion_tokens: 5,
                total_tokens: 15,
            },
            finish_reason: Some("stop".into()),
        }
    }

    fn tool_response(name: &str, arguments: Value) -> ChatResponse {
        ChatResponse {
            content: String::new(),
            reasoning: None,
            tool_calls: vec![ToolCall {
                id: format!("call_{name}"),
                name: name.to_string(),
                arguments: arguments.to_string(),
            }],
            usage: Usage {
                prompt_tokens: 12,
                completion_tokens: 4,
                total_tokens: 16,
            },
            finish_reason: Some("tool_calls".into()),
        }
    }

    fn setup(
        script: Vec<ChatResponse>,
    ) -> (TempDir, Arc<Config>, Paths, Arc<MockProvider>, PathBuf) {
        let tmp = TempDir::new().unwrap();
        let paths = Paths::discover(Some(tmp.path().to_path_buf()), Some("test".into())).unwrap();
        let work = tmp.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let cfg = Arc::new(Config::defaults());
        let mock = Arc::new(MockProvider::new(script));
        (tmp, cfg, paths, mock, work)
    }

    fn agent_with(
        cfg: Arc<Config>,
        paths: &Paths,
        mock: &Arc<MockProvider>,
        work: &std::path::Path,
        learning: bool,
    ) -> Agent {
        let chain = Arc::new(ProviderChain::new(vec![mock.clone()]));
        let options = AgentOptions {
            interactive: false,
            automatic_learning: learning,
            approver: None,
            tool_output: None,
            delegate_depth: 0,
            cwd: Some(work.to_path_buf()),
            title: None,
            quiet: true,
            platform: "cli".into(),
        };
        Agent::new_inner(cfg, paths.clone(), options, None, Some(chain), None).unwrap()
    }

    #[tokio::test]
    async fn token_budget_stops_a_runaway_turn() {
        let (_tmp, cfg, paths, mock, work) = setup(vec![text_response("too expensive")]);
        let mut cfg = (*cfg).clone();
        cfg.limits.max_tokens_per_turn = 10;
        let mut agent = agent_with(Arc::new(cfg), &paths, &mock, &work, false);
        let err = agent
            .run_turn("hi", &RecordingCallbacks::default())
            .await
            .unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("token budget exceeded"), "{text}");
        assert!(text.contains("max_tokens_per_turn = 10"), "{text}");
    }

    #[tokio::test]
    async fn session_token_and_cost_budgets_stop_the_loop() {
        // Each mock response reports 15 tokens (10 prompt + 5 completion).
        let (_tmp, cfg, paths, mock, work) = setup(vec![text_response("one")]);
        let mut cfg = (*cfg).clone();
        cfg.limits.max_tokens_per_session = 10;
        let mut agent = agent_with(Arc::new(cfg), &paths, &mock, &work, false);
        let err = agent
            .run_turn("hi", &RecordingCallbacks::default())
            .await
            .unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("session token budget exceeded"), "{text}");
        assert!(text.contains("max_tokens_per_session = 10"), "{text}");

        let (_tmp, cfg, paths, mock, work) = setup(vec![text_response("one")]);
        let mut cfg = (*cfg).clone();
        cfg.limits.price_usd_per_mtok = 1_000.0;
        cfg.limits.max_cost_usd_per_session = 0.000_01; // 15 tokens @ $1000/Mtok = $0.000015
        let mut agent = agent_with(Arc::new(cfg), &paths, &mock, &work, false);
        let err = agent
            .run_turn("hi", &RecordingCallbacks::default())
            .await
            .unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("session cost budget exceeded"), "{text}");
    }

    #[test]
    fn deadline_helpers_respect_zero() {
        assert!(turn_deadline(0).is_none());
        assert!(turn_deadline(300).is_some());
        assert!(stall_limit(0).is_none());
        assert_eq!(stall_limit(180).unwrap().as_secs(), 180);
    }

    #[test]
    fn session_budget_and_cost_helpers() {
        assert!(!session_budget_exceeded(100, 0));
        assert!(!session_budget_exceeded(100, 100));
        assert!(session_budget_exceeded(101, 100));
        assert!((estimate_cost_usd(2_000_000, 1.5) - 3.0).abs() < 1e-9);
        assert_eq!(estimate_cost_usd(500_000, 0.0), 0.0);
    }

    #[test]
    fn budget_check_ignores_zero_and_sums_usage() {
        let usage = Usage {
            prompt_tokens: 7,
            completion_tokens: 5,
            total_tokens: 0,
        };
        assert!(!token_budget_exceeded(&usage, 0));
        assert!(!token_budget_exceeded(&usage, 12));
        assert!(token_budget_exceeded(&usage, 11));
    }

    #[tokio::test]
    async fn auto_title_names_the_session_once() {
        let (_tmp, cfg, paths, mock, work) = setup(vec![
            text_response("answer"),
            text_response("\"Fix the Parser\""),
            text_response("second answer"),
        ]);
        let mut cfg = (*cfg).clone();
        cfg.agent.auto_title = true;
        let mut agent = agent_with(Arc::new(cfg), &paths, &mock, &work, false);
        agent
            .run_turn(
                "the parser is broken in weird ways please fix it",
                &RecordingCallbacks::default(),
            )
            .await
            .unwrap();
        assert_eq!(agent.session().title, "Fix the Parser");
        // Second turn must not spend another title completion.
        agent
            .run_turn("and again", &RecordingCallbacks::default())
            .await
            .unwrap();
        assert_eq!(agent.session().title, "Fix the Parser");
    }

    #[tokio::test]
    async fn undo_removes_last_exchange_and_retry_reruns() {
        let (_tmp, cfg, paths, mock, work) = setup(vec![
            text_response("one"),
            text_response("two"),
            text_response("three"),
        ]);
        let mut agent = agent_with(cfg, &paths, &mock, &work, false);
        agent
            .run_turn("first", &RecordingCallbacks::default())
            .await
            .unwrap();
        agent
            .run_turn("second", &RecordingCallbacks::default())
            .await
            .unwrap();
        assert_eq!(agent.last_input(), Some("second"));
        let removed = agent.undo_last_turn().unwrap();
        assert!(removed >= 2, "removed {removed}");
        assert_eq!(agent.last_input(), Some("first"));
        let retried = agent
            .retry_last(&RecordingCallbacks::default())
            .await
            .unwrap();
        assert_eq!(retried.text, "three");
        assert_eq!(agent.last_input(), Some("first"));
    }

    #[tokio::test]
    async fn turn_persists_and_keeps_frozen_prompt() {
        let (_tmp, cfg, paths, mock, work) = setup(vec![text_response("hello there")]);
        let mut agent = agent_with(cfg.clone(), &paths, &mock, &work, false);
        let frozen = agent.system_prompt().to_string();
        assert!(!frozen.contains("User prefers Rust"));

        // A memory write reaches disk but must not mutate the live prefix.
        {
            let mut memory = lock(&agent.memory);
            assert!(
                memory
                    .add(crate::memory::MemoryTarget::User, "User prefers Rust")
                    .success
            );
        }

        let callbacks = RecordingCallbacks::default();
        let result = agent.run_turn("Say hi", &callbacks).await.unwrap();
        assert_eq!(result.text, "hello there");
        assert_eq!(result.turns, 1);
        assert_eq!(agent.system_prompt(), frozen);
        assert!(!agent.system_prompt().contains("User prefers Rust"));

        let requests = mock.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].system, frozen);
        assert_eq!(requests[0].model, "mock-1");
        assert!(requests[0]
            .tools
            .iter()
            .any(|tool| tool.name == "read_file"));
        assert_eq!(requests[0].messages.last().unwrap().role, Role::User);
        drop(requests);

        let store = SessionStore::open(&paths.state_db()).unwrap();
        let messages = store.session_messages(agent.session_id(), 10).unwrap();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].role, Role::User);
        assert_eq!(messages[0].content, "Say hi");
        assert_eq!(messages[1].role, Role::Assistant);
        assert_eq!(messages[1].content, "hello there");
        assert_eq!(store.count_user_turns(agent.session_id()).unwrap(), 1);

        // A fresh session loads the new memory fact into its prompt.
        let mock2 = Arc::new(MockProvider::new(vec![text_response("ok")]));
        let fresh = agent_with(cfg, &paths, &mock2, &work, false);
        assert!(fresh.system_prompt().contains("User prefers Rust"));
    }

    #[tokio::test]
    async fn slash_loaded_skill_enters_context_and_stats() {
        let (_tmp, cfg, paths, mock, work) = setup(vec![text_response("ready")]);
        let mut agent = agent_with(cfg, &paths, &mock, &work, false);
        let frozen = agent.system_prompt().to_string();
        let name = agent.inject_skill("d-agent-help").unwrap();
        assert_eq!(name, "d-agent-help");
        assert_eq!(agent.system_prompt(), frozen);
        assert!(agent
            .history()
            .iter()
            .any(|m| m.role == Role::User && m.content.contains("d-agent-help")));
        let callbacks = RecordingCallbacks::default();
        agent.run_turn("Now use it", &callbacks).await.unwrap();
        let requests = mock.requests.lock().unwrap();
        assert!(requests[0]
            .messages
            .iter()
            .any(|m| m.content.contains("When to Use")));
        drop(requests);
        let store = SessionStore::open(&paths.state_db()).unwrap();
        let stats = store.all_skill_stats().unwrap();
        assert!(stats
            .iter()
            .any(|s| s.name == "d-agent-help" && s.uses >= 1));
    }

    #[tokio::test]
    async fn tool_call_roundtrip_is_persisted() {
        let (_tmp, cfg, paths, mock, work) = setup(vec![
            tool_response("read_file", serde_json::json!({"path": "note.txt"})),
            text_response("The file says hello."),
        ]);
        std::fs::write(work.join("note.txt"), "hello\n").unwrap();
        let mut agent = agent_with(cfg, &paths, &mock, &work, false);
        let callbacks = RecordingCallbacks::default();
        let result = agent.run_turn("Read note.txt", &callbacks).await.unwrap();
        assert_eq!(result.text, "The file says hello.");
        assert_eq!(result.tool_calls, 1);
        assert_eq!(
            callbacks.tool_events.lock().unwrap().as_slice(),
            &[("read_file".to_string(), false)]
        );

        let requests = mock.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        let second = &requests[1].messages;
        assert!(second.iter().any(|m| m.role == Role::Tool
            && m.name.as_deref() == Some("read_file")
            && m.content.contains("hello")));
        drop(requests);

        let store = SessionStore::open(&paths.state_db()).unwrap();
        let messages = store.session_messages(agent.session_id(), 20).unwrap();
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[1].role, Role::Assistant);
        assert!(messages[1].tool_calls.is_some());
        assert_eq!(messages[2].role, Role::Tool);
    }

    #[tokio::test]
    async fn streamed_deltas_reach_callbacks() {
        let (_tmp, cfg, paths, mock, work) = setup(vec![text_response("streamed answer")]);
        let mut agent = agent_with(cfg, &paths, &mock, &work, false);
        let callbacks = RecordingCallbacks::default();
        let result = agent.run_turn("Say hi", &callbacks).await.unwrap();
        assert_eq!(result.text, "streamed answer");
        assert_eq!(
            callbacks.deltas.lock().unwrap().as_slice(),
            &["streamed answer".to_string()]
        );
        assert_eq!(
            callbacks.answers.lock().unwrap().as_slice(),
            &["streamed answer".to_string()]
        );
    }

    #[tokio::test]
    async fn automatic_review_saves_memory_and_reports() {
        let (_tmp, cfg, paths, mock, work) = setup(vec![
            text_response("Done."),
            tool_response(
                "memory",
                serde_json::json!({
                    "target": "memory",
                    "operations": [{"action": "add", "content": "Workspace uses pnpm"}]
                }),
            ),
            text_response("Saved one environment fact."),
        ]);
        let mut agent = agent_with(cfg, &paths, &mock, &work, true);
        let callbacks = RecordingCallbacks::default();
        let result = agent
            .run_turn("No, that is wrong. Please fix the build.", &callbacks)
            .await
            .unwrap();
        let review = result.learning.expect("review should run on a correction");
        assert!(!review.changes.is_empty(), "{review:#?}");
        assert!(review.summary.contains("Saved"));
        assert!(lock(&agent.memory)
            .render_prompt()
            .contains("Workspace uses pnpm"));
        assert!(agent.learning_state().reviews >= 1);

        let store = SessionStore::open(&paths.state_db()).unwrap();
        let sessions = store.list_sessions(10, true).unwrap();
        assert!(sessions.iter().any(|s| s.platform == "review"));
        let events = store.learning_events(50, None).unwrap();
        assert!(events.iter().any(|e| e.kind == "memory_add"));
        assert!(events.iter().any(|e| e.kind == "review"));
        assert_eq!(callbacks.answers.lock().unwrap()[0], "Done.");
    }
}
