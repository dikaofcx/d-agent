use anyhow::{anyhow, bail, Context, Result};
use chrono::Local;
use clap::{Args, CommandFactory, Parser, Subcommand};
use d_agent::agent::{
    Agent, AgentCallbacks, AgentOptions, ConsoleCallbacks, NoopCallbacks, TurnResult,
};
use d_agent::commands;
use d_agent::config::{AuthStyle, Config};
use d_agent::cron::{CronJob, CronSchedule, CronStore, JobLock};
use d_agent::export;
use d_agent::hooks as hook_api;
use d_agent::mcp::{exposed_name, McpManager};
use d_agent::memory::{MemoryStore, MemoryTarget};
use d_agent::message::{ChatRequest, Message, Role};
use d_agent::paths::Paths;
use d_agent::session::SessionStore;
use d_agent::skills::SkillsStore;
use d_agent::tools::{Approver, ToolOutput};
use d_agent::util::{now_rfc3339, truncate_chars};
use d_agent::VERSION;
use rustyline::config::Configurer;
use rustyline::error::ReadlineError;
use rustyline::DefaultEditor;
use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Parser, Debug)]
#[command(
    name = "d-agent",
    version,
    about = "D Agent — a self-improving terminal agent in Rust",
    long_about = "D Agent learns from every session: curated memory, progressive skills, full-text \
                  session history, and a post-turn learning review. Run without a subcommand for \
                  the full-screen TUI; use `d-agent chat` for the line-based REPL."
)]
struct Cli {
    #[arg(long, global = true, value_name = "DIR", env = "D_AGENT_HOME")]
    home: Option<PathBuf>,
    #[arg(long, global = true, value_name = "NAME", env = "D_AGENT_PROFILE")]
    profile: Option<String>,
    /// provider/model for this run (e.g. openrouter/anthropic/claude-sonnet-4.5).
    #[arg(long, global = true, value_name = "REF")]
    model: Option<String>,
    /// Provider name for this run. Any configured name works.
    #[arg(long, global = true, value_name = "NAME")]
    provider: Option<String>,
    /// Custom endpoint base URL (OpenAI- or Anthropic-compatible).
    #[arg(long = "endpoint", global = true, value_name = "URL")]
    base_url: Option<String>,
    /// Wire format for a custom endpoint: openai or anthropic.
    #[arg(long = "provider-kind", global = true, value_name = "KIND")]
    api_kind: Option<String>,
    /// Auth header style: auto, bearer, x-api-key, api-key, none.
    #[arg(long = "auth-style", global = true, value_name = "STYLE")]
    auth: Option<String>,
    /// Runtime API key. Prefer D_AGENT_API_KEY or an env var; never saved.
    #[arg(long = "api-key", global = true, value_name = "KEY")]
    api_key: Option<String>,
    /// Environment variable holding the API key (stored in config).
    #[arg(long = "key-env", global = true, value_name = "VAR")]
    api_key_env: Option<String>,
    /// Context window for a custom endpoint.
    #[arg(long = "window", global = true, value_name = "TOKENS")]
    context_window: Option<usize>,
    /// Extra header, repeatable: --extra-header "X-Key: value".
    #[arg(long = "extra-header", global = true, value_name = "NAME: VALUE")]
    headers: Vec<String>,
    /// Skip approval prompts for dangerous commands (this run only).
    #[arg(long, global = true)]
    yolo: bool,
    /// Disable the automatic post-turn learning review for this run.
    #[arg(long, global = true)]
    no_learning: bool,
    /// Hide tool activity; final answers still print.
    #[arg(long, global = true)]
    quiet: bool,
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand, Debug, Clone)]
enum Commands {
    /// Line-based interactive REPL, or a one-shot prompt with -p.
    Chat(ChatArgs),
    /// Send one prompt, print the answer, and exit.
    Run(RunArgs),
    /// List, inspect, search or delete sessions.
    Sessions {
        #[command(subcommand)]
        cmd: SessionCmd,
    },
    /// Inspect or edit persistent memory.
    Memory {
        #[command(subcommand)]
        cmd: MemoryCmd,
    },
    /// List, inspect or archive skills.
    Skills {
        #[command(subcommand)]
        cmd: SkillsCmd,
    },
    /// Inspect or change configuration.
    Config {
        #[command(subcommand)]
        cmd: ConfigCmd,
    },
    /// Manage OpenAI-compatible and Anthropic-compatible providers.
    Provider {
        #[command(subcommand)]
        cmd: ProviderCmd,
    },
    /// Start the HTTP/SSE gateway (OpenAI-compatible API).
    Gateway {
        /// Bind address.
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        /// Bind port (0 picks an ephemeral port).
        #[arg(long, default_value_t = 8642)]
        port: u16,
        /// Bearer token for /v1 routes. Prefer --token-env.
        #[arg(long)]
        token: Option<String>,
        /// Environment variable containing the bearer token.
        #[arg(long = "token-env", default_value = "D_AGENT_GATEWAY_TOKEN")]
        token_env: String,
        /// Allow cross-origin browser clients.
        #[arg(long)]
        cors: bool,
        /// Maximum concurrent chat completions before returning 429.
        #[arg(long = "max-concurrent", default_value_t = 16)]
        max_concurrent: usize,
        /// Forward provider deltas into the SSE body while the turn runs.
        #[arg(long = "live-stream")]
        live_stream: bool,
        /// Chat completions allowed per minute per client address (0 disables).
        #[arg(long = "rate-limit", default_value_t = 0)]
        rate_limit: usize,
        /// Cumulative token budget per bearer token; requests past it get 429 (0 disables).
        #[arg(long = "token-cap", default_value_t = 0)]
        token_cap: u64,
        /// Write this process's pid to a file while serving (removed on exit).
        #[arg(long)]
        pidfile: Option<PathBuf>,
    },
    /// Schedule prompts to run on a timer, or run what is due.
    Cron {
        #[command(subcommand)]
        cmd: CronCmd,
    },
    /// Write a self-contained HTML usage and learning report.
    Report {
        /// Output path for the HTML file.
        #[arg(long, default_value = "d-agent-report.html")]
        out: PathBuf,
        /// Print the insights as JSON instead of writing HTML.
        #[arg(long)]
        json: bool,
    },
    /// Inspect MCP (Model Context Protocol) stdio servers and their tools.
    Mcp {
        #[command(subcommand)]
        cmd: McpCmd,
    },
    /// Scripting one-shot: print only the final answer (exit 0 ok,
    /// 1 finished without text, 2 failed, 130 interrupted).
    Z {
        /// Prompt text, or '-' to read it from stdin.
        prompt: Vec<String>,
        /// Write final usage counters to this JSON file.
        #[arg(long = "usage-file")]
        usage_file: Option<PathBuf>,
        /// Resume a specific session.
        #[arg(long)]
        session: Option<String>,
    },
    /// Launch the full-screen terminal interface.
    Tui {
        /// Resume a specific session id.
        #[arg(long)]
        resume: Option<String>,
        /// Resume the most recent session.
        #[arg(short = 'c', long = "continue")]
        continue_session: bool,
    },
    /// Show or set the provider/model.
    Model {
        /// provider/model reference. Omit to show the current model.
        reference: Option<String>,
    },
    /// List profiles under the d-agent home with their state sizes.
    Profiles,
    /// Show cumulative learning and usage statistics.
    Insights {
        /// Print the statistics as JSON.
        #[arg(long)]
        json: bool,
        /// Only count the last N days (0/all = no filter).
        #[arg(long)]
        days: Option<u32>,
    },
    /// Show the chronological learning journal.
    Journey {
        #[arg(long, default_value_t = 25)]
        limit: usize,
        /// Print the events as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Check configuration, database, credentials, skills and writability.
    Doctor {
        /// Send one tiny completion to verify the provider (costs tokens).
        #[arg(long)]
        network: bool,
        /// Apply safe fixes first: ensure dirs, seed skills, VACUUM the
        /// database, and clear stale cron locks.
        #[arg(long)]
        fix: bool,
        /// Print every check as JSON.
        #[arg(long)]
        json: bool,
    },
    /// List available tools and their toolsets; --enable/--disable persist changes.
    Tools {
        /// Comma-separated toolsets to enable (empty string = all toolsets).
        #[arg(long, value_name = "CSV")]
        enable: Option<String>,
        /// Comma-separated tool names to disable.
        #[arg(long, value_name = "CSV")]
        disable: Option<String>,
    },
    /// Author or update a skill for a topic.
    Learn { topic: Vec<String> },
    /// Force a learning review on a session (defaults to the latest).
    Refine {
        #[arg(long)]
        session: Option<String>,
    },
    /// Print a shell completion script for bash, zsh, fish or powershell.
    Completion {
        /// Target shell: bash, zsh, fish or powershell.
        shell: String,
    },
    /// Print version information.
    Version,
    /// Guided setup: set provider/model/endpoint (flags or interactive prompts).
    Setup(SetupArgs),
    /// Messaging channels: Telegram long-poll or a generic HTTP webhook.
    Channels {
        #[command(subcommand)]
        cmd: ChannelsCmd,
    },
    /// List, show or select a personality (`personalities/<name>.md`).
    Personality {
        #[command(subcommand)]
        cmd: PersonalityCmd,
    },
    /// Import SOUL/memory/skills from OpenClaw, Claude Code, Codex or Cursor.
    /// Dry-run (preview only) unless --apply is given.
    ImportAgent(Box<ImportArgs>),
    /// Older spelling of import-agent: `d-agent claw migrate <source>`.
    Claw {
        #[command(subcommand)]
        cmd: ClawCmd,
    },
    /// Check for the latest GitHub release; --apply runs the installer.
    Update {
        /// Download and run install.sh for the latest release.
        #[arg(long)]
        apply: bool,
        /// Release channel: stable (latest release) or canary (newest prerelease).
        #[arg(long, value_name = "stable|canary")]
        channel: Option<String>,
    },
    /// Search the bundled documentation (embedded; works offline).
    Docs {
        #[command(subcommand)]
        cmd: DocsCmd,
    },
    /// Export or import a portable profile bundle (config without secrets,
    /// memory, skills, personalities, SOUL) for moving between machines.
    Bundle {
        #[command(subcommand)]
        cmd: BundleCmd,
    },
    /// List definitions (fn/class/struct/…) in a source tree, from the cached symbol index.
    Symbols {
        /// Optional name substring filter.
        query: Option<String>,
        /// Directory to index (default: current directory).
        #[arg(long)]
        root: Option<PathBuf>,
        /// Rebuild the index instead of using the cache.
        #[arg(long)]
        refresh: bool,
        #[arg(long, default_value_t = 100)]
        limit: usize,
        /// Print hits as JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug, Clone)]
enum BundleCmd {
    /// Write this profile to a bundle zip (secrets stripped).
    Export {
        file: PathBuf,
        /// Overwrite FILE when it exists.
        #[arg(long)]
        force: bool,
    },
    /// Preview or apply a bundle zip into this profile (dry-run default).
    Import {
        file: PathBuf,
        /// Write files (default: preview only).
        #[arg(long)]
        apply: bool,
        /// Also write dagent.json from the bundle.
        #[arg(long = "with-config")]
        with_config: bool,
    },
}

#[derive(Subcommand, Debug, Clone)]
enum DocsCmd {
    /// Search bundled docs for a term or phrase.
    Search {
        query: Vec<String>,
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// Print hits as JSON.
        #[arg(long)]
        json: bool,
    },
    /// List the bundled doc pages.
    List,
}

#[derive(Subcommand, Debug, Clone)]
enum ClawCmd {
    /// Migrate from another agent harness (same flags as import-agent).
    Migrate(Box<ImportArgs>),
}

#[derive(Subcommand, Debug, Clone)]
enum PairingCmd {
    /// List paired users and pending codes.
    List,
    /// Approve a pending code (issued to an unauthorized DM).
    Approve { code: String },
    /// Revoke a paired user (id, or platform:id).
    Revoke { user: String },
    /// Clear every pending code.
    Clear,
}

#[derive(Subcommand, Debug, Clone)]
enum ChannelsCmd {
    /// Report configured channels and which credential env vars are set.
    Status,
    /// Manage DM pairing for channels (list, approve, revoke, clear).
    Pairing {
        #[command(subcommand)]
        cmd: PairingCmd,
    },
    /// Build channel_directory.json from known Telegram chats.
    Directory,
    /// Telegram bot loop: long polling, or webhook mode when
    /// channels.telegram_webhook_url is set.
    Telegram {
        /// Env var holding the bot token (default: channels.telegram_token_env).
        #[arg(long = "token-env")]
        token_env: Option<String>,
        /// Force webhook mode on this bind port (needs a public HTTPS URL
        /// registered via channels.telegram_webhook_url).
        #[arg(long = "webhook-port")]
        webhook_port: Option<u16>,
    },
    /// Discord bot gateway loop (token from channels.discord_token_env).
    Discord,
    /// WhatsApp Cloud API webhook (Meta sends events here; public HTTPS required).
    Whatsapp {
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        #[arg(long, default_value_t = 8644)]
        port: u16,
        /// Phone number id override (default: channels.whatsapp_phone_number_id).
        #[arg(long = "phone-id")]
        phone_id: Option<String>,
    },
    /// Slack Socket Mode loop (app token + bot token from channels.*_env).
    Slack,
    /// Email channel: poll IMAP for unseen mail, reply over SMTP.
    Email {
        #[arg(long = "imap-host")]
        imap_host: Option<String>,
        #[arg(long = "imap-port")]
        imap_port: Option<u16>,
        #[arg(long = "smtp-host")]
        smtp_host: Option<String>,
        #[arg(long = "smtp-port")]
        smtp_port: Option<u16>,
        /// Seconds between IMAP polls (default: channels.email_poll_secs).
        #[arg(long)]
        interval: Option<u64>,
    },
    /// Generic webhook: POST /webhook {chat_id, text} -> {text}.
    Webhook {
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        #[arg(long, default_value_t = 8643)]
        port: u16,
        /// Env var holding the required x-d-agent-token value (empty disables).
        #[arg(long = "token-env", default_value = "D_AGENT_WEBHOOK_TOKEN")]
        token_env: String,
    },
}

#[derive(Subcommand, Debug, Clone)]
enum PersonalityCmd {
    /// List personalities and the active one.
    List,
    /// Print a personality file.
    Show { name: String },
    /// Create/replace a personality and select it.
    Set {
        name: String,
        /// Personality text (or copy from --file).
        #[arg(long)]
        text: Option<String>,
        #[arg(long, value_name = "FILE")]
        file: Option<PathBuf>,
    },
    /// Clear the selected personality.
    Unset,
}

#[derive(Args, Debug, Clone)]
struct SetupArgs {
    /// Provider/model/endpoint/key-env are the global flags
    /// (--provider, --model, --endpoint, --provider-kind, --key-env).
    /// After saving, send one tiny completion to verify the provider.
    #[arg(long)]
    test: bool,
}

#[derive(Args, Debug, Clone)]
struct ImportArgs {
    /// Source harness: openclaw, claude-code, codex or cursor.
    source: String,
    /// Source root override (default: the harness' standard home directory).
    #[arg(long, value_name = "DIR")]
    source_dir: Option<PathBuf>,
    /// Write files (default is a dry-run preview).
    #[arg(long)]
    apply: bool,
    /// Preview only (the default; kept for explicit scripts).
    #[arg(long, conflicts_with = "apply")]
    dry_run: bool,
    /// Also copy allowlisted API keys from the source .env.
    #[arg(long = "migrate-secrets")]
    migrate_secrets: bool,
    /// Directory that receives .d-agent.md (default: current directory).
    #[arg(long = "workspace-target", value_name = "DIR")]
    workspace_target: Option<PathBuf>,
}

#[derive(Subcommand, Debug, Clone)]
enum McpCmd {
    /// List configured servers and the tools each one advertises.
    List,
    /// Start one server (or all of them) and report discovered tools.
    Test { name: Option<String> },
    /// Serve D Agent's tools to other MCP clients over stdio.
    Serve {
        /// Disable approval prompts for dangerous tools (trusted local use).
        #[arg(long)]
        yolo: bool,
    },
}

#[derive(Subcommand, Debug, Clone)]
enum CronCmd {
    /// List scheduled jobs with their next run.
    List {
        /// Print the jobs as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Add a scheduled prompt.
    Add {
        /// Job name (unique; used by run/remove/enable).
        name: String,
        /// Deliver the run result: telegram:<chat_id>, webhook:<url> or stdout.
        #[arg(long)]
        deliver: Option<String>,
        /// Prompt sent to the agent on every run.
        #[arg(long)]
        prompt: String,
        /// Run every N seconds (for example 3600 for hourly).
        #[arg(long, conflicts_with_all = ["at", "cron"])]
        every: Option<u64>,
        /// Five-field cron expression, e.g. "0 9 * * 1-5" (weekday mornings).
        #[arg(long, conflicts_with = "at")]
        cron: Option<String>,
        /// Run once a day at HH:MM local time.
        #[arg(long)]
        at: Option<String>,
        /// Working directory for the run (defaults to the current directory).
        #[arg(long)]
        cwd: Option<PathBuf>,
    },
    /// Remove a job by name or id.
    Remove { key: String },
    /// Enable a paused job.
    Enable { key: String },
    /// Pause a job without removing it.
    Disable { key: String },
    /// Run one job now, ignoring its schedule.
    Run { key: String },
    /// Run every due job once and exit.
    Tick,
    /// Keep running due jobs forever (check every --interval seconds).
    Daemon {
        #[arg(long, default_value_t = 60)]
        interval: u64,
        /// Write this process's pid to a file while running (removed on exit).
        #[arg(long)]
        pidfile: Option<PathBuf>,
    },
}

#[derive(Args, Debug, Clone)]
struct ChatArgs {
    /// One-shot prompt instead of interactive mode.
    #[arg(short = 'p', long)]
    prompt: Option<String>,
    /// Stream the answer to stdout as tokens arrive (-p mode).
    #[arg(long)]
    stream: bool,
    /// Resume the most recent session.
    #[arg(short = 'c', long = "continue")]
    continue_session: bool,
    /// Resume a specific session id.
    #[arg(long)]
    session: Option<String>,
}

#[derive(Args, Debug, Clone)]
struct RunArgs {
    /// Prompt text.
    #[arg(required = true)]
    prompt: Vec<String>,
    /// Resume a specific session instead of starting a new one.
    #[arg(long)]
    session: Option<String>,
    /// Print the turn result as JSON instead of the answer text.
    #[arg(long)]
    json: bool,
    /// Emit one JSON event per line (turns, tools, approvals, errors).
    /// Machine mode: stdout carries only events. Exit codes: 0 finished,
    /// 1 failed, 2 bad usage, 3 finished with approvals denied.
    #[arg(long, conflicts_with = "json")]
    jsonl: bool,
    /// Stream answer tokens to stdout as they arrive (no tool chatter).
    #[arg(long, conflicts_with_all = ["json", "jsonl"])]
    stream: bool,
}

#[derive(Subcommand, Debug, Clone)]
enum SessionCmd {
    /// List recent sessions.
    List {
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// Include internal learning-review sessions.
        #[arg(long)]
        all: bool,
        /// Print the sessions as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show a session transcript.
    Show {
        id: String,
        #[arg(long, default_value_t = 80)]
        limit: usize,
    },
    /// Search messages across all sessions.
    Search {
        query: String,
        #[arg(long, default_value_t = 10)]
        limit: usize,
    },
    /// Export a session to Markdown or JSON.
    Export {
        id: String,
        /// Output format: md, json, html or trajectory (JSONL for training).
        #[arg(long, default_value = "md")]
        format: String,
        /// Write to a file instead of stdout.
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Summarize what past sessions said about a topic (FTS hits -> one LLM summary).
    Recall {
        query: Vec<String>,
        #[arg(long, default_value_t = 10)]
        limit: usize,
    },
    /// Rewind a session to its first N stored messages (destructive; needs --yes).
    Rewind {
        id: String,
        /// Keep only the first N messages.
        #[arg(long)]
        at: usize,
        #[arg(long)]
        yes: bool,
    },
    /// Export every session into one trajectory JSONL file (batch training data).
    ExportAll {
        /// Output file (required).
        #[arg(long)]
        out: PathBuf,
        /// Include internal learning-review sessions.
        #[arg(long)]
        all: bool,
    },
    /// Show token/message totals for one session.
    Stats { id: String },
    /// Rename a session.
    Rename { id: String, title: Vec<String> },
    /// Delete a session and its messages.
    Delete {
        id: String,
        #[arg(long)]
        yes: bool,
    },
    /// Prune old sessions and their messages.
    Gc {
        /// Remove sessions not updated in this many days.
        #[arg(long, default_value_t = 30)]
        days: u32,
        /// Always keep this many of the most recent sessions.
        #[arg(long, default_value_t = 5)]
        keep: usize,
        /// Report what would be removed without deleting.
        #[arg(long)]
        dry_run: bool,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Copy a session into a child session at a message cutoff.
    Fork {
        id: String,
        /// Keep only the first N messages.
        #[arg(long)]
        at: Option<usize>,
        /// Title for the child session.
        #[arg(long)]
        title: Option<String>,
        /// Print the child session as JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug, Clone)]
enum MemoryCmd {
    /// Show both memory stores with usage.
    Show,
    /// Add a fact (defaults to MEMORY.md).
    Add {
        #[arg(long)]
        user: bool,
        text: Vec<String>,
    },
    /// Find duplicates and budget pressure, and optionally remove exact duplicates.
    Consolidate {
        /// memory, user or all (default).
        #[arg(long, default_value = "all")]
        target: String,
        /// Remove exact duplicates. Near duplicates are only reported.
        #[arg(long)]
        apply: bool,
        /// Print the plan as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Remove an entry by unique substring (defaults to MEMORY.md).
    Remove {
        #[arg(long)]
        user: bool,
        text: Vec<String>,
    },
    /// Search memory entries by substring.
    Search { query: Vec<String> },
    /// Print the memory file paths.
    Path,
}

#[derive(Subcommand, Debug, Clone)]
enum SkillsCmd {
    /// List installed skills.
    List {
        /// Print the skills as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Print a skill's SKILL.md and support files.
    View { name: String },
    /// Print the skills directory.
    Path,
    /// Archive a local skill (moves it to .archive).
    Archive {
        name: String,
        #[arg(long)]
        yes: bool,
    },
    /// Search installed skills by name, description or category.
    Search { query: Vec<String> },
    /// Install a skill from an https URL (SKILL.md) or a local file/directory.
    Install {
        /// https:// URL of a SKILL.md file, or a local skill file/directory.
        source: String,
        /// Destination skill name (default: derived from the source).
        #[arg(long)]
        name: Option<String>,
    },
}

#[derive(Subcommand, Debug, Clone)]
enum ConfigCmd {
    /// Print the effective configuration (secrets redacted).
    Show,
    /// Read one dotted key.
    Get { key: String },
    /// Set one dotted key (JSON scalar, array or object).
    Set { key: String, value: String },
    /// Print the config file path.
    Path,
    /// Open the config file in $VISUAL/$EDITOR (falls back to vi/notepad).
    Edit,
}

#[derive(Subcommand, Debug, Clone)]
enum ProviderCmd {
    /// List configured providers and credential status.
    List,
    /// Add or replace an OpenAI-compatible or Anthropic-compatible provider.
    Add(ProviderAddArgs),
    /// Remove a provider that is not active.
    Remove {
        name: String,
        #[arg(long)]
        yes: bool,
    },
    /// Send one tiny completion through a provider (costs tokens).
    Test {
        name: Option<String>,
        #[arg(long)]
        model: Option<String>,
    },
    /// List the models the provider actually serves (upstream /models).
    Models {
        name: Option<String>,
        /// Print model ids as JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Args, Debug, Clone)]
struct ProviderAddArgs {
    /// Provider name used by --provider (letters, digits, -, _).
    name: String,
    /// Wire format: openai or anthropic.
    #[arg(long, default_value = "openai")]
    kind: String,
    /// API base URL, e.g. https://gateway.example.com/v1.
    #[arg(long)]
    base_url: String,
    /// Default model for this provider.
    #[arg(long)]
    model: Option<String>,
    /// Auth style: auto, bearer, x-api-key, api-key, none.
    #[arg(long, default_value = "auto")]
    auth: String,
    /// Environment variable holding the API key.
    #[arg(long)]
    api_key_env: Option<String>,
    /// Context window in tokens.
    #[arg(long, default_value_t = 128_000)]
    context_window: usize,
    /// Extra header, repeatable: --header "X-Key: value".
    #[arg(long = "header", value_name = "NAME: VALUE")]
    headers: Vec<String>,
    /// Replace an existing provider with the same name.
    #[arg(long)]
    force: bool,
    /// Make this provider active after adding it.
    #[arg(long)]
    set_default: bool,
}

#[cfg(unix)]
fn reset_sigpipe() {
    // Rust ignores SIGPIPE by default, so `d-agent tools | head` would panic
    // on a closed stdout. Restore the conventional Unix behavior instead.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
}

#[cfg(not(unix))]
fn reset_sigpipe() {}

fn main() {
    reset_sigpipe();
    // The top-level async state machine is large (every subcommand arm
    // lives in it). Windows gives the main thread a 1 MiB stack, which
    // overflowed at startup; run on a thread with a generous stack.
    let worker = std::thread::Builder::new()
        .name("d-agent-main".into())
        .stack_size(128 * 1024 * 1024)
        .spawn(|| {
            // Multi-threaded: channel approvals use block_in_place while a
            // tool waits for /approve, which a current-thread runtime forbids.
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("building tokio runtime");
            runtime.block_on(run())
        })
        .expect("spawning main thread");
    match worker.join() {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            eprintln!("d-agent: {err:#}");
            std::process::exit(1);
        }
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

async fn run() -> Result<()> {
    let cli = Cli::parse();
    let paths = Paths::discover(cli.home.clone(), cli.profile.clone())?;
    let existed = paths.config_file().exists() || paths.legacy_config_file().exists();
    let mut cfg = Config::load(&paths)?;
    if !existed {
        // Persist detected defaults without any resolved secret.
        let mut initial = Config::defaults();
        initial.agent.provider = cfg.agent.provider.clone();
        initial.agent.model = cfg.agent.model.clone();
        initial.save(&paths)?;
        ensure_env_example(&paths)?;
    }

    let provider_cmd = matches!(&cli.command, Some(Commands::Provider { .. }));
    if !provider_cmd {
        apply_cli_provider_overrides(&mut cfg, &cli)?;
    }

    if let Some(provider) = &cli.provider {
        if !cfg.providers.contains_key(provider) {
            bail!(
                "unknown provider '{provider}'. Known providers: {}. Add one with \
                 `d-agent provider add {provider} --kind openai --base-url <URL> --model <MODEL>`, \
                 or pass --endpoint/--provider-kind for a one-off run.",
                known_providers(&cfg)
            );
        }
        if cli.model.is_none() {
            if let Some(model) = cfg.providers[provider]
                .model
                .clone()
                .or_else(|| default_model_for(provider).map(str::to_string))
            {
                cfg.agent.model = model;
            }
        }
        cfg.agent.provider = provider.clone();
    }
    if let Some(model) = cli.model.as_ref().filter(|_| !provider_cmd) {
        if cli.provider.is_some() {
            cfg.agent.model = model.clone();
        } else {
            apply_model_setting(&mut cfg, model)?;
        }
    }
    if cli.yolo {
        cfg.security.approval_mode = d_agent::config::ApprovalMode::Never;
    }

    match cli.command.clone() {
        None => {
            d_agent::tui::run(
                cfg,
                paths,
                d_agent::tui::TuiOptions {
                    resume: None,
                    continue_latest: false,
                    yolo: cli.yolo,
                    no_learning: cli.no_learning,
                },
            )
            .await
        }
        Some(Commands::Chat(args)) => {
            let choice = if let Some(session) = args.session {
                SessionChoice::Id(session)
            } else if args.continue_session {
                SessionChoice::Latest
            } else {
                SessionChoice::New
            };
            if let Some(prompt) = args.prompt {
                let prompt = resolve_stdin_prompt(&prompt)?;
                one_shot(
                    &cfg,
                    &paths,
                    &cli,
                    &prompt,
                    choice,
                    false,
                    false,
                    args.stream,
                )
                .await
                .map(|_| ())
            } else {
                interactive(cfg, paths, cli).await
            }
        }
        Some(Commands::Run(args)) => {
            let choice = args
                .session
                .map(SessionChoice::Id)
                .unwrap_or(SessionChoice::New);
            let prompt_text = resolve_stdin_prompt(&args.prompt.join(" "))?;
            let code = one_shot(
                &cfg,
                &paths,
                &cli,
                &prompt_text,
                choice,
                args.json,
                args.jsonl,
                args.stream,
            )
            .await?;
            if code != 0 {
                std::process::exit(code);
            }
            Ok(())
        }
        Some(Commands::Sessions { cmd }) => match cmd {
            SessionCmd::Recall { query, limit } => {
                cmd_recall(&cfg, &paths, &query.join(" "), limit).await
            }
            other => cmd_sessions(&paths, other),
        },
        Some(Commands::Memory { cmd }) => cmd_memory(&cfg, &paths, cmd),
        Some(Commands::Skills { cmd }) => cmd_skills(&cfg, &paths, cmd),
        Some(Commands::Config { cmd }) => cmd_config(&cfg, &paths, cmd),
        Some(Commands::Provider { cmd }) => cmd_provider(&cfg, &paths, cmd).await,
        Some(Commands::Gateway {
            host,
            port,
            token,
            token_env,
            cors,
            max_concurrent,
            live_stream,
            rate_limit,
            token_cap,
            pidfile,
        }) => {
            let token = token
                .or_else(|| std::env::var(token_env).ok())
                .filter(|t| !t.trim().is_empty());
            d_agent::gateway::serve(
                cfg,
                paths,
                d_agent::gateway::GatewayOptions {
                    host,
                    port,
                    token,
                    cors,
                    max_concurrent,
                    live_stream,
                    rate_limit_per_minute: rate_limit,
                    token_cap_tokens: token_cap,
                    pidfile,
                },
            )
            .await
        }
        Some(Commands::Cron { cmd }) => cmd_cron(&cfg, &paths, cmd).await,
        Some(Commands::Mcp { cmd }) => cmd_mcp(&cfg, &paths, cmd).await,
        Some(Commands::Report { out, json }) => cmd_report(&cfg, &paths, out, json),
        Some(Commands::Z {
            prompt,
            usage_file,
            session,
        }) => {
            let prompt = resolve_stdin_prompt(&prompt.join(" "))?;
            if prompt.trim().is_empty() {
                bail!("usage: d-agent z \"prompt\" (or pipe with '-')");
            }
            let choice = session.map(SessionChoice::Id).unwrap_or(SessionChoice::New);
            let mut agent = create_agent(&cfg, &paths, &cli, false, choice)?;
            let result = agent.run_turn(&prompt, &NoopCallbacks).await;
            match result {
                Ok(turn) => {
                    if let Some(path) = &usage_file {
                        let payload = serde_json::json!({
                            "session_id": turn.session_id,
                            "turns": turn.turns,
                            "tool_calls": turn.tool_calls,
                            "prompt_tokens": turn.usage.prompt_tokens,
                            "completion_tokens": turn.usage.completion_tokens,
                            "total_tokens": turn.usage.total_tokens,
                            "provider": turn.provider,
                            "model": turn.model,
                            "duration_ms": turn.duration_ms,
                        });
                        if let Some(parent) = path.parent() {
                            if !parent.as_os_str().is_empty() {
                                std::fs::create_dir_all(parent).ok();
                            }
                        }
                        if let Err(err) =
                            std::fs::write(path, serde_json::to_string_pretty(&payload)?)
                        {
                            eprintln!("usage-file write failed: {err}");
                        }
                    }
                    if turn.text.trim().is_empty() {
                        std::process::exit(1);
                    }
                    println!("{}", turn.text.trim());
                    Ok(())
                }
                Err(err) => {
                    eprintln!("d-agent: {err:#}");
                    std::process::exit(2);
                }
            }
        }
        Some(Commands::Tui {
            resume,
            continue_session,
        }) => {
            d_agent::tui::run(
                cfg,
                paths,
                d_agent::tui::TuiOptions {
                    resume,
                    continue_latest: continue_session,
                    yolo: cli.yolo,
                    no_learning: cli.no_learning,
                },
            )
            .await
        }
        Some(Commands::Model { reference }) => {
            match reference {
                None => println!("{}/{}", cfg.agent.provider, cfg.agent.model),
                Some(reference) => {
                    apply_model_setting(&mut cfg, &reference)?;
                    cfg.save(&paths)?;
                    println!(
                        "Model set to {}/{}. Start a new session (or run /new) to apply it.",
                        cfg.agent.provider, cfg.agent.model
                    );
                }
            }
            Ok(())
        }
        Some(Commands::Profiles) => cmd_profiles(&paths),
        Some(Commands::Insights { json, days }) => {
            let store = SessionStore::open(&paths.state_db())?;
            print_insights(&cfg, &store, json, days)
        }
        Some(Commands::Journey { limit, json }) => {
            let store = SessionStore::open(&paths.state_db())?;
            print_journey(&cfg, &store, limit, json)
        }
        Some(Commands::Doctor { network, json, fix }) => {
            doctor(&cfg, &paths, network, json, fix).await
        }
        Some(Commands::Tools { enable, disable }) => cmd_tools(&cfg, &paths, enable, disable),
        Some(Commands::Learn { topic }) => {
            if topic.is_empty() {
                bail!("usage: d-agent learn <topic>");
            }
            let prompt = learn_prompt(&topic.join(" "));
            one_shot(
                &cfg,
                &paths,
                &cli,
                &prompt,
                SessionChoice::New,
                false,
                false,
                false,
            )
            .await
            .map(|_| ())
        }
        Some(Commands::Refine { session }) => {
            let choice = session
                .map(SessionChoice::Id)
                .unwrap_or(SessionChoice::Latest);
            let mut agent = create_agent(&cfg, &paths, &cli, false, choice)?;
            let outcome = agent.manual_review(&NoopCallbacks).await?;
            println!("{}", outcome.notice());
            Ok(())
        }
        Some(Commands::Completion { shell }) => cmd_completion(&shell),
        Some(Commands::Version) => {
            println!("D Agent {VERSION}");
            Ok(())
        }
        Some(Commands::Setup(args)) => cmd_setup(&cfg, &paths, &cli, args).await,
        Some(Commands::Channels { cmd }) => cmd_channels(&cfg, &paths, cmd).await,
        Some(Commands::Personality { cmd }) => cmd_personality(&cfg, &paths, cmd),
        Some(Commands::ImportAgent(args)) => cmd_import_agent(&paths, *args),
        Some(Commands::Claw { cmd }) => match cmd {
            ClawCmd::Migrate(args) => cmd_import_agent(&paths, *args),
        },
        Some(Commands::Update { apply, channel }) => {
            cmd_update(&paths, apply, channel.as_deref()).await
        }
        Some(Commands::Docs { cmd }) => cmd_docs(cmd),
        Some(Commands::Bundle { cmd }) => cmd_bundle(&cfg, &paths, cmd),
        Some(Commands::Symbols {
            query,
            root,
            refresh,
            limit,
            json,
        }) => cmd_symbols(&paths, query.as_deref(), root, refresh, limit, json),
    }
}

#[derive(Clone)]
enum SessionChoice {
    New,
    Latest,
    Id(String),
}

fn create_agent(
    cfg: &Config,
    paths: &Paths,
    cli: &Cli,
    interactive: bool,
    choice: SessionChoice,
) -> Result<Agent> {
    let approver = if interactive {
        Some(Arc::new(StdinApprover) as Arc<dyn Approver>)
    } else {
        None
    };
    create_agent_with_approver(cfg, paths, cli, interactive, choice, approver, None)
}

fn create_agent_with_approver(
    cfg: &Config,
    paths: &Paths,
    cli: &Cli,
    interactive: bool,
    choice: SessionChoice,
    approver: Option<Arc<dyn Approver>>,
    tool_output: Option<Arc<dyn ToolOutput>>,
) -> Result<Agent> {
    let options = AgentOptions {
        interactive,
        automatic_learning: !cli.no_learning,
        approver,
        tool_output,
        delegate_depth: 0,
        cwd: None,
        title: None,
        quiet: cli.quiet,
        platform: "cli".into(),
    };
    match choice {
        SessionChoice::New => Agent::new(cfg.clone(), paths.clone(), options),
        SessionChoice::Latest => Agent::resume_latest(cfg.clone(), paths.clone(), options)
            .with_context(|| "could not resume the latest session; start a new one instead"),
        SessionChoice::Id(id) => Agent::resume(cfg.clone(), paths.clone(), options, &id),
    }
}

/// `run --stream`: answer text only, token by token. Tool activity and
/// learning notices stay off stdout so the stream pipes cleanly.
struct StreamCallbacks {
    streamed: std::sync::atomic::AtomicBool,
}

impl StreamCallbacks {
    fn new() -> Self {
        Self {
            streamed: std::sync::atomic::AtomicBool::new(false),
        }
    }
}

impl AgentCallbacks for StreamCallbacks {
    fn on_assistant_delta(&self, text: &str) {
        use std::io::Write;
        self.streamed
            .store(true, std::sync::atomic::Ordering::Relaxed);
        print!("{text}");
        let _ = std::io::stdout().flush();
    }

    fn on_assistant_text(&self, text: &str) {
        if self
            .streamed
            .swap(false, std::sync::atomic::Ordering::Relaxed)
        {
            println!();
        } else if !text.trim().is_empty() {
            println!("{text}");
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn one_shot(
    cfg: &Config,
    paths: &Paths,
    cli: &Cli,
    prompt: &str,
    choice: SessionChoice,
    json: bool,
    jsonl: bool,
    stream: bool,
) -> Result<i32> {
    if jsonl {
        return Ok(one_shot_events(cfg, paths, cli, prompt, choice).await);
    }
    let mut agent = create_agent(cfg, paths, cli, false, choice)?;
    fire_session_event(
        cfg,
        "session_start",
        agent.session_id(),
        &agent.provider(),
        &agent.model(),
    )
    .await;
    let prompt = commands::resolve_prompt(paths, prompt)?;
    let result = if json {
        // JSON mode owns stdout: no deltas, no final text, no notices.
        agent.run_turn(&prompt, &NoopCallbacks).await?
    } else if stream {
        agent.run_turn(&prompt, &StreamCallbacks::new()).await?
    } else {
        let callbacks = if cli.quiet {
            ConsoleCallbacks::quiet()
        } else {
            ConsoleCallbacks::new(cfg)
        };
        agent.run_turn(&prompt, &callbacks).await?
    };
    if result.text.trim().is_empty() {
        bail!(
            "the model produced no final answer ({} turns, {} tool calls)",
            result.turns,
            result.tool_calls
        );
    }
    if json {
        let mut payload = turn_report(&result);
        payload["session_id"] = serde_json::json!(result.session_id);
        println!("{}", serde_json::to_string_pretty(&payload)?);
    }
    fire_session_event(
        cfg,
        "session_end",
        agent.session_id(),
        &agent.provider(),
        &agent.model(),
    )
    .await;
    Ok(0)
}

/// `run --jsonl`: stdout carries typed events only. Human output, warnings and
/// notices are suppressed (hooks still report on stderr) so a consumer can read
/// the stream without scraping. Every outcome is reported in-stream and as an
/// exit code instead of an `anyhow` error.
async fn one_shot_events(
    cfg: &Config,
    paths: &Paths,
    cli: &Cli,
    prompt: &str,
    choice: SessionChoice,
) -> i32 {
    use d_agent::headless::{
        DenyApprover, EventSink, JsonlCallbacks, EXIT_APPROVAL_DENIED, EXIT_ERROR, EXIT_OK,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    let sink = EventSink::stdout();
    d_agent::headless::install_cancel_handler(sink.clone());
    let denied = Arc::new(AtomicUsize::new(0));
    let approver =
        Some(Arc::new(DenyApprover::new(sink.clone(), denied.clone())) as Arc<dyn Approver>);
    let tool_output = Some(
        Arc::new(d_agent::headless::JsonlToolOutput::new(sink.clone())) as Arc<dyn ToolOutput>,
    );
    let mut agent =
        match create_agent_with_approver(cfg, paths, cli, false, choice, approver, tool_output) {
            Ok(agent) => agent,
            Err(err) => {
                sink.error("config", format!("{err:#}"));
                sink.run_end("error", serde_json::json!({ "approvals_denied": 0 }));
                return EXIT_ERROR;
            }
        };
    sink.set_session(agent.session_id());
    let cwd = std::env::current_dir()
        .map(|path| path.display().to_string())
        .unwrap_or_default();
    sink.emit(
        "run.start",
        serde_json::json!({
            "prompt": prompt,
            "cwd": cwd,
            "provider": agent.provider(),
            "model": agent.model(),
            "version": VERSION,
            "interactive": false,
        }),
    );
    fire_session_event(
        cfg,
        "session_start",
        agent.session_id(),
        &agent.provider(),
        &agent.model(),
    )
    .await;

    let callbacks = JsonlCallbacks::new(sink.clone());
    let result = match commands::resolve_prompt(paths, prompt) {
        Ok(prompt) => agent
            .run_turn(&prompt, &callbacks)
            .await
            .map_err(|err| ("agent", format!("{err:#}"))),
        Err(err) => Err(("prompt", format!("{err:#}"))),
    };
    let denied_count = denied.load(Ordering::Relaxed);
    let outcome = match result {
        Ok(result) if !result.text.trim().is_empty() => {
            let status = if denied_count > 0 { "denied" } else { "ok" };
            let mut fields = turn_report(&result);
            fields["approvals_denied"] = serde_json::json!(denied_count);
            Ok((status, fields))
        }
        Ok(result) => Err((
            "empty_answer",
            format!(
                "the model produced no final answer ({} turns, {} tool calls)",
                result.turns, result.tool_calls
            ),
        )),
        Err(failure) => Err(failure),
    };

    let code = match outcome {
        Ok((status, fields)) => {
            sink.run_end(status, fields);
            if denied_count > 0 {
                EXIT_APPROVAL_DENIED
            } else {
                EXIT_OK
            }
        }
        Err((kind, message)) => {
            sink.error(kind, message);
            sink.run_end(
                "error",
                serde_json::json!({ "approvals_denied": denied_count }),
            );
            EXIT_ERROR
        }
    };
    fire_session_event(
        cfg,
        "session_end",
        agent.session_id(),
        &agent.provider(),
        &agent.model(),
    )
    .await;
    code
}

/// The fields reported by both `run --json` and the JSONL `run.end` event.
fn turn_report(result: &TurnResult) -> serde_json::Value {
    serde_json::json!({
        "text": result.text,
        "turns": result.turns,
        "tool_calls": result.tool_calls,
        "provider": result.provider,
        "model": result.model,
        "duration_ms": result.duration_ms,
        "usage": {
            "prompt_tokens": result.usage.prompt_tokens,
            "completion_tokens": result.usage.completion_tokens,
            "total_tokens": result.usage.total_tokens,
        },
        "learning": result.learning.as_ref().map(|learning| serde_json::json!({
            "ran": learning.ran,
            "reason": learning.reason,
            "changes": learning.changes,
            "prompt_tokens": learning.prompt_tokens,
            "completion_tokens": learning.completion_tokens,
        })),
    })
}

/// Fire a session-level hook event. Failures are reported on stderr and never
/// abort the run.
async fn fire_session_event(
    cfg: &Config,
    event: &str,
    session_id: &str,
    provider: &str,
    model: &str,
) {
    if !cfg.hooks.enabled {
        return;
    }
    let commands: &[String] = match event {
        "session_start" => &cfg.hooks.session_start,
        "session_end" => &cfg.hooks.session_end,
        _ => &[],
    };
    if commands.is_empty() {
        return;
    }
    let payload = hook_api::payload(event, session_id, provider, model);
    let outcomes = hook_api::fire(
        commands,
        event,
        &payload,
        std::time::Duration::from_secs(cfg.hooks.timeout_secs),
    )
    .await;
    if let Err(err) = hook_api::summarize(event, &outcomes) {
        eprintln!("warning: {err:#}");
    }
}

async fn interactive(mut cfg: Config, paths: Paths, cli: Cli) -> Result<()> {
    let mut agent = create_agent(&cfg, &paths, &cli, true, SessionChoice::New)?;
    print_banner(&cfg, &agent, &paths);
    fire_session_event(
        &cfg,
        "session_start",
        agent.session_id(),
        &agent.provider(),
        &agent.model(),
    )
    .await;
    let mut editor = DefaultEditor::new().context("starting line editor")?;
    let _ = editor.set_max_history_size(cfg.ui.history_size.max(10));
    let history = paths.history_file();
    let _ = editor.load_history(&history);

    loop {
        match editor.readline("d-agent> ") {
            Ok(line) => {
                let line = line.trim().to_string();
                if line.is_empty() {
                    continue;
                }
                let _ = editor.add_history_entry(line.as_str());
                if line.starts_with('/') {
                    if matches!(
                        handle_slash(&line, &mut agent, &mut cfg, &paths, &cli).await?,
                        SlashAction::Quit
                    ) {
                        break;
                    }
                    continue;
                }
                if let Some(command) = line.strip_prefix('!') {
                    match run_shell_captured(command, cfg.security.terminal_timeout_secs).await {
                        Ok((output, code)) => {
                            if !output.trim().is_empty() {
                                println!("{}", output.trim_end());
                            }
                            println!("[exit {}]", code);
                        }
                        Err(err) => eprintln!("shell: {err:#}"),
                    }
                    continue;
                }
                let callbacks = if cli.quiet {
                    ConsoleCallbacks::quiet()
                } else {
                    ConsoleCallbacks::new(&agent.config().clone())
                };
                if let Err(err) = agent.run_turn(&line, &callbacks).await {
                    eprintln!("error: {err:#}");
                }
            }
            Err(ReadlineError::Interrupted) => {
                eprintln!("(interrupted — /exit to quit)");
            }
            Err(ReadlineError::Eof) => break,
            Err(err) => bail!("input error: {err}"),
        }
    }
    let _ = editor.save_history(&history);
    fire_session_event(
        &cfg,
        "session_end",
        agent.session_id(),
        &agent.provider(),
        &agent.model(),
    )
    .await;
    println!("Goodbye.");
    Ok(())
}

#[derive(PartialEq, Eq)]
enum SlashAction {
    Continue,
    Quit,
}

async fn handle_slash(
    line: &str,
    agent: &mut Agent,
    cfg: &mut Config,
    paths: &Paths,
    cli: &Cli,
) -> Result<SlashAction> {
    let mut parts = line.trim_start_matches('/').split_whitespace();
    let command = parts.next().unwrap_or("").to_ascii_lowercase();
    let rest = parts.collect::<Vec<_>>().join(" ");
    match command.as_str() {
        "exit" | "quit" | "q" => return Ok(SlashAction::Quit),
        "help" | "h" | "?" => {
            print_help(cfg);
            let custom = commands::discover(paths);
            if !custom.is_empty() {
                println!();
                println!(
                    "{}",
                    bold(cfg.ui.color && console::colors_enabled(), "Custom commands")
                );
                for cmd in &custom {
                    let description = cmd.description.as_deref().unwrap_or("prompt template");
                    println!("  /{:<16} {}", cmd.name, description);
                }
            }
        }
        "new" | "restart" => {
            *agent = create_agent(cfg, paths, cli, true, SessionChoice::New)?;
            if command == "restart" {
                println!("Started a fresh session. (The process restarts via your supervisor.)");
            }
            print_banner(cfg, agent, paths);
        }
        "session" => {
            if rest.is_empty() {
                println!("Current session: {}", agent.session_id());
            } else {
                *agent = create_agent(cfg, paths, cli, true, SessionChoice::Id(rest))?;
                print_banner(cfg, agent, paths);
            }
        }
        "sessions" => print_sessions(&SessionStore::open(&paths.state_db())?, 20, false, false)?,
        "status" => print_status(agent, paths)?,
        "model" => {
            if rest.is_empty() {
                println!("Current model: {}/{}", agent.provider(), agent.model());
                println!("Usage: /model <provider>/<model>");
            } else {
                apply_model_setting(cfg, &rest)?;
                cfg.save(paths)?;
                *agent = create_agent(cfg, paths, cli, true, SessionChoice::New)?;
                println!(
                    "Model set to {}/{}. New session started.",
                    cfg.agent.provider, cfg.agent.model
                );
                print_banner(cfg, agent, paths);
            }
        }
        "personality" => {
            if rest.is_empty() {
                match &cfg.agent.personality {
                    Some(active) => println!("Active personality: {active}"),
                    None => println!("No personality selected (SOUL.md / default identity)."),
                }
                let names = personality_names(paths);
                if names.is_empty() {
                    println!("No personalities yet. Create one: d-agent personality set <name> --text \"...\"");
                } else {
                    println!("Available: {}", names.join(", "));
                }
                println!("Usage: /personality <name|none>");
            } else if rest == "none" {
                cfg.agent.personality = None;
                cfg.save(paths)?;
                *agent = create_agent(cfg, paths, cli, true, SessionChoice::New)?;
                println!("Personality cleared. New session started.");
                print_banner(cfg, agent, paths);
            } else {
                match paths.personality_file(&rest) {
                    Ok(file) if file.exists() => {
                        cfg.agent.personality = Some(rest.clone());
                        cfg.save(paths)?;
                        *agent = create_agent(cfg, paths, cli, true, SessionChoice::New)?;
                        println!("Personality '{rest}' selected. New session started.");
                        print_banner(cfg, agent, paths);
                    }
                    Ok(_) => println!(
                        "Personality '{rest}' not found in {}. Create it with `d-agent personality set {rest} --text \"...\"`.",
                        paths.personalities_dir().display()
                    ),
                    Err(err) => println!("invalid personality name: {err}"),
                }
            }
        }
        "memory" => handle_memory_slash(&rest, paths, cfg)?,
        "skills" => print_skills_list(cfg, paths, agent.cwd(), false)?,
        "skill" => {
            if rest.is_empty() {
                println!("Usage: /skill <name>");
            } else {
                match agent.inject_skill(&rest) {
                    Ok(name) => {
                        println!("Loaded skill '{name}' into this session's context.");
                    }
                    Err(err) => eprintln!("could not load skill: {err:#}"),
                }
            }
        }
        "journey" => {
            let limit = rest.parse::<usize>().unwrap_or(25).clamp(1, 200);
            print_journey(cfg, &SessionStore::open(&paths.state_db())?, limit, false)?;
        }
        "insights" => {
            let days = rest.parse::<u32>().ok().filter(|d| *d > 0);
            print_insights(cfg, &SessionStore::open(&paths.state_db())?, false, days)?
        }
        "usage" => print_status(agent, paths)?,
        "title" => {
            if rest.is_empty() {
                println!("Session title: {}", agent.session().title);
            } else {
                match agent.set_title(&rest) {
                    Ok(()) => println!("Title set to '{rest}'."),
                    Err(err) => eprintln!("title error: {err:#}"),
                }
            }
        }
        "rewind" => match rest.parse::<usize>() {
            Ok(keep) => match agent.rewind_to(keep) {
                Ok(0) => println!("Nothing to rewind (kept first {keep} messages)."),
                Ok(n) => println!("Rewound: removed {n} message(s), kept first {keep}."),
                Err(err) => eprintln!("rewind error: {err:#}"),
            },
            Err(_) => println!("Usage: /rewind <messages-to-keep>"),
        },
        "retry" => {
            let callbacks = ConsoleCallbacks::new(cfg);
            if let Err(err) = agent.retry_last(&callbacks).await {
                eprintln!("retry error: {err:#}");
            }
        }
        "undo" => match agent.undo_last_turn() {
            Ok(0) => println!("Nothing to undo."),
            Ok(n) => println!("Removed the last exchange ({n} message(s))."),
            Err(err) => eprintln!("undo error: {err:#}"),
        },
        "tools" => {
            let _ = cmd_tools(cfg, paths, None, None);
        }
        "config" => {
            println!("Config: {}", paths.config_file().display());
            println!("Use `d-agent config show` in a shell, or /model to change models.");
        }
        "learn" => {
            if rest.is_empty() {
                println!("Usage: /learn <topic>. The agent will inspect the workspace and author a skill.");
            } else {
                let prompt = learn_prompt(&rest);
                let callbacks = ConsoleCallbacks::new(cfg);
                if let Err(err) = agent.run_turn(&prompt, &callbacks).await {
                    eprintln!("error: {err:#}");
                }
            }
        }
        "refine" => {
            let callbacks = ConsoleCallbacks::new(cfg);
            if let Err(err) = agent.manual_review(&callbacks).await {
                eprintln!("review error: {err:#}");
            }
        }
        "compact" => {
            let callbacks = ConsoleCallbacks::new(cfg);
            match agent.compact(&callbacks).await {
                Ok(true) => println!("Context compacted."),
                Ok(false) => println!("Nothing to compact."),
                Err(err) => eprintln!("compact error: {err:#}"),
            }
        }
        "clear" => {
            let _ = console::Term::stdout().clear_screen();
        }
        "history" => {
            let limit = rest.parse::<usize>().unwrap_or(20).clamp(1, 200);
            let store = SessionStore::open(&paths.state_db())?;
            let messages = store.session_tail_messages(agent.session_id(), limit)?;
            if messages.is_empty() {
                println!("No messages yet.");
            }
            for message in &messages {
                let role = match message.role {
                    Role::User => "you",
                    Role::Assistant => "agent",
                    Role::Tool => "tool",
                    Role::System => "system",
                };
                if message.content.trim().is_empty() {
                    continue;
                }
                println!(
                    "{role:>6} | {}",
                    truncate_chars(&message.content.replace('\n', " "), 160)
                );
            }
        }
        "save" => {
            let mut parts = rest.split_whitespace();
            let format = parts.next().unwrap_or("md");
            let out = parts.next().map(PathBuf::from);
            let store = SessionStore::open(&paths.state_db())?;
            let session = store
                .get_session(agent.session_id())?
                .ok_or_else(|| anyhow!("session not found"))?;
            let messages = store.session_messages_all(agent.session_id())?;
            let content = match format {
                "json" => export::to_json(&session, &messages)?,
                "html" => export::to_html(&session, &messages),
                "trajectory" | "jsonl" => export::to_trajectory(&session, &messages)?,
                _ => export::to_markdown(&session, &messages),
            };
            match out {
                Some(path) => {
                    std::fs::write(&path, content)
                        .with_context(|| format!("writing {}", path.display()))?;
                    println!("Saved session to {}", path.display());
                }
                None => print!("{content}"),
            }
        }
        "branch" => {
            let store = SessionStore::open(&paths.state_db())?;
            let count = store.message_count(agent.session_id())? as usize;
            let title = if rest.is_empty() {
                None
            } else {
                Some(rest.as_str())
            };
            let child = store.fork_session(agent.session_id(), Some(count), title)?;
            let child_id = child.id.clone();
            drop(store);
            *agent = create_agent(cfg, paths, cli, true, SessionChoice::Id(child_id.clone()))?;
            println!("Branched into session {child_id} ({} messages).", count);
            print_banner(cfg, agent, paths);
        }
        "snapshot" => handle_snapshot(&rest, cfg, paths)?,
        "profile" => {
            println!("Profile: {}", paths.profile);
            println!("Home:    {}", paths.root.display());
            println!("Config:  {}", paths.config_file().display());
            println!("Model:   {}/{}", cfg.agent.provider, cfg.agent.model);
            println!("Session: {}", agent.session_id());
        }
        "resume" => {
            let store = SessionStore::open(&paths.state_db())?;
            let sessions = store.list_sessions(10, false)?;
            if sessions.is_empty() {
                println!("No sessions yet.");
            } else if rest.is_empty() {
                for (index, session) in sessions.iter().enumerate() {
                    println!(
                        "  {}. {}  {}  {}",
                        index + 1,
                        session.id,
                        short_time(&session.updated_at),
                        truncate_chars(&session.title, 60)
                    );
                }
                println!("Resume with /resume <number|id> or /session <id>.");
            } else if let Ok(number) = rest.parse::<usize>() {
                match sessions.get(number.saturating_sub(1)) {
                    Some(session) => {
                        let id = session.id.clone();
                        *agent =
                            create_agent(cfg, paths, cli, true, SessionChoice::Id(id.clone()))?;
                        println!("Resumed {id}.");
                        print_banner(cfg, agent, paths);
                    }
                    None => println!("No session at position {rest}."),
                }
            } else {
                *agent = create_agent(cfg, paths, cli, true, SessionChoice::Id(rest.clone()))?;
                println!("Resumed {rest}.");
                print_banner(cfg, agent, paths);
            }
        }
        "agents" | "tasks" => {
            print_bg_tasks();
        }
        "bg" => {
            if rest.is_empty() {
                println!("Usage: /bg <prompt>");
            } else {
                spawn_background_task(cfg.clone(), paths.clone(), rest.clone());
                println!("Started background task. /agents lists running work.");
            }
        }
        other => {
            if let Some(cmd) = commands::find(paths, other) {
                let expanded = cmd.expand(&rest);
                let description = cmd.description.as_deref().unwrap_or("custom command");
                println!("Running custom command /{} ({description})", cmd.name);
                let callbacks = ConsoleCallbacks::new(cfg);
                if let Err(err) = agent.run_turn(&expanded, &callbacks).await {
                    eprintln!("error: {err:#}");
                }
            } else {
                match agent.inject_skill(other) {
                    Ok(name) => println!("Loaded skill '{name}' into this session's context."),
                    Err(_) => println!("Unknown command '/{other}'. Type /help."),
                }
            }
        }
    }
    Ok(SlashAction::Continue)
}

/// Runs a shell command for REPL shell mode (`!cmd`), returning output
/// and exit code. The child is killed on timeout.
async fn run_shell_captured(command: &str, timeout_secs: u64) -> Result<(String, i32)> {
    let shell = d_agent::util::shell_command_line();
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(timeout_secs.clamp(1, 600)),
        tokio::process::Command::new(&shell.program)
            .args(&shell.args)
            .arg(command)
            .kill_on_drop(true)
            .stdin(std::process::Stdio::null())
            .output(),
    )
    .await
    .map_err(|_| anyhow!("command timed out after {timeout_secs}s"))?
    .map_err(|e| anyhow!("running command: {e}"))?;
    let mut text = String::from_utf8_lossy(&output.stdout).to_string();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    Ok((text, output.status.code().unwrap_or(-1)))
}

#[derive(Default)]
struct BgTasks {
    tasks: std::sync::Mutex<Vec<BgTaskHandle>>,
}

struct BgTaskHandle {
    id: String,
    prompt: String,
    started: std::time::Instant,
    done: bool,
    summary: Option<String>,
}

fn bg_tasks() -> &'static BgTasks {
    static TASKS: std::sync::OnceLock<BgTasks> = std::sync::OnceLock::new();
    TASKS.get_or_init(BgTasks::default)
}

/// Launches a background agent turn in a fresh session, tracked for
/// `/agents`. Results print when finished; failures are recorded.
fn spawn_background_task(cfg: Config, paths: Paths, prompt: String) {
    let id = d_agent::util::new_id("bg");
    {
        let mut tasks = bg_tasks().tasks.lock().unwrap_or_else(|e| e.into_inner());
        tasks.push(BgTaskHandle {
            id: id.clone(),
            prompt: prompt.clone(),
            started: std::time::Instant::now(),
            done: false,
            summary: None,
        });
    }
    tokio::spawn(async move {
        let options = AgentOptions {
            interactive: false,
            automatic_learning: cfg.learning.enabled,
            approver: None,
            tool_output: None,
            delegate_depth: 0,
            cwd: None,
            title: Some(format!("bg: {}", truncate_chars(&prompt, 40))),
            quiet: true,
            platform: "cli".into(),
        };
        let outcome = match Agent::new(cfg, paths, options) {
            Ok(mut agent) => match agent.run_turn(&prompt, &ConsoleCallbacks::quiet()).await {
                Ok(turn) => {
                    eprintln!("\n[bg {id}] {}", truncate_chars(&turn.text, 2000));
                    Ok(format!(
                        "{} turn(s), {} tool call(s)",
                        turn.turns, turn.tool_calls
                    ))
                }
                Err(err) => {
                    eprintln!("\n[bg {id}] failed: {err:#}");
                    Err(format!("{err:#}"))
                }
            },
            Err(err) => Err(format!("{err:#}")),
        };
        let mut tasks = bg_tasks().tasks.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(task) = tasks.iter_mut().find(|t| t.id == id) {
            task.done = true;
            task.summary = Some(match outcome {
                Ok(summary) => summary,
                Err(err) => err,
            });
        }
    });
}

fn print_bg_tasks() {
    let tasks = bg_tasks().tasks.lock().unwrap_or_else(|e| e.into_inner());
    let running = tasks.iter().filter(|t| !t.done).count();
    if tasks.is_empty() {
        println!("No background tasks. Start one with /bg <prompt>.");
        return;
    }
    println!("Background tasks ({running} running):");
    for task in tasks.iter().rev().take(12) {
        let status = if task.done { "done" } else { "running" };
        println!(
            "  {}  {}  {}s  {}",
            task.id,
            status,
            task.started.elapsed().as_secs(),
            truncate_chars(&task.prompt, 60)
        );
        if let Some(summary) = &task.summary {
            println!("      {}", truncate_chars(summary, 120));
        }
    }
}

/// `/snapshot [create|restore <id>|list|prune]`: whole-profile snapshots
/// (config without secrets, memory, skills, personalities, SOUL) under
/// `<home>/snapshots/`, built on the bundle format.
fn handle_snapshot(rest: &str, cfg: &Config, paths: &Paths) -> Result<()> {
    let mut parts = rest.split_whitespace();
    let action = parts.next().unwrap_or("list");
    let arg = parts.next();
    let dir = paths.root.join("snapshots");
    std::fs::create_dir_all(&dir).ok();
    match action {
        "create" | "new" => {
            let id = d_agent::util::new_id("snap");
            let file = dir.join(format!("{id}.zip"));
            let count = d_agent::bundle::export_bundle(paths, cfg, &file)?;
            println!(
                "Snapshot {id} created ({count} files) at {}",
                file.display()
            );
        }
        "restore" => {
            let Some(id) = arg else {
                bail!("usage: /snapshot restore <id>");
            };
            let file = dir.join(format!("{id}.zip"));
            if !file.exists() {
                bail!("snapshot '{id}' not found in {}", dir.display());
            }
            let data = std::fs::read(&file)?;
            let plan = d_agent::bundle::plan_bundle(&data)?;
            println!("Restoring {} entries from {id}...", plan.entries.len());
            let written = d_agent::bundle::apply_bundle(paths, &data, true)?;
            println!(
                "Restored {} file(s). Restart or /new to load the restored config.",
                written.len()
            );
        }
        "prune" => {
            let keep = arg.and_then(|a| a.parse::<usize>().ok()).unwrap_or(5);
            let mut files: Vec<(std::time::SystemTime, PathBuf)> = std::fs::read_dir(&dir)?
                .flatten()
                .filter(|e| e.path().extension().and_then(|x| x.to_str()) == Some("zip"))
                .filter_map(|e| {
                    let meta = e.metadata().ok()?;
                    let modified = meta.modified().ok()?;
                    Some((modified, e.path()))
                })
                .collect();
            files.sort_by_key(|a| std::cmp::Reverse(a.0));
            let mut removed = 0usize;
            for (_, path) in files.into_iter().skip(keep) {
                if std::fs::remove_file(&path).is_ok() {
                    removed += 1;
                }
            }
            println!("Removed {removed} old snapshot(s), kept {keep}.");
        }
        _ => {
            let mut files: Vec<(std::time::SystemTime, PathBuf)> = std::fs::read_dir(&dir)?
                .flatten()
                .filter(|e| e.path().extension().and_then(|x| x.to_str()) == Some("zip"))
                .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
                .collect();
            files.sort_by_key(|a| std::cmp::Reverse(a.0));
            if files.is_empty() {
                println!("No snapshots yet. /snapshot create");
            }
            for (modified, path) in &files {
                let when: chrono::DateTime<chrono::Local> = (*modified).into();
                println!(
                    "  {}  {}",
                    path.file_stem().and_then(|s| s.to_str()).unwrap_or("?"),
                    when.format("%Y-%m-%d %H:%M")
                );
            }
        }
    }
    Ok(())
}

struct StdinApprover;

impl Approver for StdinApprover {
    fn approve(&self, _call_id: &str, prompt: &str) -> bool {
        eprintln!("\n{prompt}");
        print!("> ");
        let _ = std::io::stdout().flush();
        let mut line = String::new();
        if std::io::stdin().read_line(&mut line).is_err() {
            return false;
        }
        matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
    }
}

fn print_help(cfg: &Config) {
    let color = cfg.ui.color && console::colors_enabled();
    println!("{}", bold(color, "Commands"));
    println!("  /help              this list");
    println!("  /new               start a fresh session with the current config");
    println!("  /restart           start a fresh session (process restarts via its supervisor)");
    println!("  /session <id>      resume a session");
    println!("  /sessions          list recent sessions");
    println!("  /status            session, model and token usage");
    println!("  /model [ref]       show or change provider/model (starts a new session)");
    println!("  /personality [x]   show, select or clear a personality (none clears)");
    println!("  /memory            show both memory stores");
    println!("  /memory add <text>        add a fact to MEMORY.md");
    println!("  /memory add user <text>   add a fact to USER.md");
    println!("  /memory remove [user] <text>");
    println!("  /skills            list skills");
    println!("  /skill <name>      load a skill into this session (or /<skill-name>)");
    println!("  /learn <topic>     author or update a class-level skill");
    println!("  /refine            force a learning review on this session");
    println!("  /compact           summarize older context now");
    println!("  /journey [n]       recent learning events");
    println!("  /insights [days]   cumulative learning statistics (optional last-N-days filter)");
    println!("  /usage             alias for /status");
    println!("  /title [text]      show or rename this session");
    println!("  /history [n]       show the last n messages");
    println!("  /save [fmt] [file] export session (md, json, html, trajectory)");
    println!("  /branch [title]    fork this session at the current message into a new one");
    println!("  /resume [n|id]     list and resume past sessions");
    println!("  /snapshot [..]     create|restore <id>|list|prune whole-profile snapshots");
    println!("  /profile           active profile, config, model and session");
    println!("  /agents            background tasks (/bg <prompt> starts one)");
    println!("  !<command>         run a shell command without the agent");
    println!("  /retry             re-run the last user prompt");
    println!("  /undo              remove the last user exchange");
    println!("  /rewind <n>        rewind this session to its first n messages");
    println!("  /tools             available tools");
    println!("  /clear             clear the screen");
    println!("  /exit              quit");
    println!();
    println!("Anything else is sent to the agent. The learning review runs automatically after");
    println!(
        "corrections, complex turns, skill use, or every {} user turns.",
        cfg.learning.nudge_interval
    );
}

fn print_banner(cfg: &Config, agent: &Agent, paths: &Paths) {
    let color = cfg.ui.color && console::colors_enabled();
    let memory = MemoryStore::load(paths.clone(), cfg.memory.clone());
    let (mem_used, mem_limit) = memory.usage(MemoryTarget::Memory);
    let (user_used, user_limit) = memory.usage(MemoryTarget::User);
    println!();
    println!(
        "{} {}  {}",
        bold(color, "D Agent"),
        dim(color, VERSION),
        dim(color, "the agent that grows with you")
    );
    println!(
        "  profile {}   workspace {}",
        dim(color, &paths.profile),
        agent.cwd().display()
    );
    println!(
        "  session {}  \"{}\"",
        dim(color, agent.session_id()),
        truncate_chars(&agent.session().title, 60)
    );
    println!("  model   {}/{}", agent.provider(), agent.model());
    println!(
        "  memory  {mem_used}/{mem_limit} chars · user {user_used}/{user_limit} · {} skills",
        agent.skills_count()
    );
    println!(
        "  {}",
        dim(
            color,
            "Type /help for commands, /exit to quit. Ctrl-C interrupts a line."
        )
    );
    println!();
}

fn print_status(agent: &Agent, paths: &Paths) -> Result<()> {
    let store = SessionStore::open(&paths.state_db())?;
    let usage = store.usage_totals(agent.session_id())?;
    let turns = store.count_user_turns(agent.session_id())?;
    let memory = MemoryStore::load(paths.clone(), agent.config().memory.clone());
    println!(
        "Session:  {} (\"{}\")",
        agent.session_id(),
        agent.session().title
    );
    println!("Model:    {}/{}", agent.provider(), agent.model());
    println!("Workspace:{}", agent.cwd().display());
    println!(
        "Turns:    {turns} user turn(s), {} request turns",
        usage.turns
    );
    println!(
        "Tokens:   {} prompt + {} completion = {}",
        usage.prompt_tokens,
        usage.completion_tokens,
        usage.prompt_tokens + usage.completion_tokens
    );
    println!("Tools:    {} recorded calls", usage.tool_calls);
    let (mem_used, mem_limit) = memory.usage(MemoryTarget::Memory);
    let (user_used, user_limit) = memory.usage(MemoryTarget::User);
    println!("Memory:   memory {mem_used}/{mem_limit}, user {user_used}/{user_limit}");
    println!(
        "Learning: {} review(s) this session",
        agent.learning_state().reviews
    );
    Ok(())
}

fn cmd_completion(shell: &str) -> Result<()> {
    let root = Cli::command();
    let commands: Vec<(String, String)> = root
        .get_subcommands()
        .filter(|command| !command.is_hide_set())
        .map(|command| {
            (
                command.get_name().to_string(),
                command
                    .get_about()
                    .map(|about| about.to_string().replace('\n', " ").replace('\'', ""))
                    .unwrap_or_default(),
            )
        })
        .collect();
    let names = commands
        .iter()
        .map(|(name, _)| name.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    let script = match shell.trim().to_ascii_lowercase().as_str() {
        "bash" => format!(
            "# bash completion for d-agent\n\
             _d_agent() {{\n\
             \x20   local cur\n\
             \x20   cur=\"${{COMP_WORDS[COMP_CWORD]}}\"\n\
             \x20   if [ \"$COMP_CWORD\" -eq 1 ]; then\n\
             \x20       COMPREPLY=( $(compgen -W \"{names}\" -- \"$cur\") )\n\
             \x20   fi\n\
             }}\n\
             complete -F _d_agent d-agent\n"
        ),
        "zsh" => {
            let entries = commands
                .iter()
                .map(|(name, about)| format!("    '{name}:{about}'"))
                .collect::<Vec<_>>()
                .join("\n");
            format!(
                "#compdef d-agent\n_d_agent() {{\n  local -a commands\n  commands=(\n{entries}\n  )\n\
                 \x20 _describe -t commands 'd-agent command' commands\n}}\n_d_agent \"$@\"\n"
            )
        }
        "fish" => {
            let mut script = String::from("complete -c d-agent -f\n");
            for (name, about) in &commands {
                script.push_str(&format!(
                    "complete -c d-agent -n \"__fish_use_subcommand\" -a '{name}' -d '{about}'\n"
                ));
            }
            script
        }
        "powershell" | "pwsh" => {
            let list = commands
                .iter()
                .map(|(name, _)| format!("'{name}'"))
                .collect::<Vec<_>>()
                .join(", ");
            format!(
                "Register-ArgumentCompleter -Native -CommandName 'd-agent' -ScriptBlock {{\n\
                 \x20   param($wordToComplete, $commandAst, $cursorPosition)\n\
                 \x20   @({list}) | Where-Object {{ $_ -like \"$wordToComplete*\" }} | ForEach-Object {{\n\
                 \x20       [System.Management.Automation.CompletionResult]::new($_, $_, 'ParameterValue', $_)\n\
                 \x20   }}\n\
                 }}\n"
            )
        }
        other => bail!("unsupported shell '{other}'; use bash, zsh, fish or powershell"),
    };
    print!("{script}");
    Ok(())
}

async fn cmd_setup(cfg: &Config, paths: &Paths, cli: &Cli, args: SetupArgs) -> Result<()> {
    // --provider/--model/--endpoint/--key-env are global flags, already
    // resolved into `cfg` by apply_cli_provider_overrides. Setup persists
    // that effective selection (plus --provider-kind overrides validation).
    let mut updated = cfg.clone();
    let supplied = cli.provider.is_some() || cli.model.is_some() || cli.base_url.is_some();

    if !supplied {
        use std::io::IsTerminal;
        if !std::io::stdin().is_terminal() {
            bail!(
                "nothing to set up: pass --provider/--model/--endpoint (global flags),                  or run `d-agent setup` in a terminal for prompts"
            );
        }
        let prompt = |label: &str, default: &str| -> String {
            print!("{label} [{default}]: ");
            let _ = std::io::stdout().flush();
            let mut line = String::new();
            let _ = std::io::stdin().read_line(&mut line);
            let line = line.trim().to_string();
            if line.is_empty() {
                default.to_string()
            } else {
                line
            }
        };
        let provider = prompt("Provider name", "openrouter");
        let endpoint = prompt("Base URL (blank = preset default)", "");
        let model = prompt("Model", &updated.agent.model.clone());
        let kind = prompt("Wire format (openai/anthropic/gemini)", "openai");
        let default_env = format!("{}_API_KEY", provider.to_ascii_uppercase());
        let key_env = prompt("API key env var (never the key itself)", &default_env);
        updated.agent.provider = provider.clone();
        updated.agent.model = model.clone();
        let entry =
            updated
                .providers
                .entry(provider)
                .or_insert_with(|| d_agent::config::ProviderConfig {
                    kind: kind.parse().unwrap_or_default(),
                    ..Default::default()
                });
        if !endpoint.is_empty() {
            entry.base_url = endpoint;
        }
        entry.model = Some(model);
        entry.api_key_env = Some(key_env);
        entry.api_key = None;
    }

    if let Some(entry) = updated.providers.get_mut(&updated.agent.provider) {
        entry.model = Some(updated.agent.model.clone());
    }
    updated.validate()?;
    updated.save(paths)?;
    println!(
        "Setup saved: {}/{} -> {}",
        updated.agent.provider,
        updated.agent.model,
        paths.config_file().display()
    );
    if let Some(entry) = updated.providers.get(&updated.agent.provider) {
        println!("Endpoint: {}", entry.base_url);
        if let Some(var) = &entry.api_key_env {
            let state = if std::env::var(var)
                .map(|v| !v.trim().is_empty())
                .unwrap_or(false)
            {
                "set"
            } else {
                "MISSING (export it, or put it in ~/.d-agent/.env)"
            };
            println!("API key env {var}: {state}");
        } else if entry.needs_api_key() {
            println!("API key: none configured (auth is not 'none' and no key env set)");
        }
    }
    if args.test {
        println!("Testing the provider (one tiny completion)...");
        cmd_provider(
            &updated,
            paths,
            ProviderCmd::Test {
                name: Some(updated.agent.provider.clone()),
                model: Some(updated.agent.model.clone()),
            },
        )
        .await?;
    }
    Ok(())
}

async fn cmd_channels(cfg: &Config, paths: &Paths, cmd: ChannelsCmd) -> Result<()> {
    match cmd {
        ChannelsCmd::Status => {
            let show = |label: &str, env_var: &str, extra: String| {
                let set = std::env::var(env_var)
                    .map(|v| !v.trim().is_empty())
                    .unwrap_or(false);
                println!(
                    "  {:<10} token env {:<24} {} {}",
                    label,
                    env_var,
                    if set { "set" } else { "MISSING" },
                    extra
                );
            };
            println!("Messaging channels (credentials are read from env at start):");
            show(
                "telegram",
                &cfg.channels.telegram_token_env,
                format!(
                    "allowed_chats={}",
                    if cfg.channels.telegram_allowed_chats.is_empty() {
                        "anyone".into()
                    } else {
                        cfg.channels.telegram_allowed_chats.join(",")
                    }
                ),
            );
            show("discord", &cfg.channels.discord_token_env, String::new());
            show(
                "slack-app",
                &cfg.channels.slack_app_token_env,
                String::new(),
            );
            show(
                "slack-bot",
                &cfg.channels.slack_bot_token_env,
                String::new(),
            );
            show(
                "whatsapp",
                &cfg.channels.whatsapp_token_env,
                format!(
                    "phone_id={}",
                    if cfg.channels.whatsapp_phone_number_id.trim().is_empty() {
                        "(unset)".to_string()
                    } else {
                        cfg.channels.whatsapp_phone_number_id.clone()
                    }
                ),
            );
            show(
                "email",
                &cfg.channels.email_user_env,
                format!(
                    "imap={} smtp={}",
                    if cfg.channels.email_imap_host.trim().is_empty() {
                        "(unset)".to_string()
                    } else {
                        format!(
                            "{}:{}",
                            cfg.channels.email_imap_host, cfg.channels.email_imap_port
                        )
                    },
                    if cfg.channels.email_smtp_host.trim().is_empty() {
                        "(unset)".to_string()
                    } else {
                        format!(
                            "{}:{}",
                            cfg.channels.email_smtp_host, cfg.channels.email_smtp_port
                        )
                    }
                ),
            );
            println!("  webhook    POST /webhook on `d-agent channels webhook` (no credential env; optional bearer via --token-env)");
            Ok(())
        }
        ChannelsCmd::Telegram {
            token_env,
            webhook_port,
        } => {
            let var = token_env
                .or_else(|| Some(cfg.channels.telegram_token_env.clone()))
                .unwrap_or_else(|| "TELEGRAM_BOT_TOKEN".into());
            let token = std::env::var(&var)
                .ok()
                .filter(|t| !t.trim().is_empty())
                .ok_or_else(|| {
                    anyhow!(
                        "no Telegram bot token in env var {var}. Create a bot with @BotFather, \
                         export {var}, then re-run. Optionally set channels.telegram_allowed_chats \
                         in dagent.json to lock the bot to your chat id."
                    )
                })?;
            if cfg.channels.telegram_allowed_chats.is_empty() {
                eprintln!(
                    "warning: any Telegram user who finds the bot can drive this agent. \
                     Set channels.telegram_allowed_chats to your chat id."
                );
            }
            let webhook_url = cfg.channels.telegram_webhook_url.trim().to_string();
            if !webhook_url.is_empty() || webhook_port.is_some() {
                let secret_var = cfg.channels.telegram_webhook_secret_env.clone();
                let secret = std::env::var(&secret_var)
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| {
                        anyhow!(
                            "webhook mode needs a secret in env var {secret_var} (Telegram sends it as X-Telegram-Bot-Api-Secret-Token)"
                        )
                    })?;
                if webhook_url.is_empty() {
                    bail!(
                        "webhook mode requires channels.telegram_webhook_url (the public HTTPS URL Telegram will POST updates to)"
                    );
                }
                d_agent::channels::run_telegram_webhook(
                    cfg.clone(),
                    paths.clone(),
                    token,
                    d_agent::channels::TelegramWebhookOptions {
                        public_url: webhook_url,
                        port: webhook_port.unwrap_or(cfg.channels.telegram_webhook_port),
                        secret,
                    },
                )
                .await
            } else {
                d_agent::channels::run_telegram(cfg.clone(), paths.clone(), token).await
            }
        }
        ChannelsCmd::Pairing { cmd } => {
            let output = match cmd {
                PairingCmd::List => d_agent::channels::pairing_list(paths)?,
                PairingCmd::Approve { code } => d_agent::channels::pairing_approve(paths, &code)?,
                PairingCmd::Revoke { user } => d_agent::channels::pairing_revoke(paths, &user)?,
                PairingCmd::Clear => d_agent::channels::pairing_clear(paths)?,
            };
            println!("{output}");
            Ok(())
        }
        ChannelsCmd::Directory => {
            println!("{}", d_agent::channels::build_directory(paths)?);
            Ok(())
        }
        ChannelsCmd::Discord => {
            let var = cfg.channels.discord_token_env.clone();
            let token = std::env::var(&var)
                .ok()
                .filter(|t| !t.trim().is_empty())
                .ok_or_else(|| {
                    anyhow!(
                        "no Discord bot token in env var {var}. Create a bot at                          discord.com/developers, enable the Server Members/GUILD_MESSAGES                          intents, and invite it with the bot scope."
                    )
                })?;
            d_agent::channels::run_discord(cfg.clone(), paths.clone(), token).await
        }
        ChannelsCmd::Whatsapp {
            host,
            port,
            phone_id,
        } => {
            let var = cfg.channels.whatsapp_token_env.clone();
            let token = std::env::var(&var)
                .ok()
                .filter(|t| !t.trim().is_empty())
                .ok_or_else(|| {
                    anyhow!(
                        "no WhatsApp access token in env var {var}. Create a Meta app with the \
                         WhatsApp product, add your number, and export its token."
                    )
                })?;
            let phone_number_id = phone_id
                .filter(|p| !p.trim().is_empty())
                .unwrap_or_else(|| cfg.channels.whatsapp_phone_number_id.clone());
            if phone_number_id.trim().is_empty() {
                bail!(
                    "no WhatsApp phone number id: pass --phone-id <id> or set \
                     channels.whatsapp_phone_number_id in dagent.json"
                );
            }
            let verify_token =
                std::env::var(&cfg.channels.whatsapp_verify_token_env).unwrap_or_default();
            let app_secret =
                std::env::var(&cfg.channels.whatsapp_app_secret_env).unwrap_or_default();
            if verify_token.is_empty() {
                eprintln!(
                    "warning: no verify token in {} — Meta's webhook handshake will accept any token",
                    cfg.channels.whatsapp_verify_token_env
                );
            }
            if app_secret.is_empty() {
                eprintln!(
                    "warning: no app secret in {} — X-Hub-Signature-256 checks are disabled",
                    cfg.channels.whatsapp_app_secret_env
                );
            }
            d_agent::channels::run_whatsapp(
                cfg.clone(),
                paths.clone(),
                d_agent::channels::WhatsappOptions {
                    host,
                    port,
                    phone_number_id,
                    token,
                    verify_token,
                    app_secret,
                },
            )
            .await
        }
        ChannelsCmd::Slack => {
            let app_var = cfg.channels.slack_app_token_env.clone();
            let bot_var = cfg.channels.slack_bot_token_env.clone();
            let app_token = std::env::var(&app_var)
                .ok()
                .filter(|t| !t.trim().is_empty())
                .ok_or_else(|| {
                    anyhow!(
                        "no Slack app token in env var {app_var}. Enable Socket Mode for                          your Slack app and export its app-level token (xapp-...)."
                    )
                })?;
            let bot_token = std::env::var(&bot_var)
                .ok()
                .filter(|t| !t.trim().is_empty())
                .ok_or_else(|| {
                    anyhow!(
                        "no Slack bot token in env var {bot_var}. Install the app to your                          workspace and export the bot token (xoxb-...)."
                    )
                })?;
            d_agent::channels::run_slack(cfg.clone(), paths.clone(), app_token, bot_token).await
        }
        ChannelsCmd::Email {
            imap_host,
            imap_port,
            smtp_host,
            smtp_port,
            interval,
        } => {
            let user_var = cfg.channels.email_user_env.clone();
            let pass_var = cfg.channels.email_pass_env.clone();
            let user = std::env::var(&user_var)
                .ok()
                .filter(|v| !v.trim().is_empty())
                .ok_or_else(|| {
                    anyhow!(
                        "no email login user in env var {user_var} (set channels.email_user_env to change)"
                    )
                })?;
            let pass = std::env::var(&pass_var)
                .ok()
                .filter(|v| !v.trim().is_empty())
                .ok_or_else(|| {
                    anyhow!(
                        "no email password in env var {pass_var} (set channels.email_pass_env to change)"
                    )
                })?;
            let imap_host = imap_host
                .filter(|h| !h.trim().is_empty())
                .unwrap_or_else(|| cfg.channels.email_imap_host.clone());
            let smtp_host = smtp_host
                .filter(|h| !h.trim().is_empty())
                .unwrap_or_else(|| cfg.channels.email_smtp_host.clone());
            if imap_host.trim().is_empty() || smtp_host.trim().is_empty() {
                bail!(
                    "email hosts not configured: set channels.email_imap_host /                      email_smtp_host in dagent.json or pass --imap-host/--smtp-host"
                );
            }
            let from_address = if cfg.channels.email_address.trim().is_empty() {
                user.clone()
            } else {
                cfg.channels.email_address.clone()
            };
            d_agent::channels::run_email(
                cfg.clone(),
                paths.clone(),
                d_agent::channels::EmailOptions {
                    imap_host,
                    imap_port: imap_port.unwrap_or(cfg.channels.email_imap_port),
                    smtp_host,
                    smtp_port: smtp_port.unwrap_or(cfg.channels.email_smtp_port),
                    from_address,
                    user,
                    pass,
                    poll_secs: interval.unwrap_or(cfg.channels.email_poll_secs),
                },
            )
            .await
        }
        ChannelsCmd::Webhook {
            host,
            port,
            token_env,
        } => {
            let token = std::env::var(&token_env).unwrap_or_default();
            d_agent::channels::run_webhook(
                cfg.clone(),
                paths.clone(),
                d_agent::channels::WebhookOptions { host, port, token },
            )
            .await
        }
    }
}

fn personality_names(paths: &Paths) -> Vec<String> {
    let mut names = Vec::new();
    if let Ok(entries) = std::fs::read_dir(paths.personalities_dir()) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("md") {
                if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                    names.push(stem.to_string());
                }
            }
        }
    }
    names.sort();
    names
}

fn cmd_personality(cfg: &Config, paths: &Paths, cmd: PersonalityCmd) -> Result<()> {
    match cmd {
        PersonalityCmd::List => {
            let names = personality_names(paths);
            if names.is_empty() {
                println!(
                    "No personalities in {}.",
                    paths.personalities_dir().display()
                );
                println!("Create one with: d-agent personality set <name> --text \"...\"");
            }
            for name in &names {
                let marker = if cfg.agent.personality.as_deref() == Some(name.as_str()) {
                    " (active)"
                } else {
                    ""
                };
                println!("{name}{marker}");
            }
            match &cfg.agent.personality {
                Some(active) => println!("active: {active}"),
                None => println!("active: (none — SOUL.md/default identity)"),
            }
            Ok(())
        }
        PersonalityCmd::Show { name } => {
            let file = paths.personality_file(&name)?;
            let content = std::fs::read_to_string(&file)
                .with_context(|| format!("reading {}", file.display()))?;
            print!("{content}");
            if !content.ends_with('\n') {
                println!();
            }
            Ok(())
        }
        PersonalityCmd::Set { name, text, file } => {
            let content = match (text, file) {
                (Some(text), _) => text,
                (None, Some(file)) => std::fs::read_to_string(&file)
                    .with_context(|| format!("reading {}", file.display()))?,
                (None, None) => bail!("pass --text \"...\" or --file <path>"),
            };
            let dest = paths.personality_file(&name)?;
            d_agent::util::atomic_write(&dest, content.trim())?;
            let mut updated = cfg.clone();
            updated.agent.personality = Some(name.clone());
            updated.save(paths)?;
            println!(
                "Personality '{name}' written to {} and selected.",
                dest.display()
            );
            println!("It applies to new sessions (running sessions keep their frozen prompt).");
            Ok(())
        }
        PersonalityCmd::Unset => {
            let mut updated = cfg.clone();
            updated.agent.personality = None;
            updated.save(paths)?;
            println!("Personality cleared; new sessions use SOUL.md / the default identity.");
            Ok(())
        }
    }
}

fn cmd_import_agent(paths: &Paths, args: ImportArgs) -> Result<()> {
    let source = d_agent::import_agent::ImportSource::parse(&args.source)?;
    let root = args
        .source_dir
        .clone()
        .unwrap_or_else(|| source.default_dir());
    if !root.exists() {
        bail!(
            "source directory {} does not exist (pass --source-dir to override)",
            root.display()
        );
    }
    let plan = d_agent::import_agent::plan(source, &root);
    print!("{}", d_agent::import_agent::render_plan(&plan));
    if args.apply {
        let notes = d_agent::import_agent::apply(
            &plan,
            paths,
            args.migrate_secrets,
            args.workspace_target.as_deref(),
        )?;
        for note in &notes {
            println!("applied: {note}");
        }
        if notes.is_empty() {
            println!("nothing to apply (no matching files found)");
        }
    } else {
        println!("dry run — re-run with --apply to write these files.");
    }
    Ok(())
}

async fn cmd_update(paths: &Paths, apply: bool, channel: Option<&str>) -> Result<()> {
    let canary = match channel.unwrap_or("stable") {
        "stable" => false,
        "canary" => true,
        other => bail!("unknown update channel '{other}' (use stable or canary)"),
    };
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .user_agent(format!("d-agent/{VERSION}"))
        .build()?;
    let url = if canary {
        "https://api.github.com/repos/dikaofcx/d-agent/releases?per_page=10"
    } else {
        "https://api.github.com/repos/dikaofcx/d-agent/releases/latest"
    };
    let resp = client
        .get(url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .with_context(|| format!("checking {url}"))?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        bail!(
            "GitHub returned HTTP {status}: {}",
            truncate_chars(&text, 400)
        );
    }
    let parsed: serde_json::Value = serde_json::from_str(&text).context("parsing release JSON")?;
    let value = if canary {
        // Newest prerelease first (the list endpoint is newest-first);
        // fall back to the newest entry of any kind.
        let list = parsed.as_array().cloned().unwrap_or_default();
        list.iter()
            .find(|r| r.get("prerelease").and_then(serde_json::Value::as_bool) == Some(true))
            .or_else(|| list.first())
            .cloned()
            .ok_or_else(|| anyhow!("no releases found on GitHub"))?
    } else {
        parsed
    };
    let tag = value
        .get("tag_name")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .to_string();
    let latest = tag.trim_start_matches('v');
    println!("current: {VERSION}");
    println!("latest:  {tag}{}", if canary { " (canary)" } else { "" });
    let newer = |a: &str, b: &str| -> bool {
        let parse = |s: &str| -> Vec<u64> {
            s.split(['.', '-'])
                .map(|part| part.parse().unwrap_or(0))
                .collect::<Vec<_>>()
        };
        parse(a) > parse(b)
    };
    if tag.is_empty() || !newer(latest, VERSION) {
        println!("No newer release than {VERSION} is published.");
        return Ok(());
    }
    let os = std::env::consts::OS;
    let arch = std::env::consts::ARCH;
    if let Some(assets) = value.get("assets").and_then(serde_json::Value::as_array) {
        for asset in assets {
            let name = asset
                .get("name")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            if name.contains(os) && name.contains(arch) {
                if let Some(download) = asset
                    .get("browser_download_url")
                    .and_then(serde_json::Value::as_str)
                {
                    println!("asset for this platform: {download}");
                }
            }
        }
    }
    if !apply {
        println!("Run `d-agent update --apply`, or reinstall with: curl -fsSL https://raw.githubusercontent.com/dikaofcx/d-agent/main/install.sh | bash");
        return Ok(());
    }
    let script_url = "https://raw.githubusercontent.com/dikaofcx/d-agent/main/install.sh";
    let script = client
        .get(script_url)
        .send()
        .await
        .with_context(|| format!("downloading {script_url}"))?
        .text()
        .await
        .context("reading install.sh")?;
    let script_path = paths.cache_dir().join("install-update.sh");
    d_agent::util::atomic_write(&script_path, &script)?;
    println!("Running installer for {tag}...");
    let status = std::process::Command::new("bash")
        .arg(&script_path)
        .env("D_AGENT_VERSION", &tag)
        .status()
        .with_context(|| format!("running {}", script_path.display()))?;
    if !status.success() {
        bail!("installer exited with {status}");
    }
    println!("Updated to {tag}.");
    Ok(())
}

fn copy_skill_tree(src: &std::path::Path, dst: &std::path::Path) -> Result<usize> {
    let mut copied = 0usize;
    let mut stack = vec![(src.to_path_buf(), dst.to_path_buf())];
    while let Some((from, to)) = stack.pop() {
        std::fs::create_dir_all(&to)?;
        for entry in std::fs::read_dir(&from)?.flatten() {
            let path = entry.path();
            let dest = to.join(entry.file_name());
            if path.is_dir() {
                stack.push((path, dest));
            } else if path.is_file() && copied < 100 {
                std::fs::copy(&path, &dest)?;
                copied += 1;
            }
        }
    }
    Ok(copied)
}

fn install_skill(paths: &Paths, source: &str, name: Option<String>) -> Result<()> {
    let derive_name = |raw: &str| -> String {
        let clean: String = raw
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '-'
                }
            })
            .collect();
        let cleaned = clean.trim_matches('-').to_string();
        if cleaned.is_empty() {
            "imported-skill".into()
        } else {
            cleaned
        }
    };
    let is_url = source.starts_with("http://") || source.starts_with("https://");
    let skill_name = name.clone().unwrap_or_else(|| {
        if is_url {
            let segments: Vec<&str> = source.trim_end_matches('/').split('/').collect();
            let candidate = if segments.len() >= 2 && segments[segments.len() - 1] == "SKILL.md" {
                segments[segments.len() - 2]
            } else {
                segments.last().copied().unwrap_or("skill")
            };
            derive_name(candidate)
        } else {
            let path = std::path::Path::new(source);
            let stem = path.file_name().and_then(|n| n.to_str()).unwrap_or("skill");
            derive_name(stem.strip_suffix(".md").unwrap_or(stem))
        }
    });
    if skill_name.is_empty()
        || !skill_name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        bail!("invalid skill name '{skill_name}' (letters, digits, '-' and '_')");
    }
    let dest = paths.skills_dir().join(&skill_name);
    if is_url {
        // Blocking client on a scoped thread: this handler runs inside the
        // tokio runtime, where blocking reqwest cannot be driven directly.
        let url = source.to_string();
        let fetched = std::thread::scope(|scope| {
            scope
                .spawn(|| -> Result<String> {
                    let client = reqwest::blocking::Client::builder()
                        .timeout(std::time::Duration::from_secs(30))
                        .user_agent(format!("d-agent/{VERSION}"))
                        .build()?;
                    let resp = client.get(&url).send()?;
                    let status = resp.status();
                    let text = resp.text()?;
                    if !status.is_success() {
                        bail!("{url} returned HTTP {status}");
                    }
                    Ok(text)
                })
                .join()
                .map_err(|_| anyhow!("skill download thread panicked"))?
        })?;
        std::fs::create_dir_all(&dest)?;
        d_agent::util::atomic_write(&dest.join("SKILL.md"), &fetched)?;
        println!(
            "Installed skill '{skill_name}' from {source} -> {}",
            dest.display()
        );
    } else {
        let path = std::path::Path::new(source);
        if path.is_dir() {
            let copied = copy_skill_tree(path, &dest)?;
            println!(
                "Installed skill '{skill_name}' from {} ({copied} files) -> {}",
                path.display(),
                dest.display()
            );
        } else if path.is_file() {
            std::fs::create_dir_all(&dest)?;
            std::fs::copy(path, dest.join("SKILL.md"))?;
            println!(
                "Installed skill '{skill_name}' from {} -> {}",
                path.display(),
                dest.display()
            );
        } else {
            bail!("skill source not found: {source}");
        }
    }
    println!("Verify with `d-agent skills list`, load with skill_view(name='{skill_name}').");
    Ok(())
}

fn cmd_docs(cmd: DocsCmd) -> Result<()> {
    match cmd {
        DocsCmd::List => {
            for name in d_agent::docs_search::list() {
                println!("{name}");
            }
            Ok(())
        }
        DocsCmd::Search { query, limit, json } => {
            let joined = query.join(" ");
            if joined.trim().is_empty() {
                bail!("usage: d-agent docs search <term>");
            }
            let hits = d_agent::docs_search::search(&joined, limit);
            if json {
                println!("{}", serde_json::to_string_pretty(&hits)?);
                return Ok(());
            }
            if hits.is_empty() {
                println!("No matches for '{joined}' in the bundled docs.");
                return Ok(());
            }
            for hit in &hits {
                match &hit.heading {
                    Some(heading) => {
                        println!("{}:{}  [{heading}]", hit.file, hit.line);
                    }
                    None => println!("{}:{}", hit.file, hit.line),
                }
                println!("    {}", hit.text);
            }
            Ok(())
        }
    }
}

fn cmd_symbols(
    paths: &Paths,
    query: Option<&str>,
    root: Option<PathBuf>,
    refresh: bool,
    limit: usize,
    json: bool,
) -> Result<()> {
    let root =
        root.unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    if !root.is_dir() {
        bail!("{} is not a directory", root.display());
    }
    let symbols = d_agent::symbols::scan_cached(paths, &root, refresh)?;
    let query = query.unwrap_or("");
    if json {
        let hits = d_agent::symbols::filter(&symbols, query, limit);
        println!("{}", serde_json::to_string_pretty(&hits)?);
    } else {
        print!("{}", d_agent::symbols::render(&symbols, query, limit));
    }
    Ok(())
}

fn cmd_bundle(cfg: &Config, paths: &Paths, cmd: BundleCmd) -> Result<()> {
    match cmd {
        BundleCmd::Export { file, force } => {
            if file.exists() && !force {
                bail!(
                    "{} already exists (pass --force to overwrite)",
                    file.display()
                );
            }
            let count = d_agent::bundle::export_bundle(paths, cfg, &file)?;
            println!(
                "Exported {count} file(s) from profile '{}' to {} (secrets stripped).",
                paths.profile,
                file.display()
            );
            Ok(())
        }
        BundleCmd::Import {
            file,
            apply,
            with_config,
        } => {
            let data =
                std::fs::read(&file).with_context(|| format!("reading {}", file.display()))?;
            let plan = d_agent::bundle::plan_bundle(&data)?;
            println!("Bundle plan: {} entries", plan.entries.len());
            for name in &plan.entries {
                let note = if name == "dagent.json" && !with_config {
                    " (skipped unless --with-config)"
                } else {
                    ""
                };
                println!("  {name}{note}");
            }
            if apply {
                let written = d_agent::bundle::apply_bundle(paths, &data, with_config)?;
                for name in &written {
                    println!("applied: {name}");
                }
                println!(
                    "Imported {} file(s) into {}.",
                    written.len(),
                    paths.root.display()
                );
            } else {
                println!("dry run — re-run with --apply to write these files.");
            }
            Ok(())
        }
    }
}

/// Cross-session recall: full-text hits across every session, summarized
/// by the model into one answer (Hermes' `session_search` summary step,
/// as a CLI so scripts can use it too).
async fn cmd_recall(cfg: &Config, paths: &Paths, query: &str, limit: usize) -> Result<()> {
    if query.trim().is_empty() {
        bail!("usage: d-agent sessions recall <query>");
    }
    let store = SessionStore::open(&paths.state_db())?;
    let hits = store.search(query, limit.clamp(1, 50))?;
    if hits.is_empty() {
        println!("No past sessions mention '{query}'.");
        return Ok(());
    }
    let mut context = String::new();
    for hit in &hits {
        context.push_str(&format!(
            "- [{title}] ({sid}, {when}) {snippet}\n",
            title = hit.title,
            sid = hit.session_id,
            when = hit.updated_at,
            snippet = hit.snippet.replace('\n', " ")
        ));
    }
    let chain = d_agent::provider::build_chain(cfg, None)?;
    let request = ChatRequest {
        model: chain.primary_model(),
        system: "You summarize what a user discussed in past sessions. Be concrete: name decisions, preferences, files and outcomes mentioned in the excerpts. If the excerpts do not actually answer the question, say what is missing. No preamble.".into(),
        messages: vec![Message::user(format!(
            "Question: {query}\n\nExcerpts from past sessions:\n{context}"
        ))],
        tools: Vec::new(),
        max_tokens: cfg.agent.max_tokens.max(1024),
        temperature: Some(0.2),
    };
    let response = chain.complete(request).await?;
    println!("{}", response.response.content.trim());
    println!("\nSources: {} hit(s)", hits.len());
    for hit in &hits {
        println!(
            "  {}  {}  [{}]",
            hit.session_id,
            short_time(&hit.updated_at),
            hit.title
        );
    }
    Ok(())
}

/// A lone `-` prompt means "read the prompt from stdin" (piping).
fn resolve_stdin_prompt(prompt: &str) -> Result<String> {
    if prompt.trim() != "-" {
        return Ok(prompt.to_string());
    }
    use std::io::Read;
    let mut buf = String::new();
    std::io::stdin()
        .read_to_string(&mut buf)
        .context("reading prompt from stdin")?;
    if buf.trim().is_empty() {
        bail!("stdin prompt was empty");
    }
    Ok(buf)
}

fn cmd_profiles(paths: &Paths) -> Result<()> {
    let mut roots: Vec<(String, PathBuf)> = vec![("default".into(), paths.home.clone())];
    let profiles_dir = paths.home.join("profiles");
    if let Ok(entries) = std::fs::read_dir(&profiles_dir) {
        let mut names: Vec<String> = entries
            .flatten()
            .filter(|e| e.path().is_dir())
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        names.sort();
        for name in names {
            roots.push((name.clone(), profiles_dir.join(&name)));
        }
    }
    println!("Profiles under {}:", paths.home.display());
    for (name, root) in &roots {
        let db = root.join("state.db");
        let (size, sessions) = if db.exists() {
            let size = std::fs::metadata(&db).map(|m| m.len()).unwrap_or(0);
            let count = SessionStore::open(&db)
                .and_then(|store| store.list_sessions(10_000, true))
                .map(|s| s.len())
                .unwrap_or(0);
            (size, count)
        } else {
            (0, 0)
        };
        let active = if name == &paths.profile {
            " (active)"
        } else {
            ""
        };
        println!(
            "  {:<24} {}{} · state.db {:.1} MiB · {} session(s)",
            name,
            root.display(),
            active,
            size as f64 / 1_048_576.0,
            sessions
        );
    }
    Ok(())
}

fn cmd_sessions(paths: &Paths, cmd: SessionCmd) -> Result<()> {
    let store = SessionStore::open(&paths.state_db())?;
    match cmd {
        SessionCmd::Recall { .. } => {
            unreachable!("recall is handled by cmd_recall in the async match arm")
        }
        SessionCmd::List { limit, all, json } => print_sessions(&store, limit, all, json),
        SessionCmd::Search { query, limit } => {
            let hits = store.search(&query, limit)?;
            if hits.is_empty() {
                println!("No matches for '{query}'.");
            }
            for hit in hits {
                println!(
                    "{}  {}  [{}]\n    {}",
                    hit.session_id,
                    short_time(&hit.updated_at),
                    hit.title,
                    truncate_chars(&hit.snippet.replace('\n', " "), 300)
                );
            }
            Ok(())
        }
        SessionCmd::Show { id, limit } => {
            let session = store
                .get_session(&id)?
                .ok_or_else(|| anyhow!("session '{id}' not found"))?;
            println!(
                "{}  \"{}\"  {}  {}/{}\ncreated {}  updated {}",
                session.id,
                session.title,
                session.platform,
                session.provider,
                session.model,
                short_time(&session.created_at),
                short_time(&session.updated_at)
            );
            let messages = store.session_tail_messages(&id, limit)?;
            for message in messages {
                let role = match message.role {
                    Role::User => "USER",
                    Role::Assistant => "ASSISTANT",
                    Role::Tool => "TOOL",
                    Role::System => "SYSTEM",
                };
                if !message.content.trim().is_empty() {
                    println!(
                        "\n{role}: {}",
                        truncate_chars(message.content.trim(), 3_000)
                    );
                }
                if let Some(calls) = message.tool_calls {
                    for call in calls {
                        println!(
                            "\n{role} TOOL CALL: {} {}",
                            call.name,
                            truncate_chars(&call.arguments, 500)
                        );
                    }
                }
            }
            Ok(())
        }
        SessionCmd::Export { id, format, out } => {
            let session = store
                .get_session(&id)?
                .ok_or_else(|| anyhow!("session '{id}' not found"))?;
            let messages = store.session_messages_all(&id)?;
            let normalized = match format.as_str() {
                "json" => "json",
                "html" => "html",
                "trajectory" | "jsonl" => "trajectory",
                "md" | "markdown" => "markdown",
                other => bail!("unknown format '{other}' — use md, json, html or trajectory"),
            };
            let content = match normalized {
                "json" => export::to_json(&session, &messages)?,
                "html" => export::to_html(&session, &messages),
                "trajectory" => export::to_trajectory(&session, &messages)?,
                _ => export::to_markdown(&session, &messages),
            };
            match out {
                Some(path) => {
                    if let Some(parent) = path.parent() {
                        std::fs::create_dir_all(parent)
                            .with_context(|| format!("creating {}", parent.display()))?;
                    }
                    std::fs::write(&path, content)
                        .with_context(|| format!("writing {}", path.display()))?;
                    println!(
                        "Exported {} messages from {id} to {}",
                        messages.len(),
                        path.display()
                    );
                }
                None => print!("{content}"),
            }
            Ok(())
        }
        SessionCmd::Rewind { id, at, yes } => {
            if !yes {
                bail!("refusing to rewind without --yes (messages after {at} will be deleted)");
            }
            let removed = store.truncate_after(&id, at)?;
            if removed == 0 {
                println!("Nothing to rewind in {id} (kept first {at} messages).");
            } else {
                println!("Rewound {id}: removed {removed} message(s), kept first {at}.");
            }
            Ok(())
        }
        SessionCmd::ExportAll { out, all } => {
            let sessions = store.list_sessions(10_000, all)?;
            let mut combined = String::new();
            for session in &sessions {
                let messages = store.session_messages_all(&session.id)?;
                combined.push_str(&export::to_trajectory(session, &messages)?);
            }
            if let Some(parent) = out.parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)
                        .with_context(|| format!("creating {}", parent.display()))?;
                }
            }
            std::fs::write(&out, &combined)
                .with_context(|| format!("writing {}", out.display()))?;
            println!(
                "Exported {} session(s) as trajectory JSONL to {}",
                sessions.len(),
                out.display()
            );
            Ok(())
        }
        SessionCmd::Stats { id } => {
            let totals = store.usage_totals(&id)?;
            let messages = store.message_count(&id).unwrap_or(0);
            println!("Session {id}: {messages} message(s)");
            println!(
                "  turns {} · tool calls {} · {} prompt + {} completion tokens",
                totals.turns, totals.tool_calls, totals.prompt_tokens, totals.completion_tokens
            );
            Ok(())
        }
        SessionCmd::Rename { id, title } => {
            let title = title.join(" ");
            if title.trim().is_empty() {
                bail!("usage: d-agent sessions rename <id> <new title>");
            }
            store.set_title(&id, title.trim())?;
            println!("Renamed {id} to '{title}'.");
            Ok(())
        }
        SessionCmd::Delete { id, yes } => {
            if !yes {
                bail!("refusing to delete without --yes");
            }
            store.delete_session(&id)?;
            println!("Deleted session {id}.");
            Ok(())
        }
        SessionCmd::Gc {
            days,
            keep,
            dry_run,
            json,
        } => {
            let report = store.gc(days, keep, dry_run)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else if dry_run {
                println!(
                    "Would remove {} session(s), {} message(s), {} learning event(s).",
                    report.sessions, report.messages, report.events
                );
            } else {
                println!(
                    "Removed {} session(s), {} message(s), {} learning event(s).",
                    report.sessions, report.messages, report.events
                );
            }
            Ok(())
        }
        SessionCmd::Fork {
            id,
            at,
            title,
            json,
        } => {
            let child = store.fork_session(&id, at, title.as_deref())?;
            let count = store.message_count(&child.id).unwrap_or(0);
            if json {
                let mut value = serde_json::to_value(&child)?;
                value["messages"] = serde_json::json!(count);
                println!("{}", serde_json::to_string_pretty(&value)?);
            } else {
                println!("Forked {id} → {} ({count} message(s))", child.id);
                println!(
                    "Resume it with `d-agent tui --resume {}` or `d-agent run --session {} \"...\"`.",
                    child.id, child.id
                );
            }
            Ok(())
        }
    }
}

fn print_sessions(store: &SessionStore, limit: usize, all: bool, json: bool) -> Result<()> {
    let sessions = store.list_sessions(limit, all)?;
    if json {
        let rows = sessions
            .iter()
            .map(|session| {
                serde_json::json!({
                    "id": session.id,
                    "title": session.title,
                    "created_at": session.created_at,
                    "updated_at": session.updated_at,
                    "parent_id": session.parent_id,
                    "provider": session.provider,
                    "model": session.model,
                    "platform": session.platform,
                    "cwd": session.cwd,
                    "messages": store.message_count(&session.id).unwrap_or(0),
                })
            })
            .collect::<Vec<_>>();
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }
    if sessions.is_empty() {
        println!("No sessions yet.");
        return Ok(());
    }
    println!(
        "{:<28} {:<16} {:<10} TITLE",
        "SESSION", "UPDATED", "MESSAGES"
    );
    for session in sessions {
        let count = store.message_count(&session.id).unwrap_or(0);
        println!(
            "{:<28} {:<16} {:<10} {}",
            session.id,
            short_time(&session.updated_at),
            count,
            truncate_chars(&session.title, 64)
        );
    }
    Ok(())
}

fn cmd_memory(cfg: &Config, paths: &Paths, cmd: MemoryCmd) -> Result<()> {
    let mut store = MemoryStore::load(paths.clone(), cfg.memory.clone());
    match cmd {
        MemoryCmd::Show => {
            print!("{}", store.render_target(MemoryTarget::Memory));
            println!();
            print!("{}", store.render_target(MemoryTarget::User));
            println!(
                "\nFiles: {} · {}",
                paths.memory_file().display(),
                paths.user_file().display()
            );
            Ok(())
        }
        MemoryCmd::Add { user, text } => {
            let content = text.join(" ");
            if content.trim().is_empty() {
                bail!("nothing to add");
            }
            let target = if user {
                MemoryTarget::User
            } else {
                MemoryTarget::Memory
            };
            let applied = store.add(target, &content);
            if applied.success {
                println!("Saved to {}. {}", target.as_str(), applied.usage);
                if applied.changed {
                    println!("The running session keeps its frozen prompt; start a new session to load it.");
                }
            } else {
                println!("Not saved: {}", applied.message);
                for entry in applied.current_entries {
                    println!("  • {entry}");
                }
            }
            Ok(())
        }
        MemoryCmd::Consolidate {
            target,
            apply,
            json,
        } => {
            let targets = match target.as_str() {
                "all" => vec![MemoryTarget::Memory, MemoryTarget::User],
                other => vec![MemoryTarget::parse(other).ok_or_else(|| {
                    anyhow!("unknown target '{other}' — use memory, user or all")
                })?],
            };
            let mut plans = Vec::new();
            let mut applied = Vec::new();
            for target in targets {
                plans.push(store.consolidation_plan(target));
                if apply {
                    let removed = store.apply_consolidation(target)?;
                    if removed > 0 {
                        applied.push(format!(
                            "removed {removed} duplicate entr{} from {}",
                            if removed == 1 { "y" } else { "ies" },
                            target.as_str()
                        ));
                    }
                }
            }
            if json {
                let report = d_agent::memory::ConsolidationReport {
                    dry_run: !apply,
                    plans,
                    applied,
                };
                println!("{}", serde_json::to_string_pretty(&report)?);
                return Ok(());
            }
            println!(
                "Memory consolidation ({})",
                if apply { "applied" } else { "dry run" }
            );
            let mut removable = 0usize;
            for plan in &plans {
                println!(
                    "  {:<7} {}% — {}/{} chars, {} entries",
                    plan.target.to_uppercase(),
                    plan.percent,
                    plan.used,
                    plan.limit,
                    plan.entries
                );
                if plan.issues.is_empty() {
                    println!("          clean — nothing to consolidate");
                }
                for issue in &plan.issues {
                    let positions = issue
                        .entries
                        .iter()
                        .map(|idx| format!("#{idx}"))
                        .collect::<Vec<_>>()
                        .join(", ");
                    println!(
                        "          {:<14} {positions}  {} → {}",
                        issue.kind, issue.detail, issue.suggestion
                    );
                }
                removable += plan.removable.len();
            }
            if apply {
                if applied.is_empty() {
                    println!("Nothing to remove: no exact duplicates.");
                } else {
                    for line in &applied {
                        println!("{line}");
                    }
                }
            } else if removable > 0 {
                println!(
                    "\n{removable} exact duplicate(s) can be removed with `d-agent memory consolidate --apply`."
                );
            }
            println!(
                "Near duplicates and long entries are never rewritten automatically; edit MEMORY.md or \
                 USER.md after merging them."
            );
            Ok(())
        }
        MemoryCmd::Remove { user, text } => {
            let content = text.join(" ");
            let target = if user {
                MemoryTarget::User
            } else {
                MemoryTarget::Memory
            };
            let applied = store.remove(target, &content);
            if applied.success {
                println!("Removed from {}. {}", target.as_str(), applied.usage);
            } else {
                println!("Not removed: {}", applied.message);
                for entry in applied.current_entries {
                    println!("  • {entry}");
                }
            }
            Ok(())
        }
        MemoryCmd::Search { query } => {
            let needle = query.join(" ").trim().to_ascii_lowercase();
            if needle.is_empty() {
                bail!("usage: d-agent memory search <term>");
            }
            let mut found = 0usize;
            for (target, entry) in store.all_entries() {
                if entry.to_ascii_lowercase().contains(&needle) {
                    println!("[{}] {entry}", target.as_str());
                    found += 1;
                }
            }
            if found == 0 {
                println!("No memory entries match '{needle}'.");
            }
            Ok(())
        }
        MemoryCmd::Path => {
            println!("memory: {}", paths.memory_file().display());
            println!("user:   {}", paths.user_file().display());
            Ok(())
        }
    }
}

fn handle_memory_slash(rest: &str, paths: &Paths, cfg: &Config) -> Result<()> {
    let mut parts = rest.split_whitespace();
    let sub = parts.next().unwrap_or("show").to_ascii_lowercase();
    let mut text = parts.collect::<Vec<_>>().join(" ");
    let mut target = MemoryTarget::Memory;
    if text.starts_with("user ") {
        target = MemoryTarget::User;
        text = text.trim_start_matches("user ").to_string();
    } else if text == "user" {
        text.clear();
        target = MemoryTarget::User;
    } else if text.starts_with("memory ") {
        text = text.trim_start_matches("memory ").to_string();
    }
    let mut store = MemoryStore::load(paths.clone(), cfg.memory.clone());
    match sub.as_str() {
        "show" | "" => {
            print!("{}", store.render_target(MemoryTarget::Memory));
            println!();
            print!("{}", store.render_target(MemoryTarget::User));
            println!();
        }
        "add" => {
            if text.trim().is_empty() {
                println!("Usage: /memory add [user] <text>");
            } else {
                let applied = store.add(target, &text);
                println!("{}", applied.message);
                if applied.success && applied.changed {
                    println!("The running prompt keeps its snapshot; /new loads it.");
                }
            }
        }
        "remove" | "rm" => {
            if text.trim().is_empty() {
                println!("Usage: /memory remove [user] <text>");
            } else {
                let applied = store.remove(target, &text);
                println!("{}", applied.message);
            }
        }
        other => println!("Unknown memory action '{other}'. Use show, add or remove."),
    }
    Ok(())
}

fn cmd_skills(cfg: &Config, paths: &Paths, cmd: SkillsCmd) -> Result<()> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| paths.root.clone());
    let store = SkillsStore::new(paths.clone(), cfg.skills.clone());
    store.seed_bundled().ok();
    match cmd {
        SkillsCmd::List { json } => print_skills_list(cfg, paths, &cwd, json),
        SkillsCmd::View { name } => print_skill_view(cfg, paths, &cwd, &name),
        SkillsCmd::Path => {
            println!("{}", paths.skills_dir().display());
            for dir in &cfg.skills.external_dirs {
                println!("external: {}", dir.display());
            }
            Ok(())
        }
        SkillsCmd::Archive { name, yes } => {
            if !yes {
                bail!("refusing to archive a skill without --yes");
            }
            let dest = store.archive(&name, &cwd)?;
            println!("Archived '{name}' to {}", dest.display());
            Ok(())
        }
        SkillsCmd::Search { query } => {
            let needle = query.join(" ").trim().to_ascii_lowercase();
            if needle.is_empty() {
                bail!("usage: d-agent skills search <term>");
            }
            let hits: Vec<_> = store
                .list(&cwd)
                .into_iter()
                .filter(|s| {
                    s.name.to_ascii_lowercase().contains(&needle)
                        || s.description.to_ascii_lowercase().contains(&needle)
                        || s.category.to_ascii_lowercase().contains(&needle)
                })
                .collect();
            if hits.is_empty() {
                println!("No skills match '{needle}'.");
            } else {
                for skill in &hits {
                    println!(
                        "{:<32} {:<22} {}",
                        skill.name, skill.category, skill.description
                    );
                }
                println!(
                    "\n{} match(es). Load one with skill_view(name).",
                    hits.len()
                );
            }
            Ok(())
        }
        SkillsCmd::Install { source, name } => install_skill(paths, &source, name),
    }
}

fn print_skills_list(cfg: &Config, paths: &Paths, cwd: &std::path::Path, json: bool) -> Result<()> {
    let store = SkillsStore::new(paths.clone(), cfg.skills.clone());
    store.seed_bundled().ok();
    let skills = store.list(cwd);
    let stats: HashMap<String, _> = SessionStore::open(&paths.state_db())?
        .all_skill_stats()
        .unwrap_or_default()
        .into_iter()
        .map(|stat| (stat.name.clone(), stat))
        .collect();
    if json {
        let rows = skills
            .iter()
            .map(|skill| {
                let stat = stats.get(&skill.name);
                serde_json::json!({
                    "name": skill.name,
                    "description": skill.description,
                    "category": skill.category,
                    "version": skill.version,
                    "source": skill.source.as_str(),
                    "path": skill.skill_dir.display().to_string(),
                    "uses": stat.map(|s| s.uses).unwrap_or(0),
                    "successes": stat.map(|s| s.successes).unwrap_or(0),
                    "failures": stat.map(|s| s.failures).unwrap_or(0),
                })
            })
            .collect::<Vec<_>>();
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }
    if skills.is_empty() {
        println!("No skills installed.");
        return Ok(());
    }
    println!("{}", store.skills_summary(cwd, &stats));
    println!("\nLoad one with /skill <name> or skill_view(name).");
    Ok(())
}

fn print_skill_view(cfg: &Config, paths: &Paths, cwd: &std::path::Path, name: &str) -> Result<()> {
    let store = SkillsStore::new(paths.clone(), cfg.skills.clone());
    store.seed_bundled().ok();
    let view = store.view(name, None, cwd)?;
    println!(
        "{}  [{}]  v{}  ({})",
        view.meta.name,
        view.meta.category,
        view.meta.version,
        view.meta.source.as_str()
    );
    println!("{}", view.meta.description);
    println!("{}\n", view.meta.skill_dir.display());
    if !view.files.is_empty() {
        println!("Support files:");
        for file in &view.files {
            println!("  {file}");
        }
        println!();
    }
    println!("{}", view.content);
    Ok(())
}

fn cmd_config(cfg: &Config, paths: &Paths, cmd: ConfigCmd) -> Result<()> {
    match cmd {
        ConfigCmd::Show => {
            println!("{}", redacted_config(cfg));
            Ok(())
        }
        ConfigCmd::Get { key } => {
            match cfg.get_dotted(&key)? {
                Some(value) => println!("{value}"),
                None => bail!("unknown config key '{key}'"),
            }
            Ok(())
        }
        ConfigCmd::Set { key, value } => {
            let mut updated = cfg.clone();
            updated.set_dotted(&key, &value)?;
            updated.save(paths)?;
            println!("{key} = {value}");
            println!(
                "Saved to {}. Running sessions keep their frozen prompt.",
                paths.config_file().display()
            );
            Ok(())
        }
        ConfigCmd::Path => {
            println!("{}", paths.config_file().display());
            Ok(())
        }
        ConfigCmd::Edit => {
            let file = paths.config_file();
            if !file.exists() {
                cfg.save(paths)?;
            }
            let editor = std::env::var("VISUAL")
                .or_else(|_| std::env::var("EDITOR"))
                .ok()
                .filter(|e| !e.trim().is_empty())
                .unwrap_or_else(|| {
                    if cfg!(windows) {
                        "notepad".to_string()
                    } else {
                        "vi".to_string()
                    }
                });
            let mut parts = editor.split_whitespace();
            let program = parts.next().unwrap_or("vi");
            let extra: Vec<&str> = parts.collect();
            let status = std::process::Command::new(program)
                .args(&extra)
                .arg(&file)
                .status()
                .with_context(|| format!("launching editor '{program}'"))?;
            if !status.success() {
                bail!("editor exited with {status}");
            }
            // Validate so a broken edit is reported now, not next launch.
            let _ = Config::load(paths)?;
            println!("Config validated: {}", file.display());
            Ok(())
        }
    }
}

async fn cmd_mcp(cfg: &Config, paths: &Paths, cmd: McpCmd) -> Result<()> {
    let color = cfg.ui.color && console::colors_enabled();
    match cmd {
        McpCmd::List => {
            if cfg.mcp.servers.is_empty() {
                println!("No MCP servers configured.");
                println!(
                    "Add one to dagent.json: \"mcp\": {{\"servers\": [{{\"name\": \"fs\", \"command\": \"npx\", \
                     \"args\": [\"-y\", \"@modelcontextprotocol/server-filesystem\", \"/tmp\"]}}]}}"
                );
                println!("Then list the tools with `d-agent mcp test fs`.");
                return Ok(());
            }
            println!("{}", bold(color, "MCP servers"));
            for server in &cfg.mcp.servers {
                println!(
                    "  {:<16} {:<9} {}",
                    server.name,
                    if server.enabled {
                        "enabled"
                    } else {
                        "disabled"
                    },
                    server.command
                );
            }
            let manager = McpManager::discover(&cfg.mcp);
            if !manager.tools().is_empty() {
                println!("\n{}", bold(color, "Tools"));
                for tool in manager.tools() {
                    println!(
                        "  {:<44} {}",
                        exposed_name(&tool.server, &tool.name),
                        truncate_chars(&tool.description.replace('\n', " "), 60)
                    );
                }
            }
            for error in manager.errors() {
                println!("  {} {error}", red(color, "!"));
            }
            Ok(())
        }
        McpCmd::Serve { yolo } => {
            d_agent::mcp_server::serve(cfg.clone(), paths.clone(), yolo).await
        }
        McpCmd::Test { name } => {
            if cfg.mcp.servers.is_empty() {
                bail!("no MCP servers configured");
            }
            let mut mcp = cfg.mcp.clone();
            if let Some(name) = &name {
                mcp.servers.retain(|server| server.name == *name);
                if mcp.servers.is_empty() {
                    bail!("mcp server '{name}' is not configured");
                }
            }
            let manager = McpManager::discover(&mcp);
            for tool in manager.tools() {
                println!(
                    "  {} {} → {}",
                    green(color, "ok"),
                    tool.server,
                    exposed_name(&tool.server, &tool.name)
                );
            }
            for error in manager.errors() {
                println!("  {} {error}", red(color, "!"));
            }
            if manager.tools().is_empty() {
                bail!("no MCP tools were discovered");
            }
            println!("{} tool(s) discovered", manager.tools().len());
            Ok(())
        }
    }
}

async fn cmd_cron(cfg: &Config, paths: &Paths, cmd: CronCmd) -> Result<()> {
    let store = CronStore::new(paths.cron_file());
    let color = cfg.ui.color && console::colors_enabled();
    match cmd {
        CronCmd::List { json } => {
            let file = store.load()?;
            let now = Local::now();
            if json {
                let rows = file
                    .jobs
                    .iter()
                    .map(|job| {
                        serde_json::json!({
                            "id": job.id,
                            "name": job.name,
                            "prompt": job.prompt,
                            "schedule": job.schedule,
                            "enabled": job.enabled,
                            "cwd": job.cwd,
                            "created_at": job.created_at,
                            "last_run": job.last_run,
                            "last_status": job.last_status,
                            "last_session": job.last_session,
                            "next_run": job
                                .next_run(now)
                                .map(|when| when.to_rfc3339()),
                        })
                    })
                    .collect::<Vec<_>>();
                println!("{}", serde_json::to_string_pretty(&rows)?);
                return Ok(());
            }
            if file.jobs.is_empty() {
                println!(
                    "No cron jobs yet. Add one with `d-agent cron add nightly --prompt \"run the \
                     tests\" --at 02:00`."
                );
                return Ok(());
            }
            println!("{}", bold(color, "Scheduled jobs"));
            for job in &file.jobs {
                let next = job
                    .next_run(now)
                    .map(|when| when.format("%Y-%m-%d %H:%M").to_string())
                    .unwrap_or_else(|| "—".into());
                println!(
                    "  {:<20} {:<14} {:<8} next {}",
                    job.name,
                    job.schedule.label(),
                    if job.enabled { "enabled" } else { "paused" },
                    next
                );
                println!(
                    "      {}",
                    dim(color, &format!("id {} · cwd {}", job.id, job.cwd))
                );
                if let Some(status) = &job.last_status {
                    println!(
                        "      {}",
                        dim(
                            color,
                            &format!(
                                "last {} — {}",
                                job.last_run.clone().unwrap_or_else(|| "never".into()),
                                status
                            )
                        )
                    );
                }
            }
            Ok(())
        }
        CronCmd::Add {
            name,
            prompt,
            every,
            at,
            cwd,
            deliver,
            cron,
        } => {
            if let Some(target) = &deliver {
                validate_deliver_target(target)?;
            }
            let schedule = match (every, at, cron) {
                (Some(secs), _, _) => CronSchedule::Every { secs },
                (None, Some(at), _) => CronSchedule::Daily { at },
                (None, None, Some(expr)) => CronSchedule::Cron { expr },
                (None, None, None) => CronSchedule::Daily {
                    at: "09:00".to_string(),
                },
            };
            let cwd = cwd
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
            let cwd = cwd.canonicalize().unwrap_or(cwd);
            let mut job = CronJob::new(&name, &prompt, schedule, &cwd.display().to_string())?;
            job.deliver = deliver;
            let job = store.add(job)?;
            println!(
                "Added cron job '{}' ({}) — {}",
                job.name,
                job.schedule.label(),
                job.id
            );
            println!(
                "Run what is due with `d-agent cron tick`, or keep a scheduler alive with \
                 `d-agent cron daemon`."
            );
            Ok(())
        }
        CronCmd::Remove { key } => {
            let job = store.remove(&key)?;
            println!("Removed cron job '{}'", job.name);
            Ok(())
        }
        CronCmd::Enable { key } => {
            let job = store.set_enabled(&key, true)?;
            println!("Enabled cron job '{}'", job.name);
            Ok(())
        }
        CronCmd::Disable { key } => {
            let job = store.set_enabled(&key, false)?;
            println!("Paused cron job '{}'", job.name);
            Ok(())
        }
        CronCmd::Run { key } => {
            let file = store.load()?;
            let job = file
                .jobs
                .iter()
                .find(|job| job.id == key || job.name == key)
                .cloned()
                .ok_or_else(|| anyhow!("cron job '{key}' not found"))?;
            run_cron_job(cfg, paths, &store, &job).await
        }
        CronCmd::Tick => run_due_cron_jobs(cfg, paths, &store).await,
        CronCmd::Daemon { interval, pidfile } => {
            cron_daemon(cfg, paths, store, interval, pidfile).await
        }
    }
}

fn validate_deliver_target(target: &str) -> Result<()> {
    let target = target.trim();
    if target == "stdout" || target == "none" {
        return Ok(());
    }
    if let Some(chat_id) = target.strip_prefix("telegram:") {
        if chat_id.trim().is_empty() {
            bail!("deliver telegram:<chat_id> needs a chat id");
        }
        return Ok(());
    }
    if let Some(url) = target.strip_prefix("webhook:") {
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            bail!("deliver webhook:<url> needs an http(s) URL");
        }
        return Ok(());
    }
    bail!("unknown deliver target '{target}' — use telegram:<chat_id>, webhook:<url> or stdout")
}

/// Posts a cron run's answer to its configured delivery target. Best-effort:
/// delivery failure is reported on stderr and never fails an otherwise
/// successful run.
async fn deliver_cron_result(cfg: &Config, job: &CronJob, status: &str, answer: &str) {
    let Some(target) = job
        .deliver
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty() && *t != "stdout" && *t != "none")
    else {
        return;
    };
    let body_text = d_agent::util::truncate_chars(
        &format!("Cron '{}' — {status}\n\n{answer}", job.name),
        3_500,
    );
    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .user_agent(format!("d-agent/{VERSION}"))
        .build()
    {
        Ok(client) => client,
        Err(err) => {
            eprintln!("cron deliver: building HTTP client failed: {err}");
            return;
        }
    };
    if let Some(chat_id) = target.strip_prefix("telegram:") {
        let var = &cfg.channels.telegram_token_env;
        let Some(token) = std::env::var(var).ok().filter(|t| !t.trim().is_empty()) else {
            eprintln!("cron deliver: no Telegram token in env var {var}");
            return;
        };
        let url = format!("https://api.telegram.org/bot{token}/sendMessage");
        let resp = client
            .post(&url)
            .json(&serde_json::json!({"chat_id": chat_id.trim(), "text": body_text}))
            .send()
            .await;
        match resp {
            Ok(resp) if resp.status().is_success() => {}
            Ok(resp) => eprintln!("cron deliver: Telegram returned HTTP {}", resp.status()),
            Err(err) => eprintln!("cron deliver: Telegram send failed: {err}"),
        }
        return;
    }
    if let Some(url) = target.strip_prefix("webhook:") {
        let resp = client
            .post(url.trim())
            .json(&serde_json::json!({
                "job": job.name,
                "status": status,
                "text": body_text,
            }))
            .send()
            .await;
        match resp {
            Ok(resp) if resp.status().is_success() => {}
            Ok(resp) => eprintln!("cron deliver: webhook returned HTTP {}", resp.status()),
            Err(err) => eprintln!("cron deliver: webhook POST failed: {err}"),
        }
    }
}

async fn run_due_cron_jobs(cfg: &Config, paths: &Paths, store: &CronStore) -> Result<()> {
    let file = store.load()?;
    let now = Local::now();
    let due: Vec<CronJob> = file
        .jobs
        .iter()
        .filter(|job| job.is_due(now))
        .cloned()
        .collect();
    if due.is_empty() {
        println!("No cron jobs are due.");
        return Ok(());
    }
    for job in due {
        if let Err(err) = run_cron_job(cfg, paths, store, &job).await {
            eprintln!("cron '{}' failed: {err:#}", job.name);
        }
    }
    Ok(())
}

async fn run_cron_job(cfg: &Config, paths: &Paths, store: &CronStore, job: &CronJob) -> Result<()> {
    let lock_dir = paths.root.join("locks").join("cron");
    let _lock = match JobLock::acquire(&lock_dir, &job.id) {
        Ok(lock) => lock,
        Err(err) => {
            println!(
                "{}  cron '{}' skipped — {err:#}",
                short_time(&now_rfc3339()),
                job.name
            );
            return Ok(());
        }
    };
    let started = std::time::Instant::now();
    let options = AgentOptions {
        interactive: false,
        automatic_learning: true,
        approver: None,
        tool_output: None,
        delegate_depth: 0,
        cwd: Some(PathBuf::from(&job.cwd)),
        title: Some(format!("cron: {}", job.name)),
        quiet: true,
        platform: "cli".into(),
    };
    let mut agent = Agent::new(cfg.clone(), paths.clone(), options)?;
    let result = agent.run_turn(&job.prompt, &NoopCallbacks).await;
    let status = match &result {
        Ok(turn) => format!(
            "ok — {} turn(s), {} tool call(s), {}s",
            turn.turns,
            turn.tool_calls,
            started.elapsed().as_secs()
        ),
        Err(err) => format!("error — {err:#}"),
    };
    let session_id = result.as_ref().ok().map(|turn| turn.session_id.clone());
    if let Err(err) = store.mark_run(&job.id, &status, session_id.as_deref()) {
        eprintln!("cron: could not record the run for '{}': {err:#}", job.name);
    }
    if let Ok(sessions) = SessionStore::open(&paths.state_db()) {
        let summary = format!("cron '{}' — {}", job.name, status);
        let _ = sessions.record_learning_event(
            session_id.as_deref(),
            if result.is_ok() {
                "cron_run"
            } else {
                "cron_error"
            },
            &summary,
            None,
        );
    }
    println!(
        "{}  cron '{}' — {}",
        short_time(&now_rfc3339()),
        job.name,
        status
    );
    if let Ok(turn) = &result {
        if !turn.text.trim().is_empty() {
            println!("{}", turn.text.trim());
        }
        if let Some(learning) = &turn.learning {
            println!("{}", learning.notice());
        }
    }
    let answer = result
        .as_ref()
        .map(|turn| turn.text.clone())
        .unwrap_or_default();
    deliver_cron_result(cfg, job, &status, &answer).await;
    result.map(|_| ())
}

async fn cron_daemon(
    cfg: &Config,
    paths: &Paths,
    store: CronStore,
    interval: u64,
    pidfile: Option<PathBuf>,
) -> Result<()> {
    if let Some(path) = &pidfile {
        d_agent::util::write_pid_file(path)
            .with_context(|| format!("writing pidfile {}", path.display()))?;
    }
    let interval = interval.clamp(5, 86_400);
    let jobs = store.load()?.jobs.len();
    println!(
        "D Agent cron daemon — {jobs} job(s), checking every {interval}s. Press Ctrl+C to stop."
    );
    if jobs == 0 {
        println!("No jobs yet: `d-agent cron add <name> --prompt \"...\" --every 3600`.");
    }
    if let Err(err) = run_due_cron_jobs(cfg, paths, &store).await {
        eprintln!("cron tick failed: {err:#}");
    }
    loop {
        tokio::select! {
            _ = d_agent::util::shutdown_signal() => {
                eprintln!("shutdown requested; stopping cron daemon");
                break;
            }
            _ = tokio::time::sleep(std::time::Duration::from_secs(interval)) => {
                if let Err(err) = run_due_cron_jobs(cfg, paths, &store).await {
                    eprintln!("cron tick failed: {err:#}");
                }
            }
        }
    }
    if let Some(path) = &pidfile {
        d_agent::util::remove_pid_file(path);
    }
    Ok(())
}

fn cmd_report(cfg: &Config, paths: &Paths, out: PathBuf, json: bool) -> Result<()> {
    let store = SessionStore::open(&paths.state_db())?;
    if json {
        let insights = store.insights()?;
        println!("{}", serde_json::to_string_pretty(&insights)?);
        return Ok(());
    }
    let path = d_agent::report::write_report(cfg, &store, paths.display_root(), &out)?;
    println!("Report written to {}", path.display());
    Ok(())
}

fn cmd_tools(
    cfg: &Config,
    paths: &Paths,
    enable: Option<String>,
    disable: Option<String>,
) -> Result<()> {
    let mut effective = cfg.clone();
    let mut changed = false;
    if let Some(csv) = &enable {
        effective.agent.toolsets = csv
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        changed = true;
    }
    if let Some(csv) = &disable {
        for name in csv.split(',').map(|s| s.trim()).filter(|s| !s.is_empty()) {
            if !effective.agent.disabled_tools.iter().any(|d| d == name) {
                effective.agent.disabled_tools.push(name.to_string());
            }
        }
        changed = true;
    }
    if changed {
        effective.save(paths)?;
        println!(
            "Saved tool config to {} (toolsets={:?}, disabled={:?}). New sessions pick it up.",
            paths.config_file().display(),
            effective.agent.toolsets,
            effective.agent.disabled_tools
        );
    }
    let cfg = &effective;
    let mut registry = d_agent::tools::ToolRegistry::standard(cfg);
    d_agent::mcp::attach(cfg, &mut registry);
    let color = cfg.ui.color && console::colors_enabled();
    println!("{}", bold(color, "Available tools"));
    for (name, tool) in registry.tools() {
        let schema = tool.schema();
        println!(
            "  {:<16} {:<12} {}{}",
            name,
            tool.toolset(),
            truncate_chars(&schema.description.replace('\n', " "), 100),
            if tool.read_only() {
                dim(color, " [read-only]")
            } else {
                String::new()
            }
        );
    }
    Ok(())
}

fn print_journey(cfg: &Config, store: &SessionStore, limit: usize, json: bool) -> Result<()> {
    let events = store.learning_events(limit.clamp(1, 500), None)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&events)?);
        return Ok(());
    }
    let color = cfg.ui.color && console::colors_enabled();
    if events.is_empty() {
        println!("No learning events yet. They appear after reviews and memory/skill saves.");
        return Ok(());
    }
    for event in events.iter().rev() {
        let tag = if event.kind.starts_with("memory_") {
            green(color, &event.kind)
        } else if event.kind.starts_with("skill_") {
            cyan(color, &event.kind)
        } else if event.kind == "review" {
            yellow(color, &event.kind)
        } else {
            red(color, &event.kind)
        };
        let turn_note = event
            .detail
            .as_deref()
            .and_then(|d| serde_json::from_str::<serde_json::Value>(d).ok())
            .and_then(|v| v.get("trigger_turn")?.as_u64())
            .map(|turn| format!(" (turn {turn})"))
            .unwrap_or_default();
        println!(
            "{}  {:<18} {}{}",
            dim(color, &short_time(&event.created_at)),
            tag,
            event.summary,
            turn_note
        );
    }
    Ok(())
}

