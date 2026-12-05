# Architecture

D Agent is one Rust crate with a library (`d_agent`) and a CLI (`d-agent`). The agent loop, storage,
providers, TUI and gateway all live in the library so every surface is testable and embeddable.

## Modules

| Module | Responsibility |
| --- | --- |
| `paths` | Per-profile home, config/memory/skills/db/history paths, `.env` loading |
| `config` | Typed JSON config (`dagent.json`), legacy TOML migration, defaults, validation, dotted get/set, env overrides |
| `message` | Provider-neutral messages, tool calls, requests/responses, API normalization, token estimates |
| `provider` | `Provider` trait, retry/fallback chain, OpenAI and native Anthropic adapters |
| `session` | SQLite schema, message persistence, FTS5 + fallback search, metrics, todos, learning events, skill stats |
| `memory` | Two curated stores, atomic batches, budgets, unique-substring patch/remove, injection scan |
| `skills` | SKILL.md parsing, progressive discovery, support files, create/patch/write/delete, ranking |
| `prompt` | Stable/context/volatile system-prompt tiers, project context, workspace snapshot |
| `tools` | Tool trait/registry/context, parallel read-only execution, approvals, review whitelist |
| `tools::*` | Shell, files, search, web, memory, skills, sessions, todos, delegation |
| `learning` | Trigger classification, review prompts, restricted tool loop, outcome journal |
| `agent` | Session lifecycle, turn loop, compression, callbacks, subagents, manual review |
| `tui` | Full-screen `ratatui` front end over the same `Agent`, editor and command palette |
| `mcp` | MCP stdio client: discovery handshake, `tools/call`, `mcp__*` tool wrappers |
| `cron` | Scheduled prompt jobs: JSON store, due-time math, interval and daily schedules |
| `report` | Self-contained HTML usage and learning dashboard |
| `gateway` | OpenAI-compatible HTTP/SSE server, auth, session routing, LRU agent cache |
| `main` | Clap CLI, REPL, slash commands, diagnostics, surface wiring |

## One turn

```
Agent::run_turn(input)
  ├─ persist user message
  ├─ build ToolContext (session id, cwd, stores, approver, delegate runner)
  ├─ loop:
  │    ├─ maybe_compress() when the estimated prompt approaches the window
  │    ├─ ProviderChain::complete(ChatRequest { frozen system, history, tools })
  │    ├─ persist assistant message (content, tool calls, reasoning)
  │    ├─ if no tool calls: break
  │    ├─ ToolRegistry::execute_all(calls)
  │    │    ├─ all read-only  → join_all, order preserved
  │    │    └─ otherwise      → sequential
  │    └─ persist each tool result
  ├─ record per-turn metrics and skill outcomes
  └─ maybe run_review(reason, transcript)
```

The history sent to providers is normalized: consecutive same-role text messages are merged,
empty assistant rows are dropped, orphaned tool results become user-visible notes, and missing
tool results are filled with cancellation messages. This keeps resumed/crashed sessions valid for
strict APIs.

### Frozen prompt

`build_system_prompt` concatenates three tiers:

1. **Stable** — identity/SOUL, tool-use guidance, memory guidance, session-search guidance, skills
   guidance, platform hint, optional operator message.
2. **Context** — one project context file, workspace/git snapshot.
3. **Volatile** — skills index, rendered memory stores, current time/session/model, runtime env.

It is rendered once in `Agent::new_inner`. `MemoryStore` and `SkillsStore` are shared with tools;
writes update disk and the store's in-memory state but never rebuild the running prompt. A new
session (or `/new`) reloads everything. This preserves prefix caching and prevents the model from
following instructions that appeared mid-conversation.

### Context compression

When estimated tokens exceed `context_window * compress_at`, the agent summarizes all but the last
`protect_last_n` messages, stores the summary and cutoff in SQLite, and rebuilds in-memory history as
`[summary message] + recent tail`. The split point is moved back so a tool result is never separated
from its assistant tool call. `/compact` forces the same path.

## Learning review

`review_trigger` requires `learning.enabled`, respects the per-session cap and cooldown, and fires
when any of these are true:

