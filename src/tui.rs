//! Full-screen terminal UI.
//!
//! The TUI is a thin front end over `Agent::run_turn`. Turns run on a tokio
//! task and report progress through `AgentCallbacks`, so the interface stays
//! responsive while tools execute. Dangerous tools block on a modal approval
//! request handled by the same event loop that draws the screen.

use crate::agent::{Agent, AgentCallbacks, AgentOptions, TurnResult};
use crate::commands;
use crate::config::{ApprovalMode, Config};
use crate::hooks as hook_api;
use crate::memory::MemoryStore;
use crate::paths::Paths;
use crate::session::SessionStore;
use crate::skills::SkillsStore;
use crate::tools::{Approver, ToolRegistry};
use crate::util::truncate_chars;
use anyhow::{bail, Context, Result};
use crossterm::{
    event::{
        DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton,
        MouseEventKind,
    },
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use futures::StreamExt;
use ratatui::{
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, List, ListItem, Paragraph, Wrap},
    Frame, Terminal,
};
use std::{
    io::{stdout, IsTerminal, Stdout},
    path::PathBuf,
    sync::{mpsc as sync_mpsc, Arc},
    time::Duration,
};
use tokio::sync::{mpsc, Mutex as AsyncMutex};

#[derive(Debug, Clone, Default)]
pub struct TuiOptions {
    pub resume: Option<String>,
    pub continue_latest: bool,
    pub yolo: bool,
    pub no_learning: bool,
}

#[derive(Clone)]
enum StartChoice {
    New,
    Latest,
    Id(String),
}

/// How long a dangerous tool waits for the human before it is denied.
const APPROVAL_TIMEOUT: Duration = Duration::from_secs(300);

/// Bridges the synchronous `Approver` trait to the TUI event loop: the tool
/// thread blocks on a channel while the interface renders a modal.
struct TuiApprover {
    tx: mpsc::UnboundedSender<TuiEvent>,
}

impl Approver for TuiApprover {
    fn approve(&self, _call_id: &str, prompt: &str) -> bool {
        let (reply, wait) = sync_mpsc::channel();
        if self
            .tx
            .send(TuiEvent::Approval {
                prompt: prompt.to_string(),
                reply,
            })
            .is_err()
        {
            return false;
        }
        wait.recv_timeout(APPROVAL_TIMEOUT).unwrap_or(false)
    }
}

struct ApprovalRequest {
    prompt: String,
    reply: sync_mpsc::Sender<bool>,
}

/// `Some(true)` approves, `Some(false)` denies, `None` leaves the modal open.
fn approval_decision(key: KeyEvent) -> Option<bool> {
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
        return Some(false);
    }
    match key.code {
        KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => Some(true),
        KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => Some(false),
        _ => None,
    }
}

#[derive(Debug, Clone)]
struct TurnSummary {
    session_id: String,
    model: String,
    provider: String,
    empty: bool,
    /// Estimated tokens in the live context when the turn finished.
    context_tokens: usize,
    /// Cumulative prompt + completion tokens for the session.
    session_tokens: u64,
}

enum TuiEvent {
    Assistant(String),
    Reasoning(String),
    ToolStart {
        name: String,
        args: String,
    },
    ToolResult {
        name: String,
        output: String,
        is_error: bool,
    },
    Status(String),
    Learning(String),
    Notice(String),
    Approval {
        prompt: String,
        reply: sync_mpsc::Sender<bool>,
    },
    TurnDone(Result<TurnSummary, String>),
}

#[derive(Clone)]
struct TuiCallbacks {
    tx: mpsc::UnboundedSender<TuiEvent>,
}

impl AgentCallbacks for TuiCallbacks {
    fn on_assistant_text(&self, text: &str) {
        let _ = self.tx.send(TuiEvent::Assistant(text.to_string()));
    }

    fn on_reasoning(&self, text: &str) {
        let _ = self.tx.send(TuiEvent::Reasoning(text.to_string()));
    }

    fn on_tool_start(&self, _call_id: &str, name: &str, args: &str) {
        let _ = self.tx.send(TuiEvent::ToolStart {
            name: name.to_string(),
            args: args.to_string(),
        });
    }

    fn on_tool_result(&self, _call_id: &str, name: &str, output: &str, is_error: bool) {
        let _ = self.tx.send(TuiEvent::ToolResult {
            name: name.to_string(),
            output: output.to_string(),
            is_error,
        });
    }

    fn on_status(&self, text: &str) {
        let _ = self.tx.send(TuiEvent::Status(text.to_string()));
    }