fn print_insights(cfg: &Config, store: &SessionStore, json: bool, days: Option<u32>) -> Result<()> {
    let insights = store.insights_since(days)?;
    let total_tokens = insights.prompt_tokens + insights.completion_tokens;
    let estimated_cost = if cfg.limits.price_usd_per_mtok > 0.0 {
        Some(d_agent::agent::estimate_cost_usd(
            total_tokens,
            cfg.limits.price_usd_per_mtok,
        ))
    } else {
        None
    };
    if json {
        let mut payload = serde_json::to_value(&insights)?;
        if let Some(cost) = estimated_cost {
            payload["estimated_cost_usd"] = serde_json::json!(cost);
        }
        println!("{}", serde_json::to_string_pretty(&payload)?);
        return Ok(());
    }
    let color = cfg.ui.color && console::colors_enabled();
    println!("{}", bold(color, "D Agent insights"));
    println!("  sessions          {}", insights.sessions);
    println!("  messages          {}", insights.messages);
    println!("  request turns     {}", insights.turns);
    println!("  tool calls        {}", insights.tool_calls);
    println!(
        "  tokens            {} prompt + {} completion",
        insights.prompt_tokens, insights.completion_tokens
    );
    if let Some(cost) = estimated_cost {
        println!(
            "  estimated cost    ${cost:.4} (@ ${}/Mtok configured price)",
            cfg.limits.price_usd_per_mtok
        );
    }
    println!("  learning reviews  {}", insights.reviews);
    println!(
        "  review tokens     {} prompt + {} completion",
        insights.review_prompt_tokens, insights.review_completion_tokens
    );
    println!("  facts saved       {}", insights.facts_saved);
    println!("  skills created    {}", insights.skills_created);
    println!("  skills patched    {}", insights.skills_patched);
    println!("  skill loads       {}", insights.skill_uses);
    let stats = store.all_skill_stats().unwrap_or_default();
    if !stats.is_empty() {
        println!("\n  most used skills:");
        let mut stats = stats;
        stats.sort_by(|a, b| b.uses.cmp(&a.uses).then_with(|| a.name.cmp(&b.name)));
        for stat in stats.iter().take(8) {
            println!(
                "    {:<28} uses={:<4} ok={:<4} fail={:<4}",
                stat.name, stat.uses, stat.successes, stat.failures
            );
        }
    }
    Ok(())
}

