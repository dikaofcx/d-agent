use anyhow::{anyhow, bail, Context, Result};
use chrono::Local;
use clap::{Args, CommandFactory, Parser, Subcommand};
use d_agent::agent::{Agent, AgentOptions, ConsoleCallbacks, NoopCallbacks};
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
use d_agent::tools::Approver;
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
    /// Show cumulative learning and usage statistics.
    Insights {
        /// Print the statistics as JSON.
        #[arg(long)]
        json: bool,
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
        /// Print every check as JSON.
        #[arg(long)]
        json: bool,
    },
    /// List available tools and their toolsets.
    Tools,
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
}

#[derive(Subcommand, Debug, Clone)]
enum McpCmd {
    /// List configured servers and the tools each one advertises.
    List,
    /// Start one server (or all of them) and report discovered tools.
    Test { name: Option<String> },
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
        /// Prompt sent to the agent on every run.
        #[arg(long)]
        prompt: String,
        /// Run every N seconds (for example 3600 for hourly).
        #[arg(long, conflicts_with = "at")]
        every: Option<u64>,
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
    },
}

#[derive(Args, Debug, Clone)]
struct ChatArgs {
    /// One-shot prompt instead of interactive mode.
    #[arg(short = 'p', long)]
    prompt: Option<String>,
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
        /// Output format: md, json or html.
        #[arg(long, default_value = "md")]
        format: String,
        /// Write to a file instead of stdout.
        #[arg(long)]
        out: Option<PathBuf>,
    },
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

#[tokio::main]
async fn main() {
    reset_sigpipe();
    if let Err(err) = run().await {
        eprintln!("d-agent: {err:#}");
        std::process::exit(1);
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
                one_shot(&cfg, &paths, &cli, &prompt, choice, false, false)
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
            let code = one_shot(
                &cfg,
                &paths,
                &cli,
                &args.prompt.join(" "),
                choice,
                args.json,
                args.jsonl,
            )
            .await?;
            if code != 0 {
                std::process::exit(code);
            }
            Ok(())
        }
        Some(Commands::Sessions { cmd }) => cmd_sessions(&paths, cmd),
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
                },
            )
            .await
        }
        Some(Commands::Cron { cmd }) => cmd_cron(&cfg, &paths, cmd).await,
        Some(Commands::Mcp { cmd }) => cmd_mcp(&cfg, cmd),
        Some(Commands::Report { out, json }) => cmd_report(&cfg, &paths, out, json),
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
        Some(Commands::Insights { json }) => {
            let store = SessionStore::open(&paths.state_db())?;
            print_insights(&cfg, &store, json)
        }
        Some(Commands::Journey { limit, json }) => {
            let store = SessionStore::open(&paths.state_db())?;
            print_journey(&cfg, &store, limit, json)
        }
        Some(Commands::Doctor { network, json }) => doctor(&cfg, &paths, network, json).await,
        Some(Commands::Tools) => {
            cmd_tools(&cfg);
            Ok(())
        }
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
    create_agent_with_approver(cfg, paths, cli, interactive, choice, approver)
}

fn create_agent_with_approver(
    cfg: &Config,
    paths: &Paths,
    cli: &Cli,
    interactive: bool,
    choice: SessionChoice,
    approver: Option<Arc<dyn Approver>>,
) -> Result<Agent> {
    let options = AgentOptions {
        interactive,
        automatic_learning: !cli.no_learning,
        approver,
        delegate_depth: 0,
        cwd: None,
        title: None,
        quiet: cli.quiet,
    };
    match choice {
        SessionChoice::New => Agent::new(cfg.clone(), paths.clone(), options),
        SessionChoice::Latest => Agent::resume_latest(cfg.clone(), paths.clone(), options)
            .with_context(|| "could not resume the latest session; start a new one instead"),
        SessionChoice::Id(id) => Agent::resume(cfg.clone(), paths.clone(), options, &id),
    }
}

