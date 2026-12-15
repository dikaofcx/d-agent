# Roadmap and brainstorm

This page is the working plan, not a marketing list. Every item states the user
problem, the shape of the change, the risk, and what "done" means. Items move to
`README.md` only after they ship with tests.

Guiding rule: **the learning loop is the product.** Anything that does not make a
future session measurably better, cheaper or safer is a toy.

## Where the harness stands (0.4)

Shipped: frozen prompt, curated memory (`USER.md` + `MEMORY.md`), progressive
skills with read-before-write, post-turn reviewer with a restricted toolset,
learning journal and insights, SQLite sessions with FTS5, compression, subagents,
approvals, universal providers, TUI, REPL, OpenAI-compatible gateway, lifecycle
hooks, custom slash commands, session export, scheduled prompts, HTML report,
provider-level streaming, the MCP stdio client, `--json` on the listing and
inspection commands, a memory consolidation planner, a review trigger for
repeated tool errors, and gateway concurrency limits with `/metrics`.

Open, in priority order.

## 1. MCP client (stdio) — shipped in 0.3

**Problem.** Every capability is hand-written. A user with a local MCP server
(GitHub, Postgres, Playwright, Linear) cannot use it.

**Shape.** `mcp.servers[]` in `dagent.json` (`name`, `command`, `args`, `env`,
`enabled`). Discover `tools/list` once per agent start with a hard timeout, expose
each remote tool as `mcp__<server>__<tool>` with its JSON schema, and execute
`tools/call` in a spawned process per call. `d-agent mcp list|test` for
diagnostics; keep the reviewer whitelist MCP-free so autonomous reviews cannot
reach the network.

**Risk.** Protocol drift, slow servers, leaked child processes. Mitigate: hard
timeouts, kill-on-drop, bounded stderr capture, no MCP tools for the reviewer.

**Done when.** A fake stdio server is discovered and called in a test, a missing
binary produces one clear error instead of a hang, and `tools` lists the tools.

**Status.** Shipped: `mcp.servers[]`, per-agent discovery, per-call execution,
`d-agent mcp list|test`, and offline tests against a fake stdio server. Not yet:
HTTP/SSE transport, long-lived sessions, approval gating for MCP writes
(see [MCP.md](MCP.md)).

## 2. Learning quality

| Idea | Problem it fixes |
| --- | --- |
| ~~Trigger a review on repeated tool errors (`min_tool_errors`, default 2)~~ — shipped in 0.4 | The agent repeats the same broken command across sessions |
| ~~`d-agent memory consolidate`~~ — shipped in 0.4 (dry run by default) | Memory hits its budget and silently stops accepting facts |
| Skill confidence decay | A skill that failed twice is still ranked as if it were fresh |
| ~~Review budget accounting in `insights`~~ — shipped in 0.4 (also in the HTML report) | Review cost is invisible; it is the main token expense |
| Journal `lesson` events with the triggering turn id | `journey` shows what changed but not why |

All offline-testable: no provider is needed for the consolidation planner, decay
math, or cost aggregation.

## 3. Session ergonomics

- **Fork/rewind**: shipped in 0.4. `d-agent sessions fork <id> --at N` copies a
  message prefix into a child session (`parent_id`, platform `fork`) so another
  model or prompt can start from the same point.
- **Session HTML export**: shipped in 0.4 as `sessions export --format html`,
  one self-contained page with escaped content.
- **`--json` everywhere**: shipped in 0.4 for `sessions list`, `skills list`,
  `cron list`, `doctor` and `journey`. Scripts never parse tables.
- **`d-agent gateway --live-stream`**: shipped in 0.4. Provider deltas are
  bridged through an agent callback channel; a non-streaming provider sends the
  whole answer as one chunk.

## 4. Production hardening

- **Sandbox boundary**: run shell tools in a container or a `bwrap` jail when the
  platform allows it, behind `security.sandbox`. This is the largest safety gap.
- **Gateway limits**: shipped in 0.4 as a global `--max-concurrent` cap with a
  `429`, plus `/metrics` counters (requests, completed, errors, rejected,
  tokens, inflight) plus per-token cumulative caps (`--token-cap`, 0.13) — not OpenTelemetry.
- **Crash safety**: shipped 0.13 — `cron daemon` and `gateway` take `--pidfile`,
  shut down cleanly on Ctrl+C (pidfile removed), systemd/launchd examples in docs/AUTOMATION.md.
- **Publish artifacts**: signed release binaries, a Homebrew tap, a container
  image. None of this changes the code but it decides whether people can install
  this in one command.

## 5. Surfaces worth having

- **Multi-platform gateway** (Telegram first): the agent is already decoupled
  from the terminal; a long-poll adapter is a few hundred lines.
- **Web UI**: deliberately **not** planned here. The report plus the gateway
  cover inspection needs without a second frontend to maintain.
- **Browser automation**: only behind an MCP server or a sandboxed tool, never as
  a raw shell escape.
- **Voice / multi-machine sync / image generation**: out of scope. They are
  different products.

## How work gets accepted

1. Reproduce the problem once, in a test or a command, before the fix.
2. Keep the reviewer's toolset narrow and the default suite offline.
3. Update `README.md` plus the matching `docs/` page in the same change.
4. `cargo fmt --all -- --check`, `cargo clippy --all-targets -- -D warnings`,
   `cargo test --all`, `cargo build --release --locked`.
5. Document every gap that remains. A shipped-looking surface with no tests is
   worse than a missing feature.

## Release checklist (0.4)

- [x] MCP client with discovery, calls and a fake-server test
- [x] `--json` on the listing commands
- [x] `memory consolidate` planner (dry-run first)
- [x] Review-on-error trigger with a threshold
- [x] Gateway request caps and counters
- [x] systemd/launchd examples for `cron daemon` and `gateway`
- [x] CHANGELOG entry and a version bump
- [x] `sessions fork`, gateway `--live-stream`, review-token accounting
- [x] MCP status in `doctor`