    fn on_learning(&self, text: &str) {
        let _ = self.tx.send(TuiEvent::Learning(text.to_string()));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EntryKind {
    User,
    Assistant,
    Reasoning,
    Tool,
    ToolOk,
    ToolError,
    Learning,
    Info,
    Error,
}

#[derive(Debug, Clone)]
struct TranscriptEntry {
    kind: EntryKind,
    text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditKind {
    Insert,
    DeleteBack,
    DeleteForward,
    Paste,
    Other,
}

#[derive(Debug, Clone)]
struct InputSnapshot {
    text: String,
    cursor: usize,
}

#[derive(Debug, Default)]
struct InputState {
    text: String,
    cursor: usize,
    history: Vec<String>,
    history_pos: Option<usize>,
    draft: String,
    undo: Vec<InputSnapshot>,
    redo: Vec<InputSnapshot>,
    last_edit: Option<EditKind>,
}

impl InputState {
    fn snapshot(&self) -> InputSnapshot {
        InputSnapshot {
            text: self.text.clone(),
            cursor: self.cursor,
        }
    }

    /// Records one undo step per continuous edit run: typing ten characters is
    /// one undo, and moving the cursor starts a new run.
    fn begin_edit(&mut self, kind: EditKind) {
        if self.last_edit != Some(kind) {
            self.undo.push(self.snapshot());
            if self.undo.len() > 200 {
                self.undo.remove(0);
            }
            self.redo.clear();
        }
        self.last_edit = Some(kind);
    }

    fn restore(&mut self, snapshot: InputSnapshot) {
        self.text = snapshot.text;
        self.cursor = snapshot.cursor.min(self.text.chars().count());
        self.history_pos = None;
        self.last_edit = None;
    }

    fn undo(&mut self) {
        let Some(snapshot) = self.undo.pop() else {
            return;
        };
        self.redo.push(self.snapshot());
        self.restore(snapshot);
    }

    fn redo(&mut self) {
        let Some(snapshot) = self.redo.pop() else {
            return;
        };
        self.undo.push(self.snapshot());
        self.restore(snapshot);
    }

    /// Inserts a whole paste as one undo step and normalizes line endings.
    fn insert_text(&mut self, text: &str) {
        let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
        if normalized.is_empty() {
            return;
        }
        self.begin_edit(EditKind::Paste);
        let at = self.byte_index(self.cursor);
        self.text.insert_str(at, &normalized);
        self.cursor += normalized.chars().count();
        self.history_pos = None;
    }

    /// Deletes from the cursor to the end of the line, or the newline itself
    /// when the cursor already sits at the line end.
    fn kill_line(&mut self) {
        let at = self.byte_index(self.cursor);
        let rest = &self.text[at..];
        let mut end = rest
            .find('\n')
            .map(|offset| at + offset)
            .unwrap_or(self.text.len());
        if end == at && rest.starts_with('\n') {
            end += 1;
        }
        if end == at {
            return;
        }
        self.begin_edit(EditKind::Other);
        self.text.replace_range(at..end, "");
        self.history_pos = None;
    }

    /// Deletes from the beginning of the current line to the cursor.
    fn kill_to_start(&mut self) {
        let at = self.byte_index(self.cursor);
        if at == 0 {
            return;
        }
        let start = self.text[..at].rfind('\n').map(|i| i + 1).unwrap_or(0);
        if start == at {
            return;
        }
        self.begin_edit(EditKind::Other);
        self.text.replace_range(start..at, "");
        self.cursor = self.text[..start].chars().count();
        self.history_pos = None;
    }

    fn byte_index(&self, char_index: usize) -> usize {
        self.text
            .char_indices()
            .nth(char_index)
            .map(|(i, _)| i)
            .unwrap_or(self.text.len())
    }

    fn insert_char(&mut self, ch: char) {
        self.begin_edit(EditKind::Insert);
        let at = self.byte_index(self.cursor);
        self.text.insert(at, ch);
        self.cursor += 1;
        self.history_pos = None;
    }

    fn insert_newline(&mut self) {
        self.insert_char('\n');
    }

    fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        self.begin_edit(EditKind::DeleteBack);
        let end = self.byte_index(self.cursor);
        let start = self.byte_index(self.cursor - 1);
        self.text.replace_range(start..end, "");
        self.cursor -= 1;
        self.history_pos = None;
    }

    fn delete(&mut self) {
        if self.cursor >= self.text.chars().count() {
            return;
        }
        self.begin_edit(EditKind::DeleteForward);
        let start = self.byte_index(self.cursor);
        let end = self.byte_index(self.cursor + 1);
        self.text.replace_range(start..end, "");
        self.history_pos = None;
    }

    fn left(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
        self.last_edit = None;
    }

    fn right(&mut self) {
        self.cursor = (self.cursor + 1).min(self.text.chars().count());
        self.last_edit = None;
    }

    fn home(&mut self) {
        let before = self.text[..self.byte_index(self.cursor)].to_string();
        self.cursor = before
            .rfind('\n')
            .map(|i| before[..i].chars().count() + 1)
            .unwrap_or(0);
        self.last_edit = None;
    }

    fn end(&mut self) {
        let after = &self.text[self.byte_index(self.cursor)..];
        self.cursor = match after.find('\n') {
            Some(offset) => self.cursor + after[..offset].chars().count(),
            None => self.text.chars().count(),
        };
        self.last_edit = None;
    }

    fn set_cursor(&mut self, pos: usize) {
        self.cursor = pos.min(self.text.chars().count());
        self.last_edit = None;
    }

    fn line_and_column(&self) -> (usize, usize) {
        let before = &self.text[..self.byte_index(self.cursor)];
        let line = before.matches('\n').count();
        let column = before.rsplit('\n').next().unwrap_or("").chars().count();
        (line, column)
    }

    fn take(&mut self) -> String {
        let text = std::mem::take(&mut self.text);
        self.cursor = 0;
        self.history_pos = None;
        self.draft.clear();
        self.undo.clear();
        self.redo.clear();
        self.last_edit = None;
        text
    }

    fn set_text(&mut self, text: impl Into<String>) {
        self.text = text.into();
        self.cursor = self.text.chars().count();
        self.history_pos = None;
        self.undo.clear();
        self.redo.clear();
        self.last_edit = None;
    }

    fn remember(&mut self, text: String) {
        if !text.trim().is_empty() {
            self.history.push(text);
        }
    }

    fn history_prev(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let pos = match self.history_pos {
            Some(pos) => pos.saturating_sub(1),
            None => {
                self.draft = self.text.clone();
                self.history.len() - 1
            }
        };
        self.history_pos = Some(pos);
        self.set_history_text(self.history[pos].clone());
    }

    fn history_next(&mut self) {
        let Some(pos) = self.history_pos else {
            return;
        };
        if pos + 1 >= self.history.len() {
            self.history_pos = None;
            let draft = std::mem::take(&mut self.draft);
            self.set_text(draft);
        } else {
            self.history_pos = Some(pos + 1);
            self.set_history_text(self.history[pos + 1].clone());
        }
    }

    fn set_history_text(&mut self, text: String) {
        self.text = text;
        self.cursor = self.text.chars().count();
    }
}

const COMMANDS: &[(&str, &str)] = &[
    ("/help", "show commands"),
    ("/new", "start a fresh session"),
    (
        "/restart",
        "start a fresh session (process restarts via its supervisor)",
    ),
    ("/session", "resume a session: /session <id>"),
    ("/sessions", "list recent sessions"),
    ("/model", "show or switch model: /model <provider>/<model>"),
    ("/memory", "show curated memory"),
    ("/skills", "list installed skills"),
    ("/skill", "load a skill: /skill <name>"),
    ("/learn", "author a skill: /learn <topic>"),
    ("/refine", "run a learning review now"),
    (
        "/personality",
        "show or select personality: /personality <name|none>",
    ),
    ("/compact", "compress older context"),
    ("/journey", "show recent learning events"),
    (
        "/insights",
        "show usage and learning stats: /insights [days]",
    ),
    ("/usage", "alias for /status"),
    ("/title", "show or rename this session: /title <text>"),
    ("/history", "show the last messages: /history [n]"),
    ("/branch", "fork this session into a new one"),
    ("/resume", "list and resume sessions"),
    ("/profile", "profile, config and session details"),
    ("/agents", "background tasks: /bg <prompt> starts one"),
    ("/retry", "re-run the last user prompt"),
    ("/undo", "remove the last user exchange"),
    ("/rewind", "rewind session to first N messages: /rewind <n>"),
    ("/commands", "list custom slash commands"),
    ("/tools", "list available tools"),
    ("/status", "show session status"),
    ("/exit", "quit"),
];

fn command_matches(input: &str) -> Vec<&'static (&'static str, &'static str)> {
    if !input.starts_with('/') || input.contains('\n') {
        return Vec::new();
    }
    let prefix = input.trim_start_matches('/');
    if prefix.contains(' ') {
        return Vec::new();
    }
    COMMANDS
        .iter()
        .filter(|(command, _)| {
            command
                .trim_start_matches('/')
                .starts_with(prefix.to_ascii_lowercase().as_str())
        })
        .collect()
}

struct App {
    cfg: Config,
    paths: Paths,
    agent_options: AgentOptions,
    agent: Arc<AsyncMutex<Agent>>,
    session_id: String,
    model: String,
    provider: String,
    cwd: PathBuf,
    entries: Vec<TranscriptEntry>,
    input: InputState,
    scroll: usize,
    follow: bool,
    busy: bool,
    quit: bool,
    popup_index: usize,
    popup_dismissed: bool,
    status: String,
    /// Pending dangerous-tool approval shown as a modal over the transcript.
    approval: Option<ApprovalRequest>,
    /// In-flight turn, so Ctrl+C can cancel instead of waiting forever.
    turn_task: Option<tokio::task::JoinHandle<()>>,
    /// Last wrapped-line count, used to clamp paging against real content.
    max_scroll: usize,
    /// Bumped on every transcript change; keys the line cache below.
    entries_rev: u64,
    /// Built transcript lines + wrapped total, keyed by (rev, inner width).
    /// Rebuilt only when entries change, so keystrokes and resizes within
    /// the same width reuse them instead of re-styling every entry per frame.
    transcript_cache: Option<(u64, u16, usize, Vec<ratatui::text::Line<'static>>)>,
    /// Last rendered input box (border included) for click-to-cursor.
    input_area: Rect,
    /// First visible input row, set during render for click mapping.
    input_scroll: usize,
    /// Session wall clock for the status bar.
    started_at: std::time::Instant,
    /// Estimated tokens in the live context (updated after each turn).
    context_tokens: usize,
    /// Cumulative session tokens (updated after each turn).
    session_tokens: u64,
}

/// Columns a character occupies in a terminal. Wide CJK and emoji take two,
/// combining marks take none, everything else takes one. This keeps the input
/// cursor on the glyph the user is editing without pulling in a new crate.
fn char_width(ch: char) -> usize {
    let code = ch as u32;
    if code < 32 || (0x7f..0xa0).contains(&code) {
        return 0;
    }
    if (0x0300..=0x036f).contains(&code)
        || (0x200b..=0x200f).contains(&code)
        || (0xfe00..=0xfe0f).contains(&code)
        || (0xfe20..=0xfe2f).contains(&code)
    {
        return 0;
    }
    if (0x1100..=0x115f).contains(&code)
        || (0x2e80..=0xa4cf).contains(&code)
        || (0xa960..=0xa97f).contains(&code)
        || (0xac00..=0xd7a3).contains(&code)
        || (0xf900..=0xfaff).contains(&code)
        || (0xfe10..=0xfe19).contains(&code)
        || (0xfe30..=0xfe6f).contains(&code)
        || (0xff00..=0xff60).contains(&code)
        || (0xffe0..=0xffe6).contains(&code)
        || (0x1f300..=0x1faff).contains(&code)
        || (0x20000..=0x3fffd).contains(&code)
    {
        2
    } else {
        1
    }
}

fn text_width(text: &str) -> usize {
    text.chars().map(char_width).sum()
}

/// Maps a click inside the wrapped input box to a char index.
/// `visual_row`/`visual_col` are cell coordinates inside the inner box
/// (already scrolled); lines wrap at `inner_width` cells.
fn cursor_for_click(text: &str, inner_width: usize, visual_row: usize, visual_col: usize) -> usize {
    let inner_width = inner_width.max(1);
    let mut char_pos = 0usize;
    let mut rows_before = 0usize;
    for (line_index, line) in text.split('\n').enumerate() {
        let width = text_width(line);
        let rows = if width == 0 {
            1
        } else {
            width.div_ceil(inner_width)
        };
        if visual_row < rows_before + rows {
            let offset_in_line = (visual_row - rows_before) * inner_width + visual_col;
            let mut walked = 0usize;
            for ch in line.chars() {
                let w = char_width(ch);
                if walked + w > offset_in_line {
                    break;
                }
                walked += w;
                char_pos += 1;
            }
            return char_pos;
        }
        rows_before += rows;
        char_pos += line.chars().count();
        if line_index + 1 < text.split('\n').count() {
            char_pos += 1; // the newline itself
        }
    }
    text.chars().count()
}

impl App {
    fn push(&mut self, kind: EntryKind, text: impl Into<String>) {
        self.entries_rev = self.entries_rev.wrapping_add(1);
        self.entries.push(TranscriptEntry {
            kind,
            text: text.into(),
        });
        if self.entries.len() > 400 {
            self.entries.drain(0..100);
        }
        if self.follow {
            self.scroll = usize::MAX;
        }
    }