fn push_doctor_check(checks: &mut Vec<serde_json::Value>, name: &str, ok: bool, detail: String) {
    checks.push(serde_json::json!({
        "check": name,
        "ok": ok,
        "detail": detail,
    }));
}

async fn doctor(cfg: &Config, paths: &Paths, network: bool, json: bool, fix: bool) -> Result<()> {
    let mut fix_notes: Vec<String> = Vec::new();
    if fix {
        if let Err(err) = paths.ensure() {
            fix_notes.push(format!("ensure dirs failed: {err:#}"));
        }
        let skills = SkillsStore::new(paths.clone(), cfg.skills.clone());
        if let Err(err) = skills.seed_bundled() {
            fix_notes.push(format!("seed bundled skills failed: {err:#}"));
        } else {
            fix_notes.push("seeded bundled skills".into());
        }
        match SessionStore::open(&paths.state_db()).and_then(|store| store.vacuum()) {
            Ok(()) => fix_notes.push("vacuumed state.db".into()),
            Err(err) => fix_notes.push(format!("vacuum failed: {err:#}")),
        }
        let lock_dir = paths.root.join("locks").join("cron");
        let mut cleared = 0usize;
        if let Ok(entries) = std::fs::read_dir(&lock_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                let stale = std::fs::read_to_string(&path)
                    .ok()
                    .and_then(|body| {
                        chrono::DateTime::parse_from_rfc3339(body.lines().next()?.trim()).ok()
                    })
                    .map(|started| {
                        chrono::Local::now().signed_duration_since(started)
                            > chrono::Duration::seconds(d_agent::cron::CRON_LOCK_STALE_SECS)
                    })
                    .unwrap_or(true);
                if stale && std::fs::remove_file(&path).is_ok() {
                    cleared += 1;
                }
            }
        }
        fix_notes.push(format!("cleared {cleared} stale cron lock(s)"));
    }
    let color = cfg.ui.color && console::colors_enabled();
    let mut failures = 0usize;
    let mut checks: Vec<serde_json::Value> = Vec::new();
    let mut lines: Vec<String> = Vec::new();
    lines.push(format!("{} {}", bold(color, "D Agent doctor"), VERSION));
    lines.push(format!("  home      {}", paths.display_root()));
    lines.push(format!("  profile   {}", paths.profile));
    lines.push(format!("  config    {}", paths.config_file().display()));
    lines.push(format!("  database  {}", paths.state_db().display()));
    let platform = d_agent::util::platform_label();
    push_doctor_check(&mut checks, "platform", true, platform.clone());
    lines.push(format!("  platform  {platform}"));
    if fix {
        for note in &fix_notes {
            lines.push(format!("  fix       {note}"));
        }
        push_doctor_check(&mut checks, "fix", true, fix_notes.join("; "));
    }

    match SessionStore::open(&paths.state_db()) {
        Ok(store) => match store.insights() {
            Ok(insights) => {
                let detail = format!(
                    "FTS5 {} — {} sessions, {} messages",
                    if store.fts_enabled() {
                        "enabled"
                    } else {
                        "fallback search"
                    },
                    insights.sessions,
                    insights.messages
                );
                push_doctor_check(&mut checks, "database", true, detail.clone());
                lines.push(format!("  database  ok — {detail}"));
            }
            Err(err) => {
                failures += 1;
                push_doctor_check(&mut checks, "database", false, format!("{err:#}"));
                lines.push(format!("  database  ERROR: {err:#}"));
            }
        },
        Err(err) => {
            failures += 1;
            push_doctor_check(&mut checks, "database", false, format!("{err:#}"));
            lines.push(format!("  database  ERROR: {err:#}"));
        }
    }

    for (name, provider) in &cfg.providers {
        let key = provider.resolved_api_key(name);
        let is_active = *name == cfg.agent.provider;
        let label = format!("{}{}", name, if is_active { " (active)" } else { "" });
        let auth = if provider.auth_style() == AuthStyle::None {
            "keyless".to_string()
        } else if key.is_some() {
            "key detected".to_string()
        } else if provider.is_local() {
            "local".to_string()
        } else {
            format!(
                "no API key (set {} or run with --api-key)",
                provider
                    .api_key_env
                    .clone()
                    .unwrap_or_else(|| format!("{}_API_KEY", name.to_ascii_uppercase()))
            )
        };
        lines.push(format!(
            "  provider  {:<22} {:<9} {:<11} {} — {}",
            label,
            provider.kind.to_string(),
            provider.auth_style().to_string(),
            auth,
            provider.base_url
        ));
        let missing_key = key.is_none() && provider.needs_api_key() && is_active;
        if missing_key {
            failures += 1;
        }
        push_doctor_check(
            &mut checks,
            &format!("provider:{name}"),
            !missing_key,
            format!("{} · {} · {auth}", provider.kind, provider.auth_style()),
        );
    }

    let enabled_mcp = cfg
        .mcp
        .servers
        .iter()
        .filter(|server| server.enabled)
        .count();
    if !cfg.mcp.enabled {
        push_doctor_check(&mut checks, "mcp", true, "disabled in config".into());
        lines.push("  mcp       disabled".into());
    } else {
        let missing: Vec<&str> = cfg
            .mcp
            .servers
            .iter()
            .filter(|server| server.enabled && !d_agent::util::command_exists(&server.command))
            .map(|server| server.name.as_str())
            .collect();
        let detail = format!(
            "{} server(s) configured, {enabled_mcp} enabled",
            cfg.mcp.servers.len()
        );
        if missing.is_empty() {
            push_doctor_check(
                &mut checks,
                "mcp",
                true,
                format!("{detail} — commands found"),
            );
            lines.push(format!("  mcp       {detail}"));
        } else {
            failures += 1;
            let detail = format!("{detail} — missing command: {}", missing.join(", "));
            push_doctor_check(&mut checks, "mcp", false, detail.clone());
            lines.push(format!("  mcp       ERROR: {detail}"));
        }
    }

    {
        let backend = cfg.security.terminal_backend.trim().to_ascii_lowercase();
        let (program, detail) = match backend.as_str() {
            "docker" => (
                "docker".to_string(),
                format!("docker · image {}", cfg.security.terminal_docker_image),
            ),
            "ssh" => (
                "ssh".to_string(),
                format!(
                    "ssh · {}",
                    cfg.security
                        .terminal_ssh_target
                        .as_deref()
                        .unwrap_or("(unset)")
                ),
            ),
            _ => {
                let shell = d_agent::util::shell_command_line();
                (shell.program.clone(), format!("local · {}", shell.program))
            }
        };
        let found = d_agent::util::command_exists(&program);
        if !found && backend != "local" {
            failures += 1;
        }
        push_doctor_check(
            &mut checks,
            "terminal",
            found || backend == "local",
            format!(
                "{detail} · {program} {}",
                if found { "found" } else { "NOT FOUND" }
            ),
        );
        lines.push(format!(
            "  terminal    {detail} · {}",
            if found { "found" } else { "NOT FOUND" }
        ));
    }

    let memory = MemoryStore::load(paths.clone(), cfg.memory.clone());
    let (mem_used, mem_limit) = memory.usage(MemoryTarget::Memory);
    let (user_used, user_limit) = memory.usage(MemoryTarget::User);
    let memory_detail = format!("{mem_used}/{mem_limit} chars · user {user_used}/{user_limit}");
    lines.push(format!("  memory    {memory_detail}"));
    push_doctor_check(&mut checks, "memory", true, memory_detail);

    let skills = SkillsStore::new(paths.clone(), cfg.skills.clone());
    if let Err(err) = skills.seed_bundled() {
        failures += 1;
        push_doctor_check(&mut checks, "skills", false, format!("{err:#}"));
        lines.push(format!("  skills    ERROR: {err:#}"));
    } else {
        let cwd = std::env::current_dir().unwrap_or_else(|_| paths.root.clone());
        let count = skills.list(&cwd).len();
        push_doctor_check(&mut checks, "skills", true, format!("{count} installed"));
        lines.push(format!("  skills    {count} installed"));
    }

    let probe = paths.root.join(".d-agent-doctor-write");
    match std::fs::write(&probe, "ok") {
        Ok(()) => {
            let _ = std::fs::remove_file(&probe);
            push_doctor_check(&mut checks, "writable", true, "yes".into());
            lines.push("  writable  yes".into());
        }
        Err(err) => {
            failures += 1;
            push_doctor_check(&mut checks, "writable", false, format!("{err}"));
            lines.push(format!("  writable  ERROR: {err}"));
        }
    }

    if network {
        lines.push(String::new());
        lines.push("  checking provider with one small completion…".into());
        match d_agent::provider::build_chain(cfg, None) {
            Ok(chain) => {
                let request = ChatRequest {
                    model: chain.primary_model(),
                    system: "You are a health check. Reply with exactly: OK".into(),
                    messages: vec![Message::user("Reply with exactly: OK")],
                    tools: vec![],
                    max_tokens: 512,
                    temperature: None,
                };
                let started = std::time::Instant::now();
                match chain.complete(request).await {
                    Ok(response) => {
                        let detail = format!(
                            "{}/{} replied in {} ms",
                            response.provider,
                            response.model,
                            started.elapsed().as_millis()
                        );
                        push_doctor_check(&mut checks, "network", true, detail.clone());
                        lines.push(format!("  network   ok — {detail}"));
                    }
                    Err(err) => {
                        failures += 1;
                        push_doctor_check(&mut checks, "network", false, format!("{err:#}"));
                        lines.push(format!("  network   ERROR: {err:#}"));
                    }
                }
            }
            Err(err) => {
                failures += 1;
                push_doctor_check(&mut checks, "network", false, format!("{err:#}"));
                lines.push(format!("  network   ERROR: {err:#}"));
            }
        }
    }

    if json {
        let payload = serde_json::json!({
            "version": VERSION,
            "home": paths.display_root(),
            "profile": paths.profile,
            "config": paths.config_file().display().to_string(),
            "database": paths.state_db().display().to_string(),
            "failures": failures,
            "checks": checks,
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
    } else {
        for line in &lines {
            println!("{line}");
        }
        if failures == 0 {
            println!("\nAll checks passed.");
        }
    }

    if failures == 0 {
        Ok(())
    } else {
        bail!("{failures} check(s) failed");
    }
}

/// Applies one-off provider flags. Custom providers are created in memory and
/// are not persisted unless the user runs `d-agent provider add`; runtime keys
/// are never written to `dagent.json`.
fn apply_cli_provider_overrides(cfg: &mut Config, cli: &Cli) -> Result<()> {
    let has_overrides = cli.base_url.is_some()
        || cli.api_key.is_some()
        || cli.api_key_env.is_some()
        || cli.api_kind.is_some()
        || cli.auth.is_some()
        || cli.context_window.is_some()
        || !cli.headers.is_empty();
    if !has_overrides {
        return Ok(());
    }

    let name = cli
        .provider
        .clone()
        .unwrap_or_else(|| cfg.agent.provider.clone());
    let kind = cli
        .api_kind
        .as_deref()
        .map(str::parse::<d_agent::config::ProviderKind>)
        .transpose()?;
    let auth = cli
        .auth
        .as_deref()
        .map(str::parse::<d_agent::config::AuthStyle>)
        .transpose()?;
    let headers = parse_header_list(&cli.headers)?;

    if !cfg.providers.contains_key(&name) {
        let base_url = cli.base_url.clone().ok_or_else(|| {
            anyhow!(
                "provider '{name}' is not configured; pass --base-url to create a one-off \
                 provider, or run `d-agent provider add {name} --base-url <URL> --model <MODEL>`"
            )
        })?;
        cfg.providers.insert(
            name.clone(),
            d_agent::config::ProviderConfig {
                kind: kind.unwrap_or_default(),
                base_url,
                model: cli.model.clone(),
                auth: auth.unwrap_or_default(),
                api_key_env: cli.api_key_env.clone(),
                context_window: cli.context_window.unwrap_or(128_000),
                headers: headers.iter().cloned().collect(),
                ..Default::default()
            },
        );
    }
    let provider = cfg
        .providers
        .get_mut(&name)
        .ok_or_else(|| anyhow!("could not create provider '{name}'"))?;
    if let Some(url) = &cli.base_url {
        provider.base_url = url.clone();
    }
    if let Some(kind) = kind {
        provider.kind = kind;
    }
    if let Some(auth) = auth {
        provider.auth = auth;
    }
    if let Some(var) = &cli.api_key_env {
        provider.api_key = None;
        provider.api_key_env = Some(var.clone());
    }
    if let Some(window) = cli.context_window {
        provider.context_window = window;
    }
    for (key, value) in headers {
        provider.headers.insert(key, value);
    }
    if let Some(key) = &cli.api_key {
        provider.runtime_api_key = Some(key.clone());
    }
    cfg.validate()?;
    Ok(())
}

fn parse_header_list(raw: &[String]) -> Result<Vec<(String, String)>> {
    let mut out = Vec::new();
    for item in raw {
        let (key, value) = item
            .split_once(':')
            .or_else(|| item.split_once('='))
            .ok_or_else(|| anyhow!("header '{item}' must be NAME: value"))?;
        let key = key.trim();
        let value = value.trim();
        if key.is_empty() || value.is_empty() {
            bail!("header '{item}' must be NAME: value");
        }
        out.push((key.to_string(), value.to_string()));
    }
    Ok(out)
}

async fn cmd_provider(cfg: &Config, paths: &Paths, cmd: ProviderCmd) -> Result<()> {
    match cmd {
        ProviderCmd::List => {
            println!(
                "{:<18} {:<10} {:<12} {:<8} MODEL / BASE URL",
                "NAME", "KIND", "AUTH", "KEY"
            );
            for (name, provider) in &cfg.providers {
                let key = provider.resolved_api_key(name);
                let key_state = if key.is_some() {
                    "yes"
                } else if provider.is_local() || provider.auth_style() == AuthStyle::None {
                    "none"
                } else {
                    "MISSING"
                };
                let model = provider
                    .model
                    .as_deref()
                    .or_else(|| (*name == cfg.agent.provider).then_some(cfg.agent.model.as_str()))
                    .unwrap_or("-");
                println!(
                    "{:<18} {:<10} {:<12} {:<8} {}  {}",
                    name,
                    provider.kind,
                    provider.auth_style(),
                    key_state,
                    model,
                    provider.base_url
                );
            }
            Ok(())
        }
        ProviderCmd::Add(args) => {
            if args.name.trim().is_empty()
                || !args
                    .name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            {
                bail!("provider name may only contain letters, digits, '-' and '_'");
            }
            if cfg.providers.contains_key(&args.name) && !args.force {
                bail!(
                    "provider '{}' already exists; use --force to replace it",
                    args.name
                );
            }
            let kind: d_agent::config::ProviderKind = args.kind.parse()?;
            let auth: d_agent::config::AuthStyle = args.auth.parse()?;
            let headers = parse_header_list(&args.headers)?;
            let key_env = if auth == AuthStyle::None {
                None
            } else {
                args.api_key_env.clone().or_else(|| {
                    Some(format!(
                        "{}_API_KEY",
                        args.name.to_ascii_uppercase().replace('-', "_")
                    ))
                })
            };
            let provider = d_agent::config::ProviderConfig {
                kind,
                base_url: args.base_url.trim().trim_end_matches('/').to_string(),
                model: args.model.clone(),
                auth,
                api_key_env: key_env.clone(),
                context_window: args.context_window,
                headers: headers.into_iter().collect(),
                ..Default::default()
            };
            let mut updated = cfg.clone();
            updated.providers.insert(args.name.clone(), provider);
            if args.set_default {
                updated.agent.provider = args.name.clone();
                if let Some(model) = &args.model {
                    updated.agent.model = model.clone();
                } else if let Some(model) = updated.providers[&args.name].model.clone() {
                    updated.agent.model = model;
                }
            }
            updated.validate()?;
            updated.save(paths)?;
            println!(
                "Added provider '{}' ({}, {}) at {}",
                args.name, kind, auth, args.base_url
            );
            if let Some(var) = key_env {
                println!(
                    "Set the credential in {var} (or {}/.env).",
                    paths.home.display()
                );
            } else {
                println!("Keyless provider (auth = none).");
            }
            if args.set_default {
                println!(
                    "Active model: {}/{}",
                    updated.agent.provider, updated.agent.model
                );
            }
            Ok(())
        }
        ProviderCmd::Remove { name, yes } => {
            if name == cfg.agent.provider {
                bail!("cannot remove the active provider; switch to another provider first");
            }
            if !yes {
                bail!("refusing to remove provider '{name}' without --yes");
            }
            let mut updated = cfg.clone();
            if updated.providers.remove(&name).is_none() {
                bail!("provider '{name}' is not configured");
            }
            updated.save(paths)?;
            println!("Removed provider '{name}'.");
            Ok(())
        }
        ProviderCmd::Models { name, json } => {
            let name = name.unwrap_or_else(|| cfg.agent.provider.clone());
            let ids = d_agent::provider::list_models(cfg, &name).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&ids)?);
            } else if ids.is_empty() {
                println!("Provider '{name}' returned no models.");
            } else {
                for id in &ids {
                    println!("{id}");
                }
            }
            Ok(())
        }
        ProviderCmd::Test { name, model } => {
            let name = name.unwrap_or_else(|| cfg.agent.provider.clone());
            let provider = cfg
                .providers
                .get(&name)
                .ok_or_else(|| anyhow!("provider '{name}' is not configured"))?;
            let model = model
                .or_else(|| provider.model.clone())
                .unwrap_or_else(|| cfg.agent.model.clone());
            let chain = d_agent::provider::build_named_chain(cfg, &name, &model)?;
            let request = ChatRequest {
                model: model.clone(),
                system: "You are a health check. Reply with exactly: OK".into(),
                messages: vec![Message::user("Reply with exactly: OK")],
                tools: vec![],
                max_tokens: 512,
                temperature: None,
            };
            let started = std::time::Instant::now();
            let response = chain.complete(request).await?;
            println!(
                "{}/{} replied in {} ms: {}",
                response.provider,
                response.model,
                started.elapsed().as_millis(),
                response.response.content.trim()
            );
            Ok(())
        }
    }
}

