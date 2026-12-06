# Hermes parity

D Agent is inspired by the learning-loop architecture of
[NousResearch/hermes-agent](https://github.com/NousResearch/hermes-agent), but it is an independent
Rust implementation. This page describes **what D Agent 0.12 actually implements** and where it
differs. It is not a claim of 100% feature parity.

## Core learning loop

| Capability | D Agent | Notes |
| --- | --- | --- |
| Frozen system prompt / prefix caching | ✅ | rendered once per session; memory/skill writes do not mutate it |
| Curated long-term memory | ✅ | `MEMORY.md` + `USER.md`, hard budgets, atomic batches, `memory consolidate` planner |
| Progressive-disclosure skills | ✅ | index + `SKILL.md` + `references/`, `templates/`, `scripts/`, `assets/`, `examples/` |
| Skill self-improvement | ✅ | reviewer patches existing skills or creates class-level skills |
| Read-before-write protection | ✅ | patch requires a fresh `skill_view` in the same context |
| Post-turn learning review | ✅ | correction, complex-turn, repeated-tool-error, skill-use and interval triggers |
| Restricted reviewer toolset | ✅ | memory/skills plus read-only file search; no shell/web/session/delegation |
| Learning journal and aggregates | ✅ | `journey`, `insights`, per-session review caps/cooldowns |
| Session persistence | ✅ | SQLite with messages, tool calls, metrics, todos |
| Full-text session search | ✅ | FTS5, portable `LIKE` fallback |
| Cross-session recall | ✅ | `session_search` tool + session tail reading |
| Context compression | ✅ | summary + protected recent tail, `/compact` |
| Subagents | ✅ | inverted delegate runner, depth limit, no learning in children |
| Prompt-injection scanning | ✅ | project/web content treated as untrusted |
| Approval-gated dangerous tools | ✅ | `never` / `dangerous` / `all`; TUI modal, CLI prompt and headless denial share one `Approver` seam |
| Bounded binary downloads | ✅ | `download_file`: streaming write, content-type, 25 MiB cap, approval, parent directories |

## Interfaces

| Capability | D Agent | Notes |
| --- | --- | --- |
| CLI + one-shot runs | ✅ | `d-agent`, `run`, `chat -p` |
| Interactive REPL | ✅ | slash commands, history, streaming callbacks |
| Full-screen TUI | ✅ | `d-agent tui`, ratatui, command palette, tool/learning stream, mouse scroll, approval modal (five-minute timeout) |
| OpenAI-compatible gateway | ✅ | `/v1/models`, `/v1/chat/completions`, SSE `[DONE]`, sessions, `/metrics`, concurrency cap |
| Machine-readable output | ✅ | `--json` on `sessions`, `skills`, `cron`, `journey` and `doctor` |
| Gateway authentication | ✅ | bearer token, loopback default, CORS option |
| Background process management | ✅ | `process` tool: start, list, tail output, kill; bounded buffers and 8-process cap |
| Lifecycle hooks | ✅ | shell commands on `session_start`, `turn_end`, `session_end`; JSON payload on stdin |
| Custom slash commands | ✅ | `~/.d-agent/commands/*.md` and project templates with `{{args}}`; project overrides home |
| Session export | ✅ | `sessions export --format md\|json\|html`, versioned JSON document, HTML transcript |
| Session fork | ✅ | `sessions fork <id> --at N` copies a prefix into a child session |
| Library embedding | ✅ | `d_agent` lib with callbacks and provider injection |
| MCP client | ✅ | stdio servers as `mcp__*` tools; `tools/list` + `tools/call` only, no HTTP transport |
| Multi-platform chat gateway (Telegram/Discord/Slack/etc.) | ❌ | not implemented |
| Web UI | ❌ | not implemented |
| Image generation / editing | ❌ | not implemented |
| Browser automation | ❌ | no Playwright/CDP tool; only HTTP fetch/search/download |
| Voice / STT / TTS | ❌ | not implemented |
| Native mobile/desktop app | ❌ | not implemented |
| Multi-machine sync | ❌ | state is local to a D Agent home/profile |
| Scheduled/cron automations | ✅ | `d-agent cron`: interval or daily prompts, `tick` and `daemon`, per-job lock with stale-lock recovery |
| Usage report | ✅ | `d-agent report` writes one self-contained HTML dashboard |

## Providers and transport

| Capability | D Agent | Notes |
| --- | --- | --- |
| OpenAI-compatible endpoints | ✅ | arbitrary base URL, bearer/api-key/custom auth, extra headers |
| Native Anthropic Messages | ✅ | `x-api-key`, `anthropic-version`, tool_use/tool_result translation |
| Custom endpoint per run | ✅ | `--endpoint`, `--provider-kind`, `--auth-style`, `--key-env`, `--window`, `--extra-header` |
| Provider presets | ✅ | OpenAI, OpenRouter, Anthropic, DeepSeek, Nous, Ollama, LM Studio |
| Retry + fallback chain | ✅ | retryable statuses, primary then configured fallbacks |
| Per-provider context windows | ✅ | capped by `agent.context_window` |
| Literal or env credentials | ✅ | runtime key never serialized |
| Native Gemini/Bedrock/Vertex/Mistral SDKs | ❌ | use an OpenAI/Anthropic-compatible gateway in front of them |
| Token-level streaming from provider | ✅ | OpenAI + Anthropic adapters stream text and tool-call fragments into the CLI; gateway SSE remains transport-level |
| Provider-specific tool schemas | ⚠️ | neutral schema translated to OpenAI/Anthropic only |
| Multimodal image input | ❌ | text content only; image parts are ignored by the gateway |

## Configuration and operations

| Capability | D Agent | Notes |
| --- | --- | --- |
| JSON config | ✅ | `dagent.json` is canonical |
| Legacy TOML migration | ✅ | read once, written to JSON, old file untouched |
| Profiles | ✅ | isolated home/config/db/memory/skills |
| Environment overrides | ✅ | documented in [CONFIG.md](CONFIG.md) |
| Secret redaction | ✅ | `config show`, logs, runtime keys skipped by serde |
| Doctor diagnostics | ✅ | offline + optional network probe |
| Structured project context | ✅ | `.d-agent.md`, `AGENTS.md`, `CLAUDE.md`, Cursor rules |
| Bundled skills | ✅ | six skills seeded on first use |
| CI + offline test suite | ✅ | fmt, clippy, tests, release build |
| Docker image / sandbox | ❌ | approval model only; no container isolation |
| OpenTelemetry / metrics endpoint | ❌ | local insights only |
| Rate limiting / multi-tenant quotas | ❌ | gateway is single-operator by design |

## What “parity” means here

The important behavioral loop is present and tested: **work → review → durable memory or skill →
next session improves**. The surfaces around that loop are deliberately narrower than a
multi-platform product: D Agent is a local coding agent with a TUI and an OpenAI-compatible
gateway, not a hosted assistant with browser automation, image generation, voice and multi-machine
sync.

If a Hermes feature is not listed as ✅ above, assume it is absent rather than partially working.
The project would rather document a gap than ship a surface that looks complete but is not.

## Roadmap candidates

- Token streaming from provider adapters into the gateway and TUI.
- Provider-native multimodal content (images) and an image tool.
- MCP HTTP/SSE transports and OAuth; stdio MCP servers are supported.
- A browser automation tool with a sandbox boundary.
- Optional scheduled reviews/automations.
- Multi-platform gateway adapters, separate from the OpenAI-compatible API.

Contributions that keep the learning loop honest and the tests offline are welcome.