    /// Click-to-cursor inside the input box (borders excluded).
    fn handle_input_click(&mut self, column: u16, row: u16) {
        let area = self.input_area;
        if area.width < 3 || area.height < 3 {
            return;
        }
        let inner_x = area.x + 1;
        let inner_y = area.y + 1;
        let inner_width = (area.width - 2) as usize;
        let inner_height = (area.height - 2) as usize;
        if column < inner_x || row < inner_y {
            return;
        }
        let col = (column - inner_x) as usize;
        let rel_row = (row - inner_y) as usize;
        if col >= inner_width || rel_row >= inner_height {
            return;
        }
        let visual_row = self.input_scroll + rel_row;
        let pos = cursor_for_click(&self.input.text, inner_width, visual_row, col);
        self.input.set_cursor(pos);
    }

    fn set_agent(&mut self, agent: Agent) {
        let old = (
            self.session_id.clone(),
            self.provider.clone(),
            self.model.clone(),
        );
        let new = (
            agent.session_id().to_string(),
            agent.provider(),
            agent.model(),
        );
        self.session_id = new.0.clone();
        self.model = new.2.clone();
        self.provider = new.1.clone();
        self.cwd = agent.cwd().to_path_buf();
        self.agent = Arc::new(AsyncMutex::new(agent));
        let cfg = self.cfg.clone();
        tokio::spawn(async move {
            fire_session_hooks(&cfg, "session_end", &old.0, &old.1, &old.2).await;
            fire_session_hooks(&cfg, "session_start", &new.0, &new.1, &new.2).await;
        });
    }
}

/// Fire session-level hooks. Failures surface as transcript notices and never
/// block the interface.
async fn fire_session_hooks(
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

pub async fn run(cfg: Config, paths: Paths, options: TuiOptions) -> Result<()> {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        bail!("the TUI requires an interactive terminal; use `d-agent chat` instead");
    }

    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut cfg = cfg;
    if options.yolo {
        cfg.security.approval_mode = ApprovalMode::Never;
    }
    let agent_options = AgentOptions {
        interactive: true,
        automatic_learning: !options.no_learning,
        approver: Some(Arc::new(TuiApprover { tx: tx.clone() }) as Arc<dyn Approver>),
        tool_output: None,
        delegate_depth: 0,
        cwd: None,
        title: Some("TUI session".into()),
        quiet: true,
        platform: "cli".into(),
    };
    let choice = if let Some(id) = &options.resume {
        StartChoice::Id(id.clone())
    } else if options.continue_latest {
        StartChoice::Latest
    } else {
        StartChoice::New
    };
    let agent = make_agent(&cfg, &paths, &agent_options, choice)?;
    let mut app = App {
        cfg,
        paths,
        agent_options,
        session_id: agent.session_id().to_string(),
        model: agent.model(),
        provider: agent.provider(),
        cwd: agent.cwd().to_path_buf(),
        agent: Arc::new(AsyncMutex::new(agent)),
        entries: Vec::new(),
        input: InputState::default(),
        scroll: 0,
        follow: true,
        busy: false,
        quit: false,
        popup_index: 0,
        popup_dismissed: false,
        status: "ready".into(),
        approval: None,
        turn_task: None,
        max_scroll: 0,
        entries_rev: 0,
        transcript_cache: None,
        input_area: Rect::default(),
        input_scroll: 0,
        started_at: std::time::Instant::now(),
        context_tokens: 0,
        session_tokens: 0,
    };
    app.push(
        EntryKind::Info,
        "D Agent TUI. Type a message, / for commands, Ctrl+C to quit. Dangerous commands open an approval prompt here; --yolo skips it.",
    );
    let session = (
        app.session_id.clone(),
        app.provider.clone(),
        app.model.clone(),
    );
    fire_session_hooks(
        &app.cfg,
        "session_start",
        &session.0,
        &session.1,
        &session.2,
    )
    .await;

    let mut terminal = TerminalSession::enter()?;
    let mut events = EventStream::new();

    loop {
        terminal.terminal.draw(|frame| app.render(frame))?;
        if app.quit {
            break;
        }
        tokio::select! {
            maybe = events.next() => {
                match maybe {
                    Some(Ok(event)) => app.handle_event(event, &tx).await,
                    Some(Err(err)) => app.push(EntryKind::Error, format!("input error: {err}")),
                    None => break,
                }
            }
            Some(event) = rx.recv() => {
                app.handle_agent_event(event);
            }
        }
    }

    drop(terminal);
    fire_session_hooks(&app.cfg, "session_end", &session.0, &session.1, &session.2).await;
    Ok(())
}

fn make_agent(
    cfg: &Config,
    paths: &Paths,
    options: &AgentOptions,
    choice: StartChoice,
) -> Result<Agent> {
    match choice {
        StartChoice::New => Agent::new(cfg.clone(), paths.clone(), options.clone()),
        StartChoice::Latest => Agent::resume_latest(cfg.clone(), paths.clone(), options.clone())
            .context("could not resume the latest session"),
        StartChoice::Id(id) => Agent::resume(cfg.clone(), paths.clone(), options.clone(), &id),
    }
}

struct TerminalSession {
    terminal: Terminal<CrosstermBackend<Stdout>>,
}

impl TerminalSession {
    fn enter() -> Result<Self> {
        enable_raw_mode().context("enabling raw mode")?;
        let mut out = stdout();
        execute!(
            out,
            EnterAlternateScreen,
            EnableMouseCapture,
            EnableBracketedPaste
        )
        .context("entering alternate screen")?;
        let backend = CrosstermBackend::new(out);
        let terminal = Terminal::new(backend).context("creating terminal")?;
        Ok(Self { terminal })
    }
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(
            self.terminal.backend_mut(),
            LeaveAlternateScreen,
            DisableMouseCapture,
            DisableBracketedPaste
        );
        let _ = self.terminal.show_cursor();
    }
}

impl App {
    async fn handle_event(&mut self, event: Event, tx: &mpsc::UnboundedSender<TuiEvent>) {
        match event {
            Event::Key(key) if key.kind == KeyEventKind::Press => {
                self.handle_key(key, tx).await;
            }
            // With bracketed paste enabled the terminal sends the whole paste
            // as one event instead of a burst of key presses.
            Event::Paste(text) => {
                const MAX_PASTE_CHARS: usize = 100_000;
                let text = if text.chars().count() > MAX_PASTE_CHARS {
                    text.chars().take(MAX_PASTE_CHARS).collect::<String>()
                } else {
                    text
                };
                self.input.insert_text(&text);
                self.popup_index = 0;
                self.popup_dismissed = true;
            }
            Event::Mouse(mouse) => match mouse.kind {
                MouseEventKind::ScrollUp => {
                    self.follow = false;
                    self.scroll = self.scroll.min(self.entries.len()).saturating_sub(3);
                }
                MouseEventKind::ScrollDown => {
                    self.scroll = self.scroll.saturating_add(3).min(self.max_scroll);
                    if self.scroll >= self.max_scroll {
                        self.follow = true;
                    }
                }
                MouseEventKind::Down(MouseButton::Left) => {
                    self.handle_input_click(mouse.column, mouse.row);
                }
                _ => {}
            },
            Event::Resize(_, _) => {}
            _ => {}
        }
    }

    async fn handle_key(&mut self, key: KeyEvent, tx: &mpsc::UnboundedSender<TuiEvent>) {
        if self.approval.is_some() {
            let ctrl_c =
                key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c');
            if let Some(allow) = approval_decision(key) {
                if let Some(request) = self.approval.take() {
                    let _ = request.reply.send(allow);
                    self.push(
                        if allow {
                            EntryKind::ToolOk
                        } else {
                            EntryKind::ToolError
                        },
                        format!(
                            "{}: {}",
                            if allow { "Approved" } else { "Denied" },
                            truncate_chars(&request.prompt, 300)
                        ),
                    );
                }
                if ctrl_c {
                    if let Some(task) = self.turn_task.take() {
                        task.abort();
                    }
                    self.busy = false;
                    self.status = "ready".into();
                    self.push(EntryKind::Info, "Turn cancelled.");
                } else {
                    self.status = "working…".into();
                }
            }
            return;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('z') => {
                    self.input.undo();
                    return;
                }
                KeyCode::Char('y') => {
                    self.input.redo();
                    return;
                }
                KeyCode::Char('k') => {
                    self.input.kill_line();
                    return;
                }
                KeyCode::Char('u') => {
                    self.input.kill_to_start();
                    return;
                }
                KeyCode::Char('c') | KeyCode::Char('d') => {
                    if self.busy {
                        if let Some(task) = self.turn_task.take() {
                            task.abort();
                        }
                        self.busy = false;
                        self.status = "ready".into();
                        self.push(EntryKind::Info, "Turn cancelled.");
                    } else {
                        self.quit = true;
                    }
                    return;
                }
                _ => {}
            }
        }

        let matches = command_matches(&self.input.text);
        let popup_open = !matches.is_empty() && !self.popup_dismissed;

