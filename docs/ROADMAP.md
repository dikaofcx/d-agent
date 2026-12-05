# Roadmap and brainstorm

This page is the working plan, not a marketing list. Every item states the user
problem, the shape of the change, the risk, and what "done" means. Items move to
`README.md` only after they ship with tests.

Guiding rule: **the learning loop is the product.** Anything that does not make a
future session measurably better, cheaper or safer is a toy.

## Where the harness stands (0.2)

Shipped: frozen prompt, curated memory (`USER.md` + `MEMORY.md`), progressive
skills with read-before-write, post-turn reviewer with a restricted toolset,
learning journal and insights, SQLite sessions with FTS5, compression, subagents,
approvals, universal providers, TUI, REPL, OpenAI-compatible gateway, lifecycle
hooks, custom slash commands, session export, scheduled prompts, HTML report, and
provider-level streaming.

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
| Trigger a review on repeated tool errors (`min_tool_errors`, default 2) | The agent repeats the same broken command across sessions |
| `d-agent memory consolidate` | Memory hits its budget and silently stops accepting facts |
| Skill confidence decay | A skill that failed twice is still ranked as if it were fresh |
| Review budget accounting in `insights` | Review cost is invisible; it is the main token expense |
| Journal `lesson` events with the triggering turn id | `journey` shows what changed but not why |

All offline-testable: no provider is needed for the consolidation planner, decay
math, or cost aggregation.

## 3. Session ergonomics

- **Fork/rewind**: `d-agent sessions fork <id>` creates a child session at a
  message cutoff. Pairs naturally with compression and with trying a different
  model on the same prompt.
- **Session HTML export**: the report generator already renders sessions; a
  single-session variant is a small win.
- **`--json` everywhere**: `sessions list`, `skills list`, `cron list`,
  `doctor`, `journey`. Scripts should never parse tables.
- **`d-agent gateway --live-stream`**: forward provider deltas instead of
  transport-level SSE. Requires an agent-level callback bridge; medium risk.

## 4. Production hardening

- **Sandbox boundary**: run shell tools in a container or a `bwrap` jail when the
  platform allows it, behind `security.sandbox`. This is the largest safety gap.
- **Gateway limits**: per-token request caps, a small queue, and a `/metrics`
  endpoint with counters (requests, tokens, errors) — not OpenTelemetry.
- **Crash safety**: `cron daemon` and `gateway` currently die with the terminal;
  add a `--pidfile` and an install example for systemd/launchd.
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

## Release checklist (0.3)

- [x] MCP client with discovery, calls and a fake-server test
- [ ] `--json` on the listing commands
- [ ] `memory consolidate` planner (dry-run first)
- [ ] Review-on-error trigger with a threshold
- [ ] Gateway request caps and counters
- [ ] systemd/launchd examples for `cron daemon` and `gateway`
- [ ] CHANGELOG entry and a version bump