- correction language in the user message (`review_on_correction`);
- at least `min_tool_calls` calls in the turn (`review_on_complex`);
- a skill was loaded (`review_on_skill_use`);
- `nudge_interval` user turns elapsed since the last review.

The review is a separate internal session (`platform = "review"`) linked to the parent. It receives:

- a transcript capped by `learning.transcript_chars`;
- `learning` review system prompt;
- a combined/memory-only/skill-only instruction based on enabled stores;
- tools from `ToolRegistry::for_review`: `memory`, `skills_list`, `skill_view`, `skill_manage`,
  `read_file`, `search_files`.

It runs at most `max_review_turns` model turns with `autonomous = true`. Memory/skill tools record
`memory_*` and `skill_*` events against the review session; at the end `run_review` deduplicates
those events into a `ReviewOutcome`, journals one `review` event on the parent, and the CLI prints a
short notice. Errors are journaled as `review_error` and never roll back the user's turn.

Read-before-write is enforced by `SkillsStore::manage`: a patch/edit of an existing SKILL.md (or an
overwrite/removal of an existing support file) requires a fresh `skill_view` in the same tool
context. This prevents a reviewer from patching text it never saw.

### Why the review is restricted

The reviewer should improve future behavior, not perform more task work. Excluding shell, web,
session search, todos, and delegation keeps it fast, cheap, and safe, and prevents recursive
learning reviews. It can still read repository files so a skill patch can be grounded in the real
commands and paths.

## Storage

SQLite is opened once and shared through `Mutex<Connection>` behind `Arc<SessionStore>`. Schema:

- `sessions` — id, title, timestamps, parent, model/provider, cwd, platform, summary/cutoff;
- `messages` — role, content, JSON tool calls, tool_call_id, name, reasoning;
- `messages_fts` — FTS5 mirror maintained by triggers (if available);
- `messages_plain_search` — fallback mirror when FTS5 is unavailable;
- `todos` — per-session task list;
- `learning_events` — journal rows;
- `learning_state` — last review turn and count per session;
- `turn_metrics`, `skill_stats` — usage/cost/reliability aggregates.

FTS5 availability is detected at startup. Queries are tokenized into quoted terms joined with `OR`
and ranked by `bm25`; punctuation-only queries fall back to `LIKE`. Review sessions are excluded
from search and from normal session listings.

Memory files are newline-delimited entries separated by `\n§\n`, written atomically. Batch
application clones entries, applies operations in order, checks the final joined length against the
budget, and only then writes. A failure leaves both memory and disk unchanged.

## Providers

`Provider` is deliberately small:

```rust
async fn complete(&self, request: &ChatRequest) -> Result<ChatResponse, ProviderError>;
async fn complete_stream(&self, request: &ChatRequest, on_delta: &mut dyn FnMut(&str))
    -> Result<ChatResponse, ProviderError>; // default: buffer and emit once
```

`complete_stream` is the only place deltas reach a surface. Both adapters parse
SSE, reassemble split tool-call fragments, and detect gateways that ignore
`stream: true` (plain JSON body, or HTTP 400/422/501) so they fall back to the
buffered path. `ProviderChain::complete_stream` streams only the first attempt:
retries and fallbacks stay buffered, which keeps a failed half-answer from being
printed twice. The agent forwards deltas through `AgentCallbacks::on_assistant_delta`,
which the CLI implements and every other surface ignores by default.

`ProviderChain` holds the primary plus configured fallbacks, retries retryable failures with short
backoff, and returns the provider/model that actually answered. `build_chain` requires a credential
for non-local providers and constructs either `OpenAiProvider` or `AnthropicProvider` from the
provider's `kind`, `base_url`, `auth`, `api_key_env`, `context_window` and `headers`. Endpoints are
universal: no OpenAI account or OpenAI base URL is assumed.

Header precedence is deterministic: protocol defaults, generated auth (`bearer`, `x-api-key`,
`api-key` or none), then user headers, which win. Runtime keys from `--api-key` / `D_AGENT_API_KEY`
exist only in memory; `ProviderConfig::runtime_api_key` is skipped by serde.