        if popup_open {
            match key.code {
                KeyCode::Up => {
                    self.popup_index = self.popup_index.saturating_sub(1);
                    return;
                }
                KeyCode::Down => {
                    self.popup_index = (self.popup_index + 1).min(matches.len().saturating_sub(1));
                    return;
                }
                KeyCode::Tab => {
                    if let Some((command, _)) = matches.get(self.popup_index) {
                        self.input.set_text(format!("{command} "));
                        self.popup_dismissed = true;
                    }
                    return;
                }
                KeyCode::Enter => {
                    let index = self.popup_index.min(matches.len().saturating_sub(1));
                    if let Some((command, _)) = matches.get(index) {
                        if self.input.text.trim_end() == *command {
                            self.submit(tx).await;
                        } else {
                            self.input.set_text(format!("{command} "));
                            self.popup_dismissed = true;
                        }
                    }
                    return;
                }
                KeyCode::Esc => {
                    self.popup_dismissed = true;
                    return;
                }
                _ => {}
            }
        }

        match key.code {
            KeyCode::Enter => {
                if key.modifiers.contains(KeyModifiers::SHIFT)
                    || key.modifiers.contains(KeyModifiers::ALT)
                {
                    self.input.insert_newline();
                    self.popup_dismissed = false;
                } else {
                    self.submit(tx).await;
                }
            }
            KeyCode::Char(ch) => {
                self.input.insert_char(ch);
                self.popup_index = 0;
                self.popup_dismissed = false;
            }
            KeyCode::Backspace => {
                self.input.backspace();
                self.popup_index = 0;
                self.popup_dismissed = false;
            }
            KeyCode::Delete => self.input.delete(),
            KeyCode::Left => self.input.left(),
            KeyCode::Right => self.input.right(),
            KeyCode::Home => self.input.home(),
            KeyCode::End => self.input.end(),
            KeyCode::Up => self.input.history_prev(),
            KeyCode::Down => self.input.history_next(),
            KeyCode::PageUp => {
                self.follow = false;
                self.scroll = self.scroll.saturating_sub(10);
            }
            KeyCode::PageDown => {
                self.scroll = self.scroll.saturating_add(10).min(self.max_scroll);
                if self.scroll >= self.max_scroll {
                    self.follow = true;
                }
            }
            KeyCode::Esc => {
                self.popup_dismissed = true;
            }
            _ => {}
        }
    }

    async fn submit(&mut self, tx: &mpsc::UnboundedSender<TuiEvent>) {
        let line = self.input.take();
        let line = line.trim_end().to_string();
        if line.trim().is_empty() {
            return;
        }
        self.input.remember(line.clone());
        if line.starts_with('/') {
            self.run_slash(&line, tx).await;
        } else {
            self.start_turn(line, tx);
        }
    }

    fn start_turn(&mut self, prompt: String, tx: &mpsc::UnboundedSender<TuiEvent>) {
        if self.busy {
            self.push(EntryKind::Info, "A turn is already running.");
            return;
        }
        self.push(EntryKind::User, prompt.clone());
        self.busy = true;
        self.status = "working…".into();
        let agent = self.agent.clone();
        let tx = tx.clone();
        self.turn_task = Some(tokio::spawn(async move {
            let mut guard = agent.lock().await;
            let callbacks = TuiCallbacks { tx: tx.clone() };
            let result = guard.run_turn(&prompt, &callbacks).await;
            let summary = result
                .map(|result| summarize(&guard, result))
                .map_err(|err| format!("{err:#}"));
            let _ = tx.send(TuiEvent::TurnDone(summary));
        }));
    }

    fn handle_agent_event(&mut self, event: TuiEvent) {
        match event {
            TuiEvent::Assistant(text) => {
                if !text.trim().is_empty() {
                    self.push(EntryKind::Assistant, text);
                }
            }
            TuiEvent::Reasoning(text) => {
                if self.cfg.ui.show_reasoning && !text.trim().is_empty() {
                    self.push(EntryKind::Reasoning, truncate_chars(&text, 2_000));
                }
            }
            TuiEvent::ToolStart { name, args } => {
                let first = args.lines().next().unwrap_or("");
                self.push(
                    EntryKind::Tool,
                    format!("→ {name} {}", truncate_chars(first, 200)),
                );
            }
            TuiEvent::ToolResult {
                name,
                output,
                is_error,
            } => {
                let first = output
                    .lines()
                    .find(|line| !line.trim().is_empty())
                    .unwrap_or("(no output)");
                self.push(
                    if is_error {
                        EntryKind::ToolError
                    } else {
                        EntryKind::ToolOk
                    },
                    format!("{name}: {}", truncate_chars(first.trim(), 600)),
                );
            }
            TuiEvent::Status(text) => {
                self.status = text;
            }
            TuiEvent::Learning(text) => self.push(EntryKind::Learning, text),
            TuiEvent::Notice(text) => self.push(EntryKind::Info, text),
            TuiEvent::Approval { prompt, reply } => {
                self.push(EntryKind::Tool, format!("Approval needed: {prompt}"));
                self.status = "approval needed".into();
                self.approval = Some(ApprovalRequest { prompt, reply });
            }
            TuiEvent::TurnDone(result) => {
                self.busy = false;
                self.turn_task = None;
                self.status = "ready".into();
                match result {
                    Ok(summary) => {
                        self.session_id = summary.session_id;
                        self.model = summary.model;
                        self.provider = summary.provider;
                        self.context_tokens = summary.context_tokens;
                        self.session_tokens = summary.session_tokens;
                        if summary.empty {
                            self.push(EntryKind::Error, "The model produced no final answer.");
                        }
                    }
                    Err(err) => self.push(EntryKind::Error, err),
                }
            }
        }
    }
}

fn summarize(agent: &Agent, result: TurnResult) -> TurnSummary {
    summarize_state(agent, result.text.trim().is_empty())
}

/// Builds a turn summary from the agent's live state (used by turn,
/// compaction and review paths alike).
fn summarize_state(agent: &Agent, empty: bool) -> TurnSummary {
    let context_tokens =
        crate::message::estimate_request_tokens(agent.system_prompt(), agent.history());
    let session_tokens = SessionStore::open(&agent.paths().state_db())
        .and_then(|store| store.usage_totals(agent.session_id()))
        .map(|totals| totals.prompt_tokens + totals.completion_tokens)
        .unwrap_or(0);
    TurnSummary {
        session_id: agent.session_id().to_string(),
        model: agent.model(),
        provider: agent.provider(),
        empty,
        context_tokens,
        session_tokens,
    }
}