fn apply_model_setting(cfg: &mut Config, reference: &str) -> Result<()> {
    let reference = reference.trim();
    if reference.is_empty() {
        bail!("empty model reference");
    }
    if let Some((provider, model)) = reference.split_once('/') {
        if cfg.providers.contains_key(provider) {
            cfg.agent.provider = provider.to_string();
            cfg.agent.model = model.to_string();
            cfg.validate()?;
            return Ok(());
        }
    }
    cfg.agent.model = reference.to_string();
    cfg.validate()?;
    Ok(())
}

fn default_model_for(provider: &str) -> Option<&'static str> {
    match provider {
        "openai" => Some("gpt-4o-mini"),
        "anthropic" => Some("claude-sonnet-4-5"),
        "openrouter" => Some("anthropic/claude-sonnet-4.5"),
        "deepseek" => Some("deepseek-chat"),
        "nous" => Some("Hermes-4-405B"),
        "ollama" => Some("llama3.2"),
        "lmstudio" => Some("local-model"),
        _ => None,
    }
}

fn known_providers(cfg: &Config) -> String {
    cfg.providers.keys().cloned().collect::<Vec<_>>().join(", ")
}

fn learn_prompt(topic: &str) -> String {
    format!(
        "The user wants to capture reusable procedural knowledge about: {topic}\n\n\
         Treat this as a skill-authoring task. First inspect the workspace for the concrete commands, \
         paths and conventions this skill needs. Then check skills_list and load any skill that already \
         covers this class of work. Prefer patching that existing skill over creating a near-duplicate. \
         If no umbrella exists, create a class-level skill with skill_manage using the required \
         frontmatter and sections (When to Use, Procedure, Pitfalls, Verification). Put topical depth \
         in references/ rather than bloating SKILL.md. Finally, tell the user exactly what you saved."
    )
}

