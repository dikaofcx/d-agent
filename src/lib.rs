//! D Agent — a self-improving terminal agent written in Rust.
//!
//! The design follows the learning-loop architecture pioneered by Hermes Agent:
//! a stable prompt prefix, curated memory, progressive-disclosure skills, full
//! session history with FTS5 search, and a post-turn review that writes lessons
//! back into memory and skills.

pub mod agent;
pub mod bundle;
pub mod channels;
pub mod commands;
pub mod config;
pub mod cron;
pub mod docs_search;
pub mod export;
pub mod gateway;
pub mod headless;
pub mod hooks;
pub mod import_agent;
pub mod learning;
pub mod mcp;
pub mod mcp_server;
pub mod memory;
pub mod message;
pub mod paths;
pub mod prompt;
pub mod provider;
pub mod report;
pub mod session;
pub mod skills;
pub mod stickers;
pub mod symbols;
pub mod tools;
pub mod tui;
pub mod util;

pub use agent::{Agent, AgentCallbacks, AgentOptions, ConsoleCallbacks, TurnResult};
pub use config::Config;
pub use memory::MemoryStore;
pub use message::{ChatRequest, ChatResponse, Message, Role, ToolCall, ToolSchema, Usage};
pub use paths::Paths;
pub use session::SessionStore;
pub use skills::SkillsStore;

/// Version string used by the CLI, skills manifest and doctor.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