impl App {
    async fn run_slash(&mut self, line: &str, tx: &mpsc::UnboundedSender<TuiEvent>) {
        let body = line.trim_start_matches('/');
        let (command, args) = body.split_once(char::is_whitespace).unwrap_or((body, ""));
        let args = args.trim();
        // These commands take the agent lock; running them while a turn holds it
        // would freeze the interface until the turn ends.
        if self.busy
            && matches!(
                command,
                "new" | "session" | "model" | "skill" | "compact" | "refine"
            )
        {
            self.push(
                EntryKind::Info,
                "A turn is running. Wait for it or press Ctrl+C to cancel.",
            );
            return;
        }
        match command {
            "exit" | "quit" => self.quit = true,
            "help" => {
                let help = COMMANDS
                    .iter()
                    .map(|(command, description)| format!("{command:<12} {description}"))
                    .collect::<Vec<_>>()
                    .join("\n");
                self.push(EntryKind::Info, help);
            }
            "new" | "restart" => match make_agent(&self.cfg, &self.paths, &self.agent_options, StartChoice::New) {
                Ok(agent) => {
                    self.set_agent(agent);
                    self.push(EntryKind::Info, "Started a new session.");
                }
                Err(err) => self.push(EntryKind::Error, format!("{err:#}")),
            },
            "session" => {
                if args.is_empty() {
                    self.push(EntryKind::Info, format!("Current session: {}", self.session_id));
                } else {
                    match make_agent(
                        &self.cfg,
                        &self.paths,
                        &self.agent_options,
                        StartChoice::Id(args.to_string()),
                    ) {
                        Ok(agent) => {
                            self.set_agent(agent);
                            self.push(EntryKind::Info, format!("Resumed session {}.", self.session_id));
                        }
                        Err(err) => self.push(EntryKind::Error, format!("{err:#}")),
                    }
                }
            }
            "sessions" => {
                match SessionStore::open(&self.paths.state_db())
                    .and_then(|store| store.list_sessions(15, false))
                {
                    Ok(sessions) if !sessions.is_empty() => {
                        let text = sessions
                            .iter()
                            .map(|session| {
                                format!(
                                    "{}  {}  {}",
                                    session.id,
                                    session.updated_at.replace('T', " "),
                                    session.title
                                )
                            })
                            .collect::<Vec<_>>()
                            .join("\n");
                        self.push(EntryKind::Info, text);
                    }
                    Ok(_) => self.push(EntryKind::Info, "No sessions yet."),
                    Err(err) => self.push(EntryKind::Error, format!("{err:#}")),
                }
            }
            "model" => {
                if args.is_empty() {
                    self.push(
                        EntryKind::Info,
                        format!("Current model: {}/{}", self.provider, self.model),
                    );
                } else {
                    match self.apply_model(args) {
                        Ok(()) => self.push(
                            EntryKind::Info,
                            format!("Model set to {}/{}. New session started.", self.provider, self.model),
                        ),
                        Err(err) => self.push(EntryKind::Error, format!("{err:#}")),
                    }
                }
            }
            "personality" => {
                if args.is_empty() {
                    let active = self
                        .cfg
                        .agent
                        .personality
                        .clone()
                        .unwrap_or_else(|| "(none)".into());
                    self.push(
                        EntryKind::Info,
                        format!("Personality: {active}. Usage: /personality <name|none>"),
                    );
                } else if args == "none" {
                    self.cfg.agent.personality = None;
                    match self.cfg.save(&self.paths) {
                        Ok(()) => match make_agent(&self.cfg, &self.paths, &self.agent_options, StartChoice::New) {
                            Ok(agent) => {
                                self.set_agent(agent);
                                self.push(EntryKind::Info, "Personality cleared. New session started.");
                            }
                            Err(err) => self.push(EntryKind::Error, format!("{err:#}")),
                        },
                        Err(err) => self.push(EntryKind::Error, format!("{err:#}")),
                    }
                } else {
                    match self.paths.personality_file(args) {
                        Ok(file) if file.exists() => {
                            self.cfg.agent.personality = Some(args.to_string());
                            match self.cfg.save(&self.paths) {
                                Ok(()) => match make_agent(&self.cfg, &self.paths, &self.agent_options, StartChoice::New) {
                                    Ok(agent) => {
                                        self.set_agent(agent);
                                        self.push(EntryKind::Info, format!("Personality '{args}' selected. New session started."));
                                    }
                                    Err(err) => self.push(EntryKind::Error, format!("{err:#}")),
                                },
                                Err(err) => self.push(EntryKind::Error, format!("{err:#}")),
                            }
                        }
                        Ok(_) => self.push(EntryKind::Error, format!("personality '{args}' not found in {}", self.paths.personalities_dir().display())),
                        Err(err) => self.push(EntryKind::Error, format!("{err:#}")),
                    }
                }
            }
            "memory" => {
                let memory = MemoryStore::load(self.paths.clone(), self.cfg.memory.clone());
                let (used, limit) = memory.usage(crate::memory::MemoryTarget::Memory);
                let (user_used, user_limit) = memory.usage(crate::memory::MemoryTarget::User);
                self.push(
                    EntryKind::Info,
                    format!(
                        "Memory {used}/{limit} chars, user {user_used}/{user_limit} chars.\n{}",
                        memory.render_prompt()
                    ),
                );
            }
            "skills" => {
                let store = SkillsStore::new(self.paths.clone(), self.cfg.skills.clone());
                let _ = store.seed_bundled();
                let skills = store.list(&self.cwd);
                let names = skills
                    .iter()
                    .map(|skill| format!("{} — {}", skill.name, skill.description))
                    .collect::<Vec<_>>()
                    .join("\n");
                self.push(EntryKind::Info, format!("{} skills:\n{names}", skills.len()));
            }
            "skill" => {
                if args.is_empty() {
                    self.push(EntryKind::Info, "Usage: /skill <name>");
                } else {
                    let mut agent = self.agent.lock().await;
                    match agent.inject_skill(args) {
                        Ok(name) => {
                            drop(agent);
                            self.push(EntryKind::Info, format!("Loaded skill '{name}'."));
                        }
                        Err(err) => {
                            drop(agent);
                            self.push(EntryKind::Error, format!("{err:#}"));
                        }
                    }
                }
            }
            "learn" => {
                if args.is_empty() {
                    self.push(EntryKind::Info, "Usage: /learn <topic>");
                } else {
                    self.start_turn(
                        format!(
                            "The user wants to capture reusable procedural knowledge about: {args}\n\n\
                             Inspect the workspace, check skills_list, then patch an existing skill or \
                             create a class-level skill. Put depth in references/ and tell the user what you saved."
                        ),
                        tx,
                    );
                }
            }
            "refine" => self.spawn_review(tx),
            "compact" => self.spawn_compact(tx),
            "journey" => {
                match SessionStore::open(&self.paths.state_db())
                    .and_then(|store| store.learning_events(15, None))
                {
                    Ok(events) if !events.is_empty() => {
                        let text = events
                            .iter()
                            .rev()
                            .map(|event| {
                                format!(
                                    "{}  {:<18} {}",
                                    event.created_at.replace('T', " "),
                                    event.kind,
                                    event.summary
                                )
                            })
                            .collect::<Vec<_>>()
                            .join("\n");
                        self.push(EntryKind::Info, text);
                    }
                    Ok(_) => self.push(EntryKind::Info, "No learning events yet."),
                    Err(err) => self.push(EntryKind::Error, format!("{err:#}")),
                }
            }
            "insights" => match SessionStore::open(&self.paths.state_db()).and_then(|store| {
                let days = args.parse::<u32>().ok().filter(|d| *d > 0);
                store.insights_since(days)
            })
            {
                Ok(i) => self.push(
                    EntryKind::Info,
                    format!(
                        "Sessions {} · messages {} · turns {} · tool calls {} · reviews {} · facts saved {} · skills created {} · patched {}",
                        i.sessions,
                        i.messages,
                        i.turns,
                        i.tool_calls,
                        i.reviews,
                        i.facts_saved,
                        i.skills_created,
                        i.skills_patched
                    ),
                ),
                Err(err) => self.push(EntryKind::Error, format!("{err:#}")),
            },
            "commands" => {
                let custom = commands::discover(&self.paths);
                if custom.is_empty() {
                    self.push(
                        EntryKind::Info,
                        "No custom commands. Add markdown templates to ~/.d-agent/commands/<name>.md.",
                    );
                } else {
                    let text = custom
                        .iter()
                        .map(|cmd| {
                            format!(
                                "/{} — {}",
                                cmd.name,
                                cmd.description.as_deref().unwrap_or("prompt template")
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    self.push(EntryKind::Info, text);
                }
            }
            "tools" => {
                // Build a read-only view instead of locking a busy agent.
                let mut registry = ToolRegistry::standard(&self.cfg);
                crate::mcp::attach(&self.cfg, &mut registry);
                let names = registry
                    .tools()
                    .map(|(name, tool)| format!("{name} [{}]", tool.toolset()))
                    .collect::<Vec<_>>()
                    .join(", ");
                self.push(EntryKind::Info, names);
            }
            "title" => {
                if args.is_empty() {
                    let title = {
                        let agent = self.agent.lock().await;
                        agent.session().title.clone()
                    };
                    self.push(EntryKind::Info, format!("Session title: {title}"));
                } else {
                    let mut agent = self.agent.lock().await;
                    match agent.set_title(args) {
                        Ok(()) => {
                            drop(agent);
                            self.push(EntryKind::Info, format!("Title set to '{args}'."));
                        }
                        Err(err) => {
                            drop(agent);
                            self.push(EntryKind::Error, format!("{err:#}"));
                        }
                    }
                }
            }
            "history" => {
                let limit = args.parse::<usize>().unwrap_or(20).clamp(1, 200);
                match SessionStore::open(&self.paths.state_db())
                    .and_then(|store| store.session_tail_messages(&self.session_id, limit))
                {
                    Ok(messages) if !messages.is_empty() => {
                        let text = messages
                            .iter()
                            .filter(|m| !m.content.trim().is_empty())
                            .map(|m| {
                                let role = m.role.as_str();
                                format!(
                                    "{role:>9} | {}",
                                    crate::util::truncate_chars(
                                        &m.content.replace('\n', " "),
                                        140
                                    )
                                )
                            })
                            .collect::<Vec<_>>()
                            .join("\n");
                        self.push(EntryKind::Info, text);
                    }
                    Ok(_) => self.push(EntryKind::Info, "No messages yet."),
                    Err(err) => self.push(EntryKind::Error, format!("{err:#}")),
                }
            }
            "branch" => {
                let store = SessionStore::open(&self.paths.state_db());
                let forked = store.and_then(|store| {
                    let count = store.message_count(&self.session_id)? as usize;
                    let title = if args.is_empty() { None } else { Some(args) };
                    let child = store.fork_session(&self.session_id, Some(count), title)?;
                    Ok(child.id)
                });
                match forked {
                    Ok(child) => {
                        match make_agent(
                            &self.cfg,
                            &self.paths,
                            &self.agent_options,
                            StartChoice::Id(child.clone()),
                        ) {
                            Ok(agent) => {
                                self.set_agent(agent);
                                self.push(
                                    EntryKind::Info,
                                    format!("Branched into session {child}."),
                                );
                            }
                            Err(err) => self.push(EntryKind::Error, format!("{err:#}")),
                        }
                    }
                    Err(err) => self.push(EntryKind::Error, format!("{err:#}")),
                }
            }
            "resume" => {
                if args.is_empty() {
                    match SessionStore::open(&self.paths.state_db())
                        .and_then(|store| store.list_sessions(10, false))
                    {
                        Ok(sessions) if !sessions.is_empty() => {
                            let text = sessions
                                .iter()
                                .enumerate()
                                .map(|(i, s)| {
                                    format!(
                                        "  {}. {}  {}  {}",
                                        i + 1,
                                        s.id,
                                        s.updated_at.replace('T', " "),
                                        s.title
                                    )
                                })
                                .collect::<Vec<_>>()
                                .join("\n");
                            self.push(
                                EntryKind::Info,
                                format!("{text}\nResume with /session <id>."),
                            );
                        }
                        Ok(_) => self.push(EntryKind::Info, "No sessions yet."),
                        Err(err) => self.push(EntryKind::Error, format!("{err:#}")),
                    }
                } else {
                    match make_agent(
                        &self.cfg,
                        &self.paths,
                        &self.agent_options,
                        StartChoice::Id(args.to_string()),
                    ) {
                        Ok(agent) => {
                            self.set_agent(agent);
                            self.push(EntryKind::Info, format!("Resumed {args}."));
                        }
                        Err(err) => self.push(EntryKind::Error, format!("{err:#}")),
                    }
                }
            }
            "profile" => self.push(
                EntryKind::Info,
                format!(
                    "profile {} · home {} · config {} · {}/{} · session {}",
                    self.paths.profile,
                    self.paths.root.display(),
                    self.paths.config_file().display(),
                    self.provider,
                    self.model,
                    self.session_id
                ),
            ),
            "agents" => self.push(
                EntryKind::Info,
                "Background tasks started with /bg run in the REPL; TUI turns are foreground."
                    .to_string(),
            ),
            "usage" => self.push(
                EntryKind::Info,
                format!(
                    "{}/{} · session {} · cwd {} · {}",
                    self.provider,
                    self.model,
                    self.session_id,
                    self.cwd.display(),
                    self.status
                ),
            ),
            "undo" => {
                let mut agent = self.agent.lock().await;
                match agent.undo_last_turn() {
                    Ok(0) => {
                        drop(agent);
                        self.push(EntryKind::Info, "Nothing to undo.");
                    }
                    Ok(n) => {
                        drop(agent);
                        self.push(
                            EntryKind::Info,
                            format!("Removed the last exchange ({n} message(s))."),
                        );
                    }
                    Err(err) => {
                        drop(agent);
                        self.push(EntryKind::Error, format!("{err:#}"));
                    }
                }
            }
            "rewind" => {
                match args.parse::<usize>() {
                    Ok(keep) => {
                        let mut agent = self.agent.lock().await;
                        match agent.rewind_to(keep) {
                            Ok(0) => {
                                drop(agent);
                                self.push(EntryKind::Info, "Nothing to rewind.");
                            }
                            Ok(n) => {
                                drop(agent);
                                self.push(
                                    EntryKind::Info,
                                    format!("Rewound: removed {n} message(s), kept first {keep}."),
                                );
                            }
                            Err(err) => {
                                drop(agent);
                                self.push(EntryKind::Error, format!("{err:#}"));
                            }
                        }
                    }
                    Err(_) => self.push(EntryKind::Info, "Usage: /rewind <messages-to-keep>"),
                }
            }
            "retry" => {
                let last = {
                    let agent = self.agent.lock().await;
                    agent.last_input().map(str::to_string)
                };
                match last {
                    Some(prompt) => self.start_turn(prompt, tx),
                    None => self.push(EntryKind::Info, "Nothing to retry yet."),
                }
            }
            "status" => self.push(
                EntryKind::Info,
                format!(
                    "{}/{} · session {} · cwd {} · {}",
                    self.provider,
                    self.model,
                    self.session_id,
                    self.cwd.display(),
                    self.status
                ),
            ),
            other => {
                if self.busy {
                    self.push(
                        EntryKind::Info,
                        "A turn is running. Wait for it or press Ctrl+C to cancel.",
                    );
                    return;
                }
                let mut agent = self.agent.lock().await;
                match agent.inject_skill(other) {
                    Ok(name) => {
                        drop(agent);
                        self.push(EntryKind::Info, format!("Loaded skill '{name}'."));
                    }
                    Err(_) => {
                        drop(agent);
                        if let Some(cmd) = commands::find(&self.paths, other) {
                            let expanded = cmd.expand(args);
                            self.push(
                                EntryKind::Info,
                                format!(
                                    "Running custom command /{} ({})",
                                    cmd.name,
                                    cmd.description.as_deref().unwrap_or("custom command")
                                ),
                            );
                            self.start_turn(expanded, tx);
                        } else {
                            self.push(
                                EntryKind::Info,
                                format!("Unknown command '/{other}'. Type /help."),
                            );
                        }
                    }
                }
            }
        }
    }

    fn apply_model(&mut self, reference: &str) -> Result<()> {
        let reference = reference.trim();
        if let Some((provider, model)) = reference.split_once('/') {
            if !self.cfg.providers.contains_key(provider) {
                bail!("provider '{provider}' is not configured");
            }
            self.cfg.agent.provider = provider.to_string();
            self.cfg.agent.model = model.to_string();
        } else {
            self.cfg.agent.model = reference.to_string();
        }
        self.cfg.validate()?;
        let agent = make_agent(
            &self.cfg,
            &self.paths,
            &self.agent_options,
            StartChoice::New,
        )?;
        self.set_agent(agent);
        Ok(())
    }

    fn spawn_compact(&mut self, tx: &mpsc::UnboundedSender<TuiEvent>) {
        if self.busy {
            self.push(EntryKind::Info, "A turn is already running.");
            return;
        }
        self.busy = true;
        self.status = "compacting…".into();
        let agent = self.agent.clone();
        let tx = tx.clone();
        self.turn_task = Some(tokio::spawn(async move {
            let mut guard = agent.lock().await;
            let callbacks = TuiCallbacks { tx: tx.clone() };
            let result = guard.compact(&callbacks).await;
            let text = match result {
                Ok(true) => "Context compacted.".to_string(),
                Ok(false) => "Nothing to compact yet.".to_string(),
                Err(err) => format!("Compact failed: {err:#}"),
            };
            let summary = summarize_state(&guard, false);
            let _ = tx.send(TuiEvent::Notice(text));
            let _ = tx.send(TuiEvent::TurnDone(Ok(summary)));
        }));
    }

    fn spawn_review(&mut self, tx: &mpsc::UnboundedSender<TuiEvent>) {
        if self.busy {
            self.push(EntryKind::Info, "A turn is already running.");
            return;
        }
        self.busy = true;
        self.status = "reviewing…".into();
        let agent = self.agent.clone();
        let tx = tx.clone();
        self.turn_task = Some(tokio::spawn(async move {
            let mut guard = agent.lock().await;
            let callbacks = TuiCallbacks { tx: tx.clone() };
            let result = guard.manual_review(&callbacks).await;
            let text = match result {
                Ok(outcome) => outcome.notice(),
                Err(err) => format!("Review failed: {err:#}"),
            };
            let summary = summarize_state(&guard, false);
            let _ = tx.send(TuiEvent::Notice(text));
            let _ = tx.send(TuiEvent::TurnDone(Ok(summary)));
        }));
    }
}

/// Context-usage colour thresholds, matching the transcript accent
/// palette: green <50%, yellow 50-80%, orange 80-95%, red ≥95%.
fn context_color(percent: u64) -> Color {
    match percent {
        0..=49 => Color::Green,
        50..=79 => Color::Yellow,
        80..=94 => Color::LightRed,
        _ => Color::Red,
    }
}

/// One-line status bar: model, context estimate/window, session tokens,
/// estimated cost (when a price is configured), elapsed time and flags.
#[allow(clippy::too_many_arguments)]
fn status_bar_text(
    provider: &str,
    model: &str,
    context_tokens: usize,
    context_window: usize,
    session_tokens: u64,
    price_per_mtok: f64,
    elapsed: std::time::Duration,
    yolo: bool,
) -> String {
    const MAX_MODEL: usize = 26;
    let model_label = if model.chars().count() > MAX_MODEL {
        format!("{}…", model.chars().take(MAX_MODEL - 1).collect::<String>())
    } else {
        model.to_string()
    };
    let window = context_window.max(1);
    let percent = ((context_tokens as f64 / window as f64) * 100.0).round() as u64;
    let mut out = format!("{provider}/{model_label} · ctx {percent}%");
    if context_tokens > 0 || context_window > 0 {
        out.push_str(&format!(
            " ({}/{})",
            crate::util::truncate_chars(&format_tokens(context_tokens as u64), 8),
            format_tokens(window as u64)
        ));
    }
    if session_tokens > 0 {
        out.push_str(&format!(" · {} tok", format_tokens(session_tokens)));
    }
    if price_per_mtok > 0.0 && session_tokens > 0 {
        let cost = session_tokens as f64 / 1_000_000.0 * price_per_mtok;
        out.push_str(&format!(" · ${cost:.4}"));
    }
    let secs = elapsed.as_secs();
    out.push_str(&format!(
        " · {:02}:{:02}:{:02}",
        secs / 3600,
        (secs / 60) % 60,
        secs % 60
    ));
    if yolo {
        out.push_str(" · YOLO");
    }
    out
}

fn format_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}m", tokens as f64 / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{:.1}k", tokens as f64 / 1_000.0)
    } else {
        tokens.to_string()
    }
}