async fn one_shot(
    cfg: &Config,
    paths: &Paths,
    cli: &Cli,
    prompt: &str,
    choice: SessionChoice,
    json: bool,
    jsonl: bool,
) -> Result<i32> {
    if jsonl {
        return one_shot_events(cfg, paths, cli, prompt, choice).await;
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
        let payload = serde_json::json!({
            "session_id": result.session_id,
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
        });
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
/// exit code instead of an `anyhow` error, except failures before the sink
/// exists.
async fn one_shot_events(
    cfg: &Config,
    paths: &Paths,
    cli: &Cli,
    prompt: &str,
    choice: SessionChoice,
) -> Result<i32> {
    use d_agent::headless::{
        DenyApprover, EventSink, JsonlCallbacks, EXIT_APPROVAL_DENIED, EXIT_ERROR, EXIT_OK,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    let sink = EventSink::stdout();
    let denied = Arc::new(AtomicUsize::new(0));
    let approver =
        Some(Arc::new(DenyApprover::new(sink.clone(), denied.clone())) as Arc<dyn Approver>);
    let agent = create_agent_with_approver(cfg, paths, cli, false, choice, approver);
    let mut agent = match agent {
        Ok(agent) => agent,
        Err(err) => {
            sink.error("config", format!("{err:#}"));
            sink.run_end("error", serde_json::Map::new());
            return Ok(EXIT_ERROR);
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
        })
        .as_object()
        .cloned()
        .unwrap_or_default(),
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
    let prompt = match commands::resolve_prompt(paths, prompt) {
        Ok(prompt) => prompt,
        Err(err) => {
            sink.error("prompt", format!("{err:#}"));
            sink.run_end("error", serde_json::Map::new());
            fire_session_event(
                cfg,
                "session_end",
                agent.session_id(),
                &agent.provider(),
                &agent.model(),
            )
            .await;
            return Ok(EXIT_ERROR);
        }
    };
    let outcome = agent.run_turn(&prompt, &callbacks).await;
    let result = match outcome {
        Ok(result) => result,
        Err(err) => {
            sink.error("agent", format!("{err:#}"));
            sink.run_end(
                "error",
                serde_json::json!({ "approvals_denied": denied.load(Ordering::Relaxed) })
                    .as_object()
                    .cloned()
                    .unwrap_or_default(),
            );
            fire_session_event(
                cfg,
                "session_end",
                agent.session_id(),
                &agent.provider(),
                &agent.model(),
            )
            .await;
            return Ok(EXIT_ERROR);
        }
    };
    if result.text.trim().is_empty() {
        sink.error(
            "empty_answer",
            format!(
                "the model produced no final answer ({} turns, {} tool calls)",
                result.turns, result.tool_calls
            ),
        );
        sink.run_end(
            "error",
            serde_json::json!({ "approvals_denied": denied.load(Ordering::Relaxed) })
                .as_object()
                .cloned()
                .unwrap_or_default(),
        );
        fire_session_event(
            cfg,
            "session_end",
            agent.session_id(),
            &agent.provider(),
            &agent.model(),
        )
        .await;
        return Ok(EXIT_ERROR);
    }

    let denied_count = denied.load(Ordering::Relaxed);
    let status = if denied_count > 0 { "denied" } else { "ok" };
    sink.run_end(
        status,
        serde_json::json!({
            "text": result.text,
            "turns": result.turns,
            "tool_calls": result.tool_calls,
            "approvals_denied": denied_count,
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
        .as_object()
        .cloned()
        .unwrap_or_default(),
    );
    fire_session_event(
        cfg,
        "session_end",
        agent.session_id(),
        &agent.provider(),
        &agent.model(),
    )
    .await;
    Ok(if denied_count > 0 {
        EXIT_APPROVAL_DENIED
    } else {
        EXIT_OK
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
        "new" => {
            *agent = create_agent(cfg, paths, cli, true, SessionChoice::New)?;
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
        "insights" => print_insights(cfg, &SessionStore::open(&paths.state_db())?, false)?,
        "tools" => cmd_tools(cfg),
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

struct StdinApprover;

impl Approver for StdinApprover {
    fn approve(&self, prompt: &str) -> bool {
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
    println!("  /session <id>      resume a session");
    println!("  /sessions          list recent sessions");
    println!("  /status            session, model and token usage");
    println!("  /model [ref]       show or change provider/model (starts a new session)");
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
    println!("  /insights          cumulative learning statistics");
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

fn cmd_sessions(paths: &Paths, cmd: SessionCmd) -> Result<()> {
    let store = SessionStore::open(&paths.state_db())?;
    match cmd {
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
                "md" | "markdown" => "markdown",
                other => bail!("unknown format '{other}' — use md, json or html"),
            };
            let content = match normalized {
                "json" => export::to_json(&session, &messages)?,
                "html" => export::to_html(&session, &messages),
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
    }
}

fn cmd_mcp(cfg: &Config, cmd: McpCmd) -> Result<()> {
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
        } => {
            let schedule = match (every, at) {
                (Some(secs), _) => CronSchedule::Every { secs },
                (None, Some(at)) => CronSchedule::Daily { at },
                (None, None) => CronSchedule::Daily {
                    at: "09:00".to_string(),
                },
            };
            let cwd = cwd
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
            let cwd = cwd.canonicalize().unwrap_or(cwd);
            let job = CronJob::new(&name, &prompt, schedule, &cwd.display().to_string())?;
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
        CronCmd::Daemon { interval } => cron_daemon(cfg, paths, store, interval).await,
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
        delegate_depth: 0,
        cwd: Some(PathBuf::from(&job.cwd)),
        title: Some(format!("cron: {}", job.name)),
        quiet: true,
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
    result.map(|_| ())
}

async fn cron_daemon(cfg: &Config, paths: &Paths, store: CronStore, interval: u64) -> Result<()> {
    let interval = interval.clamp(5, 86_400);
    let jobs = store.load()?.jobs.len();
    println!(
        "D Agent cron daemon — {jobs} job(s), checking every {interval}s. Press Ctrl+C to stop."
    );
    if jobs == 0 {
        println!("No jobs yet: `d-agent cron add <name> --prompt \"...\" --every 3600`.");
    }
    loop {
        if let Err(err) = run_due_cron_jobs(cfg, paths, &store).await {
            eprintln!("cron tick failed: {err:#}");
        }
        tokio::time::sleep(std::time::Duration::from_secs(interval)).await;
    }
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

fn cmd_tools(cfg: &Config) {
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
        println!(
            "{}  {:<18} {}",
            dim(color, &short_time(&event.created_at)),
            tag,
            event.summary
        );
    }
    Ok(())
}

fn print_insights(cfg: &Config, store: &SessionStore, json: bool) -> Result<()> {
    let insights = store.insights()?;
    if json {
        println!("{}", serde_json::to_string_pretty(&insights)?);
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

async fn doctor(cfg: &Config, paths: &Paths, network: bool, json: bool) -> Result<()> {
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
