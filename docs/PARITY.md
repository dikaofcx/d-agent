# Hermes parity

D Agent is inspired by the learning-loop architecture of
[NousResearch/hermes-agent](https://github.com/NousResearch/hermes-agent), but it is an independent
Rust implementation. This page describes **what D Agent 0.14 actually implements** and where it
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
| Cross-session recall | ✅ | `session_search` tool + `d-agent sessions recall` (FTS hits summarized by the model) |
| Session rewind/undo | ✅ | `sessions rewind --at N`, `/undo`, `/retry`, `/rewind` in REPL/TUI |
| Context compression | ✅ | summary + protected recent tail, `/compact` |
| Subagents | ✅ | inverted delegate runner, depth limit, no learning in children |
| Prompt-injection scanning | ✅ | project/web content treated as untrusted |
| Approval-gated dangerous tools | ✅ | `never` / `dangerous` / `all`; TUI modal, CLI prompt, headless denial and (opt-in) Telegram blocking approvals (`/approve` / `/deny`) share one `Approver` seam |
| Bounded binary downloads | ✅ | `download_file`: streaming write, content-type, 25 MiB cap, approval, parent directories |

## Interfaces

| Capability | D Agent | Notes |
| --- | --- | --- |
| CLI + one-shot runs | ✅ | `d-agent`, `run`, `chat -p` |
| Interactive REPL | ✅ | slash commands, history, streaming callbacks |
| Full-screen TUI | ✅ | `d-agent tui`, ratatui, command palette, tool/learning stream, mouse scroll, approval modal (five-minute timeout) |
| OpenAI-compatible gateway | ✅ | `/v1/models` (upstream list passthrough), `/v1/chat/completions`, SSE `[DONE]`, sessions incl. transcript + DELETE, `/metrics`, concurrency/rate/token caps |
| Machine-readable output | ✅ | `--json` on `sessions`, `skills`, `cron`, `journey` and `doctor` |
| Gateway authentication | ✅ | bearer token, loopback default, CORS option |
| Background process management | ✅ | `process` tool: start, list, tail output, kill; bounded buffers and 8-process cap |
| Lifecycle hooks | ✅ | shell commands on `session_start`, `turn_end`, `session_end`; JSON payload on stdin |
| Custom slash commands | ✅ | `~/.d-agent/commands/*.md` and project templates with `{{args}}`; project overrides home |
| Session export | ✅ | `sessions export --format md\|json\|html`, versioned JSON document, HTML transcript |
| Session fork | ✅ | `sessions fork <id> --at N` copies a prefix into a child session |
| Library embedding | ✅ | `d_agent` lib with callbacks and provider injection |
| MCP client/server | ✅ | Client: stdio and Streamable HTTP (JSON or SSE) servers as `mcp__*` tools, plus resource tools. Server: `d-agent mcp serve` exposes its own tools over stdio JSON-RPC (`initialize`, `tools/list`, `tools/call`) |
| Multi-platform chat gateway (Telegram/Discord/Slack/etc.) | ⚠️ | Telegram (long-poll and webhook, Markdown→HTML rendering, typing loop, draft/edit streaming with tool progress lines, reactions, topics + `telegram_topic_skills`, sticker cache + vision descriptions, ~40 slash commands with admin tiering, DM pairing + lockout + `channels pairing` admin, `telegram_require_mention`, link-preview control, voice in/out), Discord, Slack, WhatsApp (HMAC), email (IMAP+SMTP), generic webhook; Signal does not |
| Web UI | ⚠️ | minimal self-contained chat page served by the gateway at `/ui` (not a desktop app) |
| Image generation / editing | ⚠️ | `generate_image` tool (OpenAI-compatible `/images/generations`); no editing/inpainting |
| Browser automation | ⚠️ | `browser` tool: legacy dump-dom/screenshot modes plus persistent CDP sessions (navigate/text/screenshot/evaluate/click/type) against local Chromium or `media.browser_cdp_url`; no cloud-browser (Browser Use) backend |
| Voice / STT / TTS | ⚠️ | `transcribe_audio` + `speak_text` tools via the provider's OpenAI-compatible audio endpoints; no live voice-call handling |
| Native mobile/desktop app | ❌ | not implemented |
| Multi-machine sync | ❌ | state is local to a D Agent home/profile |
| Scheduled/cron automations | ✅ | `d-agent cron`: interval, daily, or 5-field cron-expression prompts, `tick` and `daemon` (with `--pidfile` + Ctrl+C clean shutdown), per-job lock with stale-lock recovery, result delivery, and an agent-facing `cron` tool |
| Offline docs search | ✅ | `d-agent docs search <term>` over embedded Markdown |
| Outbound messaging | ✅ | `send_message` tool posts to `telegram:<chat_id>` or a webhook with the channel renderer/chunking |
| Channel discovery | ✅ | `channels directory` writes `channel_directory.json` (chats, threads, session ids, titles) |
| Runtime status | ✅ | `gateway_state.json` (running/stopped, pid, host, port, model) + `hooks.gateway_start` |
| Repo symbol map | ✅ | `symbols` tool + `d-agent symbols`: cached regex definition index (fn/class/struct/…) |
| Session token/cost budgets | ✅ | `limits.max_tokens_per_session`, `max_cost_usd_per_session` + `price_usd_per_mtok` estimates |
| Subagent model routing | ✅ | `agent.delegate_provider` / `agent.delegate_model` route `delegate_task` children |
| Profile portability | ⚠️ | `d-agent bundle export|import` moves config (secrets stripped), memory, skills, personalities and SOUL between machines; sessions stay local (use `sessions export`) |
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
| Native Gemini/Bedrock/Vertex/Mistral SDKs | ⚠️ | native Gemini adapter ships (`kind: "gemini"`, buffered + SSE streaming, tools); Bedrock/Vertex/Mistral still need a compatible gateway in front |
| Token-level streaming from provider | ✅ | OpenAI + Anthropic adapters stream text and tool-call fragments into the CLI; gateway SSE remains transport-level |
| Provider-specific tool schemas | ⚠️ | neutral schema translated to OpenAI/Anthropic/Gemini; retries honor server retry hints, empty answers retry with a doubled budget, streaming falls back to buffered, and exhausted chains keep the surface alive |
| Multimodal image input | ⚠️ | agent-side `vision` tool sends image parts to the provider; messages stored as text, and the HTTP gateway still extracts text parts only |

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
| Docker image / sandbox | ⚠️ | `security.terminal_backend = "docker"` runs each terminal command in a throwaway container with the workspace mounted at `/workspace`; `ssh` backend runs commands on a remote host. No Modal/Daytona/Vercel-style managed sandboxes, no persistent container lifecycle |
| OpenTelemetry / metrics endpoint | ⚠️ | local `/metrics` counters on the gateway; no OTLP export |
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

- Gateway-side token streaming from provider adapters into SSE bodies (transport-level streaming ships; `--live-stream` bridges deltas).
- Discord/Slack/WhatsApp/Signal channel adapters (Telegram + generic webhook ship).
- A CDP/cloud browser backend behind the `browser` tool's sandbox (local Chromium ships).
- Managed terminal backends (Modal/Daytona/Vercel Sandbox) and MCP OAuth.
- Optional scheduled reviews/automations.

Contributions that keep the learning loop honest and the tests offline are welcome.