The OpenAI adapter supports both `max_tokens` and `max_completion_tokens` models, content arrays,
`reasoning_content`, streaming-free JSON tool calls, and provider-specific headers. The Anthropic
adapter translates the neutral messages/tools into Messages API blocks, including tool_use and
tool_result blocks, and normalized usage. Both normalize the response back into the same
`ChatResponse`.

## Surfaces

All three user surfaces share one `Agent` API; none re-implements the turn loop.

**CLI / REPL (`main.rs`)** owns argument parsing, provider overrides, the rustyline loop, console
callbacks and slash commands. The bare `d-agent` command starts the TUI when attached to a
terminal; `d-agent chat` starts the line REPL. One-shot `run` and `chat -p` use the same
`Agent::run_turn`.

**TUI (`tui.rs`)** keeps the `Agent` behind a `tokio::sync::Mutex`, serializes turns, and receives
progress through an `mpsc` channel from an `AgentCallbacks` implementation. Input, transcript
scrolling, command completion and rendering run on the UI loop. Approval-required actions are denied
because a blocking prompt would deadlock the full-screen interface; `--yolo` removes the gate.

**Gateway (`gateway.rs`)** maps OpenAI chat requests to agent turns. It stores per-session agent
handles behind async mutexes so requests for one session serialize while different sessions run
concurrently. The cache is LRU-bounded at 64 agents; eviction is safe because history is durable in
SQLite. Stateless requests fold the supplied user/assistant turns into one prompt; requests with
`x-session-id` send only the newest user turn. SSE is transport-level while the provider adapter
remains non-streaming.

## Tools

Every tool implements `schema()`, `toolset()`, `read_only()`, and `execute(args, ctx)`. The registry:

- loads tools according to `agent.toolsets` / `agent.disabled_tools`;
- validates JSON arguments;
- caps output at `security.max_tool_output_chars`;
- runs read-only batches concurrently and mutations sequentially;
- exposes no terminal/web/session tools to the reviewer.

`ToolContext` is the only capability surface a tool receives: paths, cwd, session id, config,
shared memory/skills/sessions/todos, approval hook, viewed-skill set, and an optional delegate
runner. A tool cannot reach the agent loop.

Approval is layered: dangerous shell commands are classified and gated under
`approval_mode = dangerous`; all file writes are gated under `all`; memory/skill writes are gated by
their own `write_approval` flags. Autonomous contexts have no approver and refuse approval-required
actions.

Delegation is inverted through the `DelegateRunner` trait so the tool module stays independent of
`agent`. `SubagentRunner` creates a fresh `Agent` with `automatic_learning = false`, depth `+1`, the
parent cwd, and a depth limit of two.

## Testing

Unit tests live beside modules. `src/agent.rs` tests use a scripted `MockProvider` that records
requests and pops canned responses; they cover:

- persistence and the frozen prompt across a memory write;
- a tool-call round trip with real `read_file` output;
- an automatic correction-triggered review that writes memory, journals events, and reports changes.

`tests/cli.rs` exercises the compiled binary with isolated `D_AGENT_HOME`: help/version, offline
`doctor`, memory round-trip, seeded skills, JSON config get/set, provider add/list/remove, TUI
non-TTY behavior, gateway help, tool listing, and empty-history commands.

`gateway` tests bind a real HTTP server on port 0 and a mock OpenAI-compatible upstream. They cover
health, bearer auth, `/v1/models`, non-streaming chat, session reuse, session listing and SSE
`[DONE]`. `tui` tests cover Unicode cursor editing, multiline navigation, history, command-prefix
matching and the non-TTY guard.

No test requires network access.

## Extension points

- **New provider** — implement `Provider`, add a `ProviderKind` only if the wire format is new, and
  build it in `provider::build_one`.
- **New tool** — implement `Tool`, add it to `ToolRegistry::standard`, optionally include it in
  `for_review` if it is safe and read-only.
- **New learning signal** — extend `ReviewSignals` and `review_trigger`; keep the reviewer's tool
  whitelist narrow.
- **Embedding** — use `Agent::new` / `resume` with an `AgentCallbacks` implementation. The CLI,
  TUI and gateway are consumers of the same library API.
- **New surface** — call `Agent::run_turn` with an `AgentCallbacks` implementation. Do not duplicate
  tool execution, approvals or learning outside the agent.