impl App {
    fn render(&mut self, frame: &mut Frame) {
        let matches = command_matches(&self.input.text);
        let popup_open = !matches.is_empty() && !self.popup_dismissed;
        let area = frame.area();
        let input_width = area.width.saturating_sub(2).max(1) as usize;
        let input_rows = self
            .input
            .text
            .split('\n')
            .map(|line| {
                let width = text_width(line);
                if width == 0 {
                    1
                } else {
                    width.div_ceil(input_width)
                }
            })
            .sum::<usize>()
            .max(1);
        let input_height = (input_rows as u16 + 2).clamp(3, 8);
        let popup_height = if popup_open {
            (matches.len() as u16 + 2).clamp(3, 12)
        } else {
            0
        };
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(3),
                Constraint::Min(3),
                Constraint::Length(popup_height),
                Constraint::Length(1),
                Constraint::Length(input_height),
                Constraint::Length(1),
            ])
            .split(area);

        self.render_header(frame, chunks[0]);
        self.render_transcript(frame, chunks[1]);
        if popup_open {
            self.render_popup(frame, chunks[2], &matches);
        }
        self.render_status_bar(frame, chunks[3]);
        self.render_input(frame, chunks[4]);
        self.render_footer(frame, chunks[5]);
        if self.approval.is_some() {
            self.render_approval(frame);
        }
    }

    fn render_approval(&self, frame: &mut Frame) {
        let Some(request) = &self.approval else {
            return;
        };
        let screen = frame.area();
        let width = (screen.width as u32 * 7 / 10).clamp(30, screen.width as u32) as u16;
        let text = format!("{}\n\n[y] approve   [n] deny", request.prompt);
        let lines = text.lines().count() as u16;
        let height = (lines + 2).clamp(5, screen.height);
        let area = Rect {
            x: screen.x + (screen.width.saturating_sub(width)) / 2,
            y: screen.y + (screen.height.saturating_sub(height)) / 2,
            width,
            height,
        };
        let paragraph = Paragraph::new(text)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(" Approval needed ")
                    .border_style(Style::default().fg(Color::Yellow)),
            )
            .wrap(Wrap { trim: false });
        frame.render_widget(Clear, area);
        frame.render_widget(paragraph, area);
    }

    fn render_header(&self, frame: &mut Frame, area: Rect) {
        let title = Line::from(vec![
            Span::styled(
                " D AGENT ",
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(format!("  {}/{}", self.provider, self.model)),
        ]);
        let session = Line::from(format!(
            " {}  ·  {}  ·  {}",
            self.session_id,
            truncate_chars(&self.cwd.display().to_string(), 70),
            self.status
        ));
        let block = Block::default().borders(Borders::ALL).title(" D Agent ");
        let paragraph = Paragraph::new(vec![title, session]).block(block);
        frame.render_widget(paragraph, area);
    }

    fn build_transcript_lines(&self) -> Vec<ratatui::text::Line<'static>> {
        let mut lines: Vec<ratatui::text::Line<'static>> = Vec::new();
        for entry in &self.entries {
            let (prefix, style) = match entry.kind {
                EntryKind::User => (
                    "you \u{203a} ",
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ),
                EntryKind::Assistant => ("agent \u{203a} ", Style::default().fg(Color::Green)),
                EntryKind::Reasoning => {
                    ("thinking \u{203a} ", Style::default().fg(Color::DarkGray))
                }
                EntryKind::Tool => ("  \u{2192} ", Style::default().fg(Color::Blue)),
                EntryKind::ToolOk => ("  \u{2713} ", Style::default().fg(Color::DarkGray)),
                EntryKind::ToolError => ("  \u{2717} ", Style::default().fg(Color::Red)),
                EntryKind::Learning => ("\u{2726} ", Style::default().fg(Color::Magenta)),
                EntryKind::Info => ("i ", Style::default().fg(Color::Yellow)),
                EntryKind::Error => ("error \u{203a} ", Style::default().fg(Color::Red)),
            };
            let mut first = true;
            for line in entry.text.lines() {
                let lead = if first { prefix } else { "  " };
                lines.push(Line::from(vec![
                    Span::styled(lead, style),
                    Span::styled(line.to_string(), style),
                ]));
                first = false;
            }
            if entry.text.is_empty() {
                lines.push(Line::from(Span::styled(prefix, style)));
            }
            lines.push(Line::default());
        }
        lines
    }

    fn render_transcript(&mut self, frame: &mut Frame, area: Rect) {
        let inner_width = area.width.saturating_sub(2);
        let inner_height = area.height.saturating_sub(2) as usize;
        let (lines, total) = match &self.transcript_cache {
            Some((rev, width, total, cached))
                if *rev == self.entries_rev && *width == inner_width =>
            {
                (cached.clone(), *total)
            }
            _ => {
                let built = self.build_transcript_lines();
                let probe = Paragraph::new(built.clone())
                    .block(
                        Block::default()
                            .borders(Borders::ALL)
                            .title(" Conversation "),
                    )
                    .wrap(Wrap { trim: false });
                let total = probe.line_count(inner_width);
                self.transcript_cache = Some((self.entries_rev, inner_width, total, built.clone()));
                (built, total)
            }
        };
        let max = total.saturating_sub(inner_height);
        self.max_scroll = max;
        if self.follow {
            self.scroll = max;
        } else {
            self.scroll = self.scroll.min(max);
        }
        let scroll = self.scroll.min(u16::MAX as usize) as u16;
        let paragraph = Paragraph::new(lines)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(" Conversation "),
            )
            .wrap(Wrap { trim: false });
        frame.render_widget(paragraph.scroll((scroll, 0)), area);
    }

    fn render_popup(
        &self,
        frame: &mut Frame,
        area: Rect,
        matches: &[&'static (&'static str, &'static str)],
    ) {
        if area.height == 0 || area.width == 0 {
            return;
        }
        let items = matches
            .iter()
            .map(|(command, description)| {
                ListItem::new(Line::from(vec![
                    Span::styled(format!("{command:<12}"), Style::default().fg(Color::Cyan)),
                    Span::raw(*description),
                ]))
            })
            .collect::<Vec<_>>();
        let list = List::new(items)
            .block(Block::default().borders(Borders::ALL).title(" Commands "))
            .highlight_style(
                Style::default()
                    .bg(Color::DarkGray)
                    .add_modifier(Modifier::BOLD),
            );
        let mut state = ratatui::widgets::ListState::default();
        state.select(Some(self.popup_index.min(matches.len().saturating_sub(1))));
        frame.render_widget(Clear, area);
        frame.render_stateful_widget(list, area, &mut state);
    }

    fn render_input(&mut self, frame: &mut Frame, area: Rect) {
        self.input_area = area;
        let title = if self.busy {
            " Message (turn running) "
        } else {
            " Message (Enter send · Shift+Enter newline · Tab complete) "
        };
        let block = Block::default().borders(Borders::ALL).title(title);
        let inner = block.inner(area);
        let inner_height = inner.height as usize;
        let (line, column) = self.input.line_and_column();
        let inner_width = inner.width.max(1) as usize;
        let input_lines: Vec<&str> = self.input.text.split('\n').collect();
        let before_caret: String = input_lines
            .get(line)
            .map(|text| text.chars().take(column).collect())
            .unwrap_or_default();
        let caret_column = text_width(&before_caret);
        let mut caret_row = 0usize;
        let mut rows_before = 0usize;
        for (index, text) in input_lines.iter().enumerate() {
            let width = text_width(text);
            let rows = if width == 0 {
                1
            } else {
                width.div_ceil(inner_width)
            };
            if index == line {
                caret_row = rows_before + caret_column / inner_width;
            }
            rows_before += rows;
        }
        let scroll = caret_row.saturating_sub(inner_height.saturating_sub(1));
        self.input_scroll = scroll;
        let paragraph = Paragraph::new(self.input.text.clone())
            .block(block)
            .wrap(Wrap { trim: false });
        frame.render_widget(
            paragraph.scroll((scroll.min(u16::MAX as usize) as u16, 0)),
            area,
        );

        if inner.width > 0 && inner.height > 0 {
            let row = caret_row.saturating_sub(scroll);
            let col = (caret_column % inner_width).min(inner_width - 1);
            if row < inner_height {
                frame.set_cursor_position((inner.x + col as u16, inner.y + row as u16));
            }
        }
    }

    fn render_status_bar(&self, frame: &mut Frame, area: Rect) {
        let window = self.context_window();
        let percent = ((self.context_tokens as f64 / window.max(1) as f64) * 100.0)
            .round()
            .clamp(0.0, 999.0) as u64;
        let text = status_bar_text(
            &self.provider,
            &self.model,
            self.context_tokens,
            window,
            self.session_tokens,
            self.cfg.limits.price_usd_per_mtok,
            self.started_at.elapsed(),
            self.cfg.security.approval_mode == crate::config::ApprovalMode::Never,
        );
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                text,
                Style::default().fg(context_color(percent)),
            ))),
            area,
        );
    }

    fn context_window(&self) -> usize {
        self.cfg.context_window().max(8_000)
    }

    fn render_footer(&self, frame: &mut Frame, area: Rect) {
        let hint = if self.approval.is_some() {
            "approval pending · y approve · n deny · Esc deny · Ctrl+C deny and cancel"
        } else if self.busy {
            "working… · Ctrl+C cancels · PgUp/PgDn scroll"
        } else if self.follow {
            "Enter send · Shift+Enter newline · Ctrl+Z undo · / commands · Ctrl+C quit"
        } else {
            "scrolled up · PgDn to follow · Enter send · Ctrl+C quit"
        };
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                hint,
                Style::default().fg(Color::DarkGray),
            ))),
            area,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    #[test]
    fn tui_approver_waits_for_the_event_loop_answer() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let approver = TuiApprover { tx };
        let worker = std::thread::spawn(move || approver.approve("call_1", "run a command?"));
        match rx.blocking_recv().unwrap() {
            TuiEvent::Approval { prompt, reply } => {
                assert_eq!(prompt, "run a command?");
                reply.send(true).unwrap();
            }
            _ => panic!("expected an approval event"),
        }
        assert!(worker.join().unwrap());
    }

    #[test]
    fn approval_keys_approve_deny_or_do_nothing() {
        assert_eq!(
            approval_decision(key(KeyCode::Char('y'), KeyModifiers::NONE)),
            Some(true)
        );
        assert_eq!(
            approval_decision(key(KeyCode::Char('Y'), KeyModifiers::SHIFT)),
            Some(true)
        );
        assert_eq!(
            approval_decision(key(KeyCode::Enter, KeyModifiers::NONE)),
            Some(true)
        );
        assert_eq!(
            approval_decision(key(KeyCode::Char('n'), KeyModifiers::NONE)),
            Some(false)
        );
        assert_eq!(
            approval_decision(key(KeyCode::Esc, KeyModifiers::NONE)),
            Some(false)
        );
        assert_eq!(
            approval_decision(key(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Some(false)
        );
        assert_eq!(
            approval_decision(key(KeyCode::Char('x'), KeyModifiers::NONE)),
            None
        );
        assert_eq!(
            approval_decision(key(KeyCode::Backspace, KeyModifiers::NONE)),
            None
        );
    }

    #[test]
    fn status_bar_reports_context_and_flags() {
        let text = status_bar_text(
            "openrouter",
            "meta/muse-ember-1.1:free-extra-long-name",
            64_000,
            128_000,
            15_500,
            2.0,
            std::time::Duration::from_secs(3_723),
            true,
        );
        assert!(
            text.contains("openrouter/meta/muse-ember-1.1:free-…"),
            "{text}"
        );
        assert!(text.contains("ctx 50%"), "{text}");
        assert!(text.contains("(64.0k/128.0k)"), "{text}");
        assert!(text.contains("15.5k tok"), "{text}");
        assert!(text.contains("$0.0310"), "{text}");
        assert!(text.contains("01:02:03"), "{text}");
        assert!(text.ends_with("YOLO"), "{text}");
        assert_eq!(context_color(10), ratatui::style::Color::Green);
        assert_eq!(context_color(60), ratatui::style::Color::Yellow);
        assert_eq!(context_color(85), ratatui::style::Color::LightRed);
        assert_eq!(context_color(99), ratatui::style::Color::Red);
        let quiet = status_bar_text("p", "m", 0, 8_000, 0, 0.0, std::time::Duration::ZERO, false);
        assert!(quiet.contains("ctx 0%"), "{quiet}");
        assert!(!quiet.contains('$'), "{quiet}");
        assert!(!quiet.contains("YOLO"), "{quiet}");
    }

    #[test]
    fn click_maps_to_wrapped_positions() {
        // Single line, no wrap: row 0 col 3 -> char 3.
        assert_eq!(cursor_for_click("hello world", 20, 0, 3), 3);
        // Width 5: "hello world" wraps to rows [hello][ worl][d];
        // row 2 col 1 -> char index 11 (past 'd' at visual col 0... walked: row2 starts at char 10 ('d'), col 1 lands after it).
        assert_eq!(cursor_for_click("hello world", 5, 2, 1), 11);
        // Row 1 col 0 -> char 5 (space).
        assert_eq!(cursor_for_click("hello world", 5, 1, 0), 5);
        // Multiline: second line starts after the newline char.
        assert_eq!(cursor_for_click("ab\ncd", 10, 1, 1), 4);
        // Clicking past everything clamps to the end.
        assert_eq!(cursor_for_click("ab\ncd", 10, 9, 9), 5);
        assert_eq!(cursor_for_click("", 10, 0, 0), 0);
    }

    #[test]
    fn input_editing_tracks_unicode_cursor() {
        let mut input = InputState::default();
        for ch in "héllo".chars() {
            input.insert_char(ch);
        }
        assert_eq!(input.text, "héllo");
        assert_eq!(input.cursor, 5);
        input.left();
        input.left();
        input.backspace();
        assert_eq!(input.text, "hélo");
        assert_eq!(input.cursor, 2);
        input.delete();
        assert_eq!(input.text, "héo");
        input.home();
        assert_eq!(input.cursor, 0);
        input.end();
        assert_eq!(input.cursor, 3);
    }

    #[test]
    fn input_multiline_navigation_and_history() {
        let mut input = InputState::default();
        input.set_text("first\nsecond");
        input.home();
        assert_eq!(input.cursor, 6);
        input.left();
        input.home();
        assert_eq!(input.cursor, 0);
        input.end();
        assert_eq!(input.cursor, 5);
        input.remember("first\nsecond".into());
        input.remember("another".into());
        input.set_text("draft");
        input.history_prev();
        assert_eq!(input.text, "another");
        input.history_prev();
        assert_eq!(input.text, "first\nsecond");
        input.history_next();
        assert_eq!(input.text, "another");
        input.history_next();
        assert_eq!(input.text, "draft");
    }

    #[test]
    fn paste_is_one_undo_step_and_normalizes_newlines() {
        let mut input = InputState::default();
        input.set_text("keep ");
        input.insert_text("a\r\nb\rc");
        assert_eq!(input.text, "keep a\nb\nc");
        assert_eq!(input.cursor, 10);
        input.undo();
        assert_eq!(input.text, "keep ");
        assert_eq!(input.cursor, 5);
        input.redo();
        assert_eq!(input.text, "keep a\nb\nc");
    }

    #[test]
    fn typing_runs_are_grouped_into_one_undo_step() {
        let mut input = InputState::default();
        for ch in "abc".chars() {
            input.insert_char(ch);
        }
        input.undo();
        assert_eq!(input.text, "");
        assert_eq!(input.cursor, 0);
        input.redo();
        assert_eq!(input.text, "abc");
        assert_eq!(input.cursor, 3);
    }

    #[test]
    fn cursor_movement_starts_a_new_undo_step() {
        let mut input = InputState::default();
        input.insert_char('a');
        input.insert_char('b');
        input.left();
        input.insert_char('X');
        assert_eq!(input.text, "aXb");
        input.undo();
        assert_eq!(input.text, "ab");
        input.undo();
        assert_eq!(input.text, "");
    }

    #[test]
    fn backspace_runs_are_grouped() {
        let mut input = InputState::default();
        input.set_text("ab");
        input.backspace();
        input.backspace();
        assert_eq!(input.text, "");
        input.undo();
        assert_eq!(input.text, "ab");
        assert_eq!(input.cursor, 2);
    }

    #[test]
    fn kill_line_and_kill_to_start_are_undoable() {
        let mut input = InputState::default();
        input.set_text("hello\nworld");
        input.home();
        input.kill_line();
        assert_eq!(input.text, "hello\n");
        input.undo();
        assert_eq!(input.text, "hello\nworld");

        input.end();
        input.kill_to_start();
        assert_eq!(input.text, "hello\n");
        assert_eq!(input.cursor, 6);
        input.undo();
        assert_eq!(input.text, "hello\nworld");
    }

    #[test]
    fn wide_characters_take_two_columns() {
        assert_eq!(text_width("hello"), 5);
        assert_eq!(text_width("日本語"), 6);
        assert_eq!(text_width("e\u{301}"), 1);
        assert_eq!(text_width("🙂"), 2);
    }

    #[test]
    fn command_popup_matches_prefix_only() {
        let matches = command_matches("/se");
        assert!(matches.iter().any(|(command, _)| *command == "/session"));
        assert!(!matches.iter().any(|(command, _)| *command == "/help"));
        assert!(command_matches("hello").is_empty());
        assert!(command_matches("/help me").is_empty());
        assert!(command_matches("/help\nmore").is_empty());
    }

    #[tokio::test]
    async fn tui_refuses_non_interactive_terminal() {
        let home = TempDir::new().unwrap();
        let paths = Paths::discover(Some(home.path().to_path_buf()), Some("tui".into())).unwrap();
        let err = run(Config::defaults(), paths, TuiOptions::default())
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("interactive terminal"));
    }
}