fn ensure_env_example(paths: &Paths) -> Result<()> {
    let file = paths.env_file();
    if file.exists() {
        return Ok(());
    }
    let text = "# D Agent credentials. Uncomment and fill what you use.\n\
                # Any provider works: set the env var named in dagent.json, or use\n\
                # D_AGENT_PROVIDER / D_AGENT_BASE_URL / D_AGENT_API_KEY for a custom endpoint.\n\
                # OPENAI_API_KEY=\n\
                # ANTHROPIC_API_KEY=\n\
                # OPENROUTER_API_KEY=\n\
                # DEEPSEEK_API_KEY=\n\
                # NOUS_API_KEY=\n\
                # MY_GATEWAY_API_KEY=\n\
                # TAVILY_API_KEY=\n\
                # BRAVE_SEARCH_API_KEY=\n";
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&file, text).with_context(|| format!("writing {}", file.display()))?;
    Ok(())
}

fn redacted_config(cfg: &Config) -> String {
    let mut clone = cfg.clone();
    for provider in clone.providers.values_mut() {
        if provider.api_key.is_some() {
            provider.api_key = Some("<redacted>".into());
        }
        provider.runtime_api_key = None;
        for (key, value) in provider.headers.iter_mut() {
            let lower = key.to_ascii_lowercase();
            if lower.contains("auth") || lower.contains("key") || lower.contains("token") {
                *value = "<redacted>".into();
            }
        }
    }
    serde_json::to_string_pretty(&clone)
        .unwrap_or_else(|e| format!("{{\"error\":\"failed to serialize config: {e}\"}}"))
}

fn short_time(timestamp: &str) -> String {
    timestamp.get(0..16).unwrap_or(timestamp).replace('T', " ")
}

fn bold(enabled: bool, text: &str) -> String {
    if enabled {
        console::style(text).bold().to_string()
    } else {
        text.to_string()
    }
}

fn dim(enabled: bool, text: &str) -> String {
    if enabled {
        console::style(text).dim().to_string()
    } else {
        text.to_string()
    }
}

fn cyan(enabled: bool, text: &str) -> String {
    if enabled {
        console::style(text).cyan().to_string()
    } else {
        text.to_string()
    }
}

fn green(enabled: bool, text: &str) -> String {
    if enabled {
        console::style(text).green().to_string()
    } else {
        text.to_string()
    }
}

fn yellow(enabled: bool, text: &str) -> String {
    if enabled {
        console::style(text).yellow().to_string()
    } else {
        text.to_string()
    }
}

fn red(enabled: bool, text: &str) -> String {
    if enabled {
        console::style(text).red().to_string()
    } else {
        text.to_string()
    }
}
