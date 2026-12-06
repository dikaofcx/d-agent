# Changelog

## 0.4.0 — 2026-12-06

### Added

- `d-agent memory consolidate [--target memory|user|all] [--apply] [--json]`:
  an offline planner for exact duplicates, near duplicates, over-long entries
  and budget pressure. `--apply` removes only exact duplicates; merging a near
  duplicate always stays a human decision.
- `--json` output for `sessions list`, `skills list`, `cron list`, `journey` and
  `doctor`, so scripts never parse tables.
- Learning reviews now fire on repeated tool errors
  (`learning.min_tool_errors`, default 2; `learning.review_on_tool_errors`).
- Gateway concurrency cap (`--max-concurrent`, default 16) that returns `429`
  when every slot is busy, and a `GET /metrics` endpoint with request,
  completion, error, rejection, token and inflight counters.
- systemd and launchd examples for `cron daemon` and `gateway`.
- Adaptive skill ranking: Bayesian reliability, reuse and 30-day freshness,
  adopted from the MCP/ranking work pushed to `main`.
- `mcp` accepts the older map-shaped config (`{"filesystem": {"command": …}}`)
  and converts it to `servers`, so existing configs keep working.

## 0.3.0 — 2026-12-06

### Added

- MCP stdio client: `mcp.servers[]`, per-agent discovery, per-call execution,
  tools exposed as `mcp__<server>__<tool>`, and `d-agent mcp list|test`.
- `docs/MCP.md`, `docs/ROADMAP.md` and `d-agent tools` MCP integration.

## 0.2.0 — 2026-12-06

### Added

- Scheduled prompts: `d-agent cron add|list|remove|enable|disable|run|tick|daemon`.
- Self-contained HTML usage and learning report: `d-agent report`, plus
  `d-agent report --json`.
- Provider-level streaming for OpenAI-compatible and Anthropic endpoints, with
  automatic buffered fallback and single-attempt delta printing.

## 0.1.0

First working harness: frozen prompt, curated memory, progressive skills,
post-turn learning review, SQLite sessions with FTS5, compression, subagents,
approvals, universal providers, TUI, REPL, HTTP gateway, lifecycle hooks,
custom slash commands and session export.
