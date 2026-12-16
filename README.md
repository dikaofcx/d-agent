<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/brand/d-agent-banner.svg">
  <img src="assets/brand/d-agent-banner-light.svg" alt="D Agent — the agent that grows with you" width="100%">
</picture>

<br>

[![Site](https://img.shields.io/badge/site-dikaofcx.github.io%2Fd--agent-d8ff3e)](https://dikaofcx.github.io/d-agent/)
[![CI](https://github.com/dikaofcx/d-agent/actions/workflows/ci.yml/badge.svg)](https://github.com/dikaofcx/d-agent/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/dikaofcx/d-agent?color=35d6e8&label=release&logo=github)](https://github.com/dikaofcx/d-agent/releases)
[![License: MIT](https://img.shields.io/badge/license-MIT-35d6e8.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-1.88%2B-5b8cff.svg?logo=rust)](https://www.rust-lang.org)
[![Stars](https://img.shields.io/github/stars/dikaofcx/d-agent?style=flat&color=8cf8e8&logo=github)](https://github.com/dikaofcx/d-agent/stargazers)

[![Install](https://img.shields.io/badge/INSTALL-cargo_install-35d6e8?style=for-the-badge&logo=rust)](#install)
[![Quick start](https://img.shields.io/badge/QUICK_START-60_seconds-8cf8e8?style=for-the-badge&logo=terminal)](#quick-start)
[![Docs](https://img.shields.io/badge/DOCS-full_reference-5b8cff?style=for-the-badge&logo=gitbook)](docs/README.md)
[![Parity](https://img.shields.io/badge/PARITY-honest_matrix-9b7bff?style=for-the-badge&logo=hugo)](docs/PARITY.md)

**A self-improving coding agent written in Rust.**
It works on real repositories, remembers what it learns, and turns recurring work into reusable
skills — through a TUI, a REPL, an OpenAI-compatible gateway, or an embeddable library.

<sub>`d-agent` · one binary · no Python · no virtualenv · SQLite bundled</sub>

<sub>Site: **[dikaofcx.github.io/d-agent](https://dikaofcx.github.io/d-agent/)** · Telegram [@dikaacode](https://t.me/dikaacode) · GitHub [@dikaofcx](https://github.com/dikaofcx) and [@obitoGlory](https://github.com/obitoGlory) · solo indie developer, no team, no company</sub>

</div>

---

<details open>
<summary><b>📖 Table of contents</b></summary>

- [Why D Agent](#why-d-agent)
- [See it work](#see-it-work)
- [One engine, four surfaces](#one-engine-four-surfaces)
- [Feature overview](#feature-overview)
- [Install](#install)
- [Quick start](#quick-start)
- [Universal providers](#universal-providers)
- [Terminal UI](#terminal-ui)
- [Automation and reports](#automation-and-reports)
- [HTTP gateway](#http-gateway)
- [How the learning loop works](#how-the-learning-loop-works)
- [The toolbox](#the-toolbox)
- [Safety model](#safety-model)
- [Configuration](#configuration)
- [CLI reference](#cli-reference)
- [Roadmap](#roadmap)
- [Development](#development)
- [Parity with Hermes](#parity-with-hermes)
- [Security](#security)
- [Attribution](#attribution)

</details>

## Why D Agent

| | |
| :--- | :--- |
| 🧠 **It learns on purpose.** | A restricted post-turn reviewer converts corrections and complex work into curated memory and progressive skills. It is not an unbounded chat log. |
| ⚡ **It stays fast.** | The system prompt is frozen for the life of a session, preserving prefix-cache hits. Memory and skill edits reach disk immediately but never mutate the running prompt. |
| 🌐 **It is universal.** | Any OpenAI-compatible or Anthropic-compatible endpoint works: custom auth headers, base URLs, per-provider models and context windows. |
| 🖥️ **It has real surfaces.** | The bare `d-agent` command opens a full-screen TUI; `d-agent chat`, `run` and `gateway` drive the same `Agent` with the same tools, persistence and learning loop. |
| 🦀 **It is one Rust binary.** | No Python runtime, no virtualenv, no framework. SQLite is compiled in. `cargo install` and you are done. |

## See it work

<div align="center">
<img src="assets/brand/terminal-demo.svg" alt="A D Agent terminal session: a prompt, a tool call, 59 passing tests, and the final answer" width="88%">
</div>

Real turn, real tools, real persistence — this is the live loop, not a mockup.

## One engine, four surfaces

<div align="center">
<img src="assets/brand/architecture.svg" alt="TUI, CLI, gateway and library all drive one agent core, which calls tools and a restricted reviewer that writes memory and skills into SQLite" width="100%">
</div>

| Surface | Command | What it is |
| --- | --- | --- |
| **TUI** | `d-agent` (or `d-agent tui`) | Full-screen terminal interface: streaming transcript, tool activity, command palette, approval modal |
| **CLI / REPL** | `d-agent chat` | Line-based interactive session and one-shot prompts |
| **Gateway** | `d-agent gateway` | OpenAI-compatible HTTP + SSE API backed by the same agent loop |
| **Library** | `d_agent` | Embeddable crate with callbacks and injectable providers |

It speaks **OpenAI-compatible** and **native Anthropic Messages** wire formats, so hosted
gateways, self-hosted inference servers and custom endpoints can all drive it. Configuration is
JSON (`dagent.json`) — not a Python file, not a pile of vendor-specific environment variables.

## Feature overview

| Area | Included |
| --- | --- |
| Agent loop | Tool calling, parallel read-only tools, retries, fallback providers, context compression |
| Memory | `MEMORY.md` + `USER.md`, hard character budgets, atomic batches, injection scanning |
| Skills | Progressive disclosure, `SKILL.md`, support files, create/patch/delete, ranking, read-before-write |
| Learning | Correction/complex/skill-use/interval triggers, restricted reviewer, journal and insights |
| Sessions | SQLite persistence, FTS5 search (with LIKE fallback), resume, delete, cross-session recall |
| Tools | Shell, background processes, file read/write/patch, glob/grep, web fetch/search, outbound `send_message`/`send_photo`, browser (CDP + headless), media (vision/image/edit/audio), todos, delegation, memory, skills, sessions |
| Providers | OpenAI-compatible + Anthropic Messages + native Gemini, generic auth styles, headers, env or literal keys |
| Media | `vision`, `generate_image`, `transcribe_audio`, `speak_text` tools against the active provider endpoint |
| Channels | Telegram (long-poll/webhook, Markdown→HTML, typing loop, draft/edit streaming, reactions, topics, stickers, ~40 slash commands, DM pairing), Discord, Slack Socket Mode, WhatsApp (HMAC), email (IMAP+SMTP), generic webhook (`d-agent channels`) |
| Interfaces | TUI, CLI/REPL, OpenAI-compatible HTTP/SSE gateway (+ browser UI at `/ui`), messaging channels, embeddable library |
| Safety | Dangerous-command approval, reviewer whitelist, secret redaction, `.env` without overwrites |
| MCP | Client for stdio and Streamable HTTP servers (`mcp__<server>__<tool>` tools) and `d-agent mcp serve` exposing D Agent's own tools over stdio |
| Automation | `d-agent cron`: interval or daily prompts, `tick` for system cron, `daemon` for a resident scheduler |
| Streaming | Token-level deltas from OpenAI-compatible, Anthropic and Gemini adapters, with automatic buffered fallback and per-call stall limits |
| Reporting | `d-agent report`: one self-contained HTML dashboard of usage, skills, sessions and learning |
| Ops | `doctor`, structured project context, profiles, JSON config, CI, integration tests |

## Install

No toolchain is needed once a release binary exists. Building from source requires **Rust 1.88+**
and a C compiler (SQLite is compiled in); no system SQLite or `pkg-config` required.

<details open>
<summary><b>Install from source</b></summary>

```bash
git clone https://github.com/dikaofcx/d-agent.git
cd d-agent
cargo install --path . --locked      # or: ./install.sh
d-agent doctor
```

</details>

<details>
<summary><b>Install a release binary (Linux, macOS)</b></summary>

Releases are cut from version tags; the `latest` URL works once a tag is published.

```bash
curl -fsSL https://raw.githubusercontent.com/dikaofcx/d-agent/main/install.sh | bash
d-agent doctor
```

The installer detects the platform, downloads the latest release, verifies it against the
published `SHA256SUMS`, and puts the binary in `~/.local/bin`. Pin a version with
`D_AGENT_VERSION=v0.19.0`; change the destination with `D_AGENT_INSTALL_DIR=~/.cargo/bin`.
From a checkout it builds the current source with cargo instead.

A container image is published alongside the binaries (linux/amd64):

```bash
docker run --rm -p 8642:8642 -v d-agent-home:/root/.d-agent \
  ghcr.io/dikaofcx/d-agent:latest gateway --host 0.0.0.0
```

</details>

<details>
<summary><b>Windows</b></summary>

Download `d-agent-x86_64-pc-windows-msvc.tar.gz` from the
[releases page](https://github.com/dikaofcx/d-agent/releases), check it against `SHA256SUMS`,
and extract `d-agent.exe` somewhere on your `PATH`.

```powershell
curl.exe -fLO https://github.com/dikaofcx/d-agent/releases/latest/download/d-agent-x86_64-pc-windows-msvc.tar.gz
tar -xzf d-agent-x86_64-pc-windows-msvc.tar.gz
```

</details>

<details>
<summary><b>Build notes</b></summary>

The binary is named `d-agent`. Release builds use thin LTO, one codegen unit and stripped
symbols. To hack on it:

```bash
cargo run -- doctor      # dev build
cargo build --release    # optimized build in target/release/d-agent
```

</details>

## Quick start

```bash
# Uses the detected provider from the environment, or the built-in defaults.
export OPENAI_API_KEY=sk-...   # or ANTHROPIC_API_KEY, OPENROUTER_API_KEY, DEEPSEEK_API_KEY

d-agent                        # full-screen TUI (interactive terminal)
d-agent chat                   # line-based REPL
d-agent run "explain this repository"
d-agent chat -p "fix the failing test"
d-agent chat -c                # continue the latest session
```

Credentials can also live in `~/.d-agent/.env`:

```dotenv
OPENAI_API_KEY=sk-...
# ANTHROPIC_API_KEY=...
# OPENROUTER_API_KEY=...
```

Existing environment variables are never overwritten by `.env` values. On first run D Agent
creates `~/.d-agent/dagent.json`, `state.db`, memory files and eight bundled skills. A legacy
`config.toml` is read once and migrated to JSON; the old file is left untouched.

## Universal providers

D Agent does not assume OpenAI. A provider is a name plus a wire format, URL, auth style and
optional headers:

```bash
# OpenAI-compatible gateway with bearer auth
d-agent provider add work \
  --kind openai \
  --base-url https://llm.example.com/v1 \
  --model qwen3-coder \
  --api-key-env WORK_API_KEY \
  --set-default

# Native Anthropic Messages endpoint with an x-api-key header
d-agent provider add claude-proxy \
  --kind anthropic \
  --base-url https://anthropic.example.com \
  --model claude-sonnet-4-5 \
  --auth x-api-key \
  --api-key-env CLAUDE_PROXY_KEY

# Keyless local server
d-agent provider add local \
  --kind openai \
  --base-url http://127.0.0.1:1234/v1 \
  --model local-model \
  --auth none \
  --set-default

d-agent provider list
d-agent provider test work
```

One-off runs can define an endpoint without touching the config file:

```bash
export GATEWAY_KEY=...   # never pass secrets on the command line in shared shells
d-agent \
  --provider my-gateway \
  --provider-kind openai \
  --endpoint https://llm.example.com/v1 \
  --api-key-env GATEWAY_KEY \
  --model qwen3-coder \
  --window 128000 \
  --extra-header "X-Organization: research" \
  run "summarize this crate"
```

The universal flags are `--endpoint`, `--provider-kind`, `--auth-style`, `--api-key`,
`--key-env`, `--window` and `--extra-header`. A runtime `--api-key` is held in memory only and
is never serialized. Credential resolution order:

1. `--api-key` / `D_AGENT_API_KEY` (runtime only)
2. the provider's literal `api_key` in `dagent.json`
3. the provider's `api_key_env`
4. `<PROVIDER>_API_KEY`
5. the kind default (`OPENAI_API_KEY` or `ANTHROPIC_API_KEY`)

Auth styles: `auto` (bearer for OpenAI, `x-api-key` for Anthropic), `bearer`, `x-api-key`,
`api-key`, `none`. User-supplied headers are applied last and win. Built-in presets include
OpenAI, OpenRouter, Anthropic, DeepSeek, Nous, Ollama and LM Studio. Full matrix and
troubleshooting: [docs/PROVIDERS.md](docs/PROVIDERS.md).

## Terminal UI

The bare `d-agent` command (or `d-agent tui`) opens a full-screen `ratatui` interface over the
real agent loop. It streams assistant text, reasoning (if shown), tool starts/results and
learning notices into a scrollable transcript, with a multiline editor, history, slash-command
completion and mouse scrolling.

```text
┌ D Agent ───────────────────────────────────────────────────────────┐
│ D AGENT  local/qwen3-coder        ses_…  ~/src/project       ready │
├ Conversation ──────────────────────────────────────────────────────┤
│ you › add a health endpoint and a test for it                       │
│   → terminal {"command": "cargo test"}                             │
│   ✓ terminal: test result: ok. 59 passed                            │
│ agent › Added /health, wired the router, and covered it with …      │
├ Message (Enter send · Shift+Enter newline · Tab complete) ──────────┤
│ ›                                                                   │
├─────────────────────────────────────────────────────────────────────┤
│ Enter send · Shift+Enter newline · / commands · Ctrl+C quit         │
└─────────────────────────────────────────────────────────────────────┘
```

| Key | Action |
| --- | --- |
| `Enter` | send |
| `Shift+Enter` / `Alt+Enter` | newline |
| `Tab` | complete the selected slash command |
| `↑` / `↓` | history, or command-palette selection |
| `PgUp` / `PgDn`, mouse wheel | scroll transcript |
| `Ctrl+C` | cancel the running turn; quit when idle |
| `Ctrl+D` | cancel the running turn; quit when idle |

Slash commands: `/help`, `/new`, `/session <id>`, `/resume`, `/history`, `/model [provider/model]`,
`/persona`, `/memory`, `/skills`, `/skill <name>`, `/learn <topic>`, `/refine`, `/compact`,
`/journey`, `/insights [days]`, `/usage`, `/title`, `/save`, `/branch`, `/snapshot`, `/profile`,
`/agents`, `/bg <prompt>`, `/rewind`, `/undo`, `/retry`, `/tools`, `/commands`, `/status`,
`/restart`, `/exit`. Prefix a line with `!` to run a shell command directly. `/restart` starts a
fresh session; the process itself is restarted by your supervisor (systemd/launchd/container).

A one-line status bar above the editor shows the model, estimated context use against the
window (green/yellow/orange/red), cumulative session tokens, the estimated cost when
`limits.price_usd_per_mtok` is set, elapsed time, and a `YOLO` badge when approvals are off.

## Messaging channels

`d-agent channels telegram` runs the same agent loop from Telegram: long polling by default, or
webhook mode when `channels.telegram_webhook_url` and its secret env are set. Replies are
rendered from Markdown to Telegram HTML automatically (`parse_mode` auto/html/markdown/none),
a typing indicator refreshes while a turn runs, and streaming (`auto`/`draft`/`edit`) can show
draft text plus tool-progress lines before the final message. Each chat (and forum topic) gets
its own durable session.

```bash
export TELEGRAM_BOT_TOKEN=...            # from @BotFather
d-agent channels telegram
```

Group chats can require an @mention (`channels.telegram_require_mention`), admins can gate
slash commands (`telegram_admin_users`, `telegram_user_commands`), and unauthorized DMs can
pair with a code that an admin approves (`channels.telegram_pairing` then
`d-agent channels pairing approve <code>`). With `channels.telegram_approvals` enabled, a
dangerous tool blocks the turn and asks the chat with Approve/Deny buttons or `/approve` /
`/deny` (auto-deny after `telegram_approval_timeout_secs`); button presses are handled through
Telegram callback queries. `/goal <text>` sets a standing goal that is injected into every turn
in that chat (`/goal clear` resets it). `/model` and `/persona` without arguments open an inline
button picker in the chat; choosing one applies the override to that chat and starts a fresh
session. Admins also get `/ban`, `/unban`, `/banned`,
`/global_reset`, `/admin`, plus `/stats` as an alias of `/usage`. `d-agent channels directory`
writes `channel_directory.json` with known chats and session ids. Static stickers are described
once by the vision model and cached, so later sightings cost nothing.

Other channels: `discord`, `slack`, `whatsapp`, `email`, `webhook`; `d-agent channels status`
shows which credential env vars are present.

Approval-required commands open a modal in the TUI: `y` approves, `n` denies, and an unanswered
request is denied after five minutes. Start with `--yolo` in a trusted workspace to skip prompts.
The TUI refuses to start when stdin/stdout are not a terminal, so piped automation should use
`d-agent run` or the gateway. Details: [docs/TUI.md](docs/TUI.md).

## Extending the harness

### Lifecycle hooks

Shell commands can run at `session_start`, `turn_end` and `session_end`. Each hook receives a
JSON payload on stdin (`event`, `session_id`, `provider`, `model`, `timestamp`) and runs with the
configured timeout. Hooks are fire-and-observe: a failing or slow hook is reported on stderr but
never aborts the turn.

```bash
d-agent config set hooks.turn_end '["~/.d-agent/hooks/notify.sh"]'
d-agent config set hooks.timeout_secs 10
```

```json
"hooks": {
  "enabled": true,
  "session_start": [],
  "turn_end": ["~/.d-agent/hooks/notify.sh"],
  "session_end": [],
  "timeout_secs": 10
}
```

### Custom slash commands

Markdown templates in `~/.d-agent/commands/*.md` and `<project>/.d-agent/commands/*.md` become
slash commands. A project command overrides a user command with the same name. Optional
frontmatter supplies the description; `{{args}}` is replaced with the text after the command.

```markdown
---
description: review the current diff
---
Review this diff for correctness and regressions. Focus on: {{args}}
```

```bash
d-agent run "/review the auth module"   # expands the template before sending
```

Inside the TUI, `/commands` lists every discovered command and `/<name>` runs it.

### Session export

```bash
d-agent sessions export <session-id> --format md
d-agent sessions export <session-id> --format trajectory   # JSONL training trajectory
d-agent run "summarize the diff" --stream                   # tokens to stdout as they arrive
d-agent setup --provider openrouter --model meta/muse-ember-1.1:free --key-env OPENROUTER_API_KEY --test
d-agent channels webhook --port 8643    # POST /webhook {chat_id,text} -> {text}
TELEGRAM_BOT_TOKEN=... d-agent channels telegram
d-agent sessions export <session-id> --format json --out session.json
d-agent sessions export <session-id> --format html --out session.html
d-agent sessions fork <session-id> --at 12 --title "try another model"
d-agent sessions gc --days 30 --keep 5 --dry-run
```

`fork` copies the first `--at` messages into a child session (`parent_id`, platform
`fork`); resume it with `--session <child-id>` to continue from the same point.

The Markdown export preserves messages, tool calls, reasoning and token usage; the JSON export is
the versioned `d-agent.session.v1` document consumed by scripts.

## Automation and reports

Scheduled prompts and a shareable dashboard turn the harness into something that
keeps working when you are not typing.

```bash
d-agent cron add nightly --prompt "run the tests and summarize failures" --at 02:30
d-agent cron list
d-agent cron tick      # run what is due (crontab-friendly)
d-agent cron daemon    # or keep a scheduler alive
d-agent report --out report.html
```

A cron run is a normal agent turn — same tools, same session store, same learning
review — and its outcome is journaled, so `d-agent journey` shows unattended work
next to interactive work. The report is one self-contained HTML file: usage
totals, skill reliability, recent sessions and the learning journal.

For machines, `d-agent run --jsonl "..."` streams typed events (`run.start`,
`turn.start`/`turn.end`, `tool.start`/`tool.output`/`tool.end`, `approval.denied`,
`status`, `learning`, `error`, `run.cancelled`, `run.end`) as one JSON object per
line, with a 1-based `seq` on every line and a `call_id` linking every event of
one tool call. Exit codes: `0` finished, `1` failed, `2` bad usage,
`3` approvals denied, `130` SIGINT, `143` SIGTERM. The repository also ships a
composite GitHub Action around it. Both machine outputs have a published JSON
Schema at immutable versioned URLs:
[docs/schema/1/headless-events.schema.json](docs/schema/1/headless-events.schema.json)
for the JSONL stream and [docs/schema/1/run-json.schema.json](docs/schema/1/run-json.schema.json)
for the `run --json` result. Field list and action inputs:
[docs/HEADLESS.md](docs/HEADLESS.md).

Assistant text also streams: OpenAI-compatible and Anthropic adapters emit text
and tool-call fragments as they arrive, and fall back to a buffered request when
an endpoint rejects `stream`. Details: [docs/AUTOMATION.md](docs/AUTOMATION.md).

## HTTP gateway

`d-agent gateway` exposes the same agent as an OpenAI-compatible API:

```bash
export D_AGENT_GATEWAY_TOKEN=...   # bearer token for /v1 routes
d-agent --provider local gateway --port 8642

curl http://127.0.0.1:8642/health
curl -H "Authorization: Bearer $D_AGENT_GATEWAY_TOKEN" \
     http://127.0.0.1:8642/v1/models

curl -H "Authorization: Bearer $D_AGENT_GATEWAY_TOKEN" \
     -H "Content-Type: application/json" \
     -d '{"model":"local-model","messages":[{"role":"user","content":"hello"}]}' \
     http://127.0.0.1:8642/v1/chat/completions
```

| Method | Path | Purpose |
| --- | --- | --- |
| `GET` | `/health` | status, version, configured model/provider, session count |
| `GET` | `/v1/models` | the configured model in OpenAI list format |
| `POST` | `/v1/chat/completions` | non-streaming or SSE streaming chat |
| `GET` | `/v1/sessions` | recent durable sessions |
| `GET` | `/v1/sessions/{id}` | one session and its message count |

Responses include `x-session-id` and `d_agent_session_id`. Send `x-session-id` on the next
request to append to that session; otherwise the gateway treats the request as stateless and
folds the full supplied conversation into the prompt. `stream: true` emits OpenAI-style
`chat.completion.chunk` events followed by `[DONE]`. Streaming is transport-level: the provider
produces a complete answer before the SSE events are written.

Security defaults: binds `127.0.0.1`, `/v1/*` requires a bearer token when one is configured,
`/health` is unauthenticated for probes, `--cors` is opt-in and permissive. The gateway serves
one configured provider/model; a request for another model is rejected with a clear error.
Details: [docs/GATEWAY.md](docs/GATEWAY.md).

## How the learning loop works

<div align="center">
<img src="assets/brand/learning-loop.svg" alt="Turn → signals → restricted review → memory + skills → next session" width="88%">
</div>

1. **The turn runs normally.** The model receives the frozen system prompt, curated memory, the
   skills index and the message history.
2. **Signals are classified.** The harness checks correction language, tool-heavy turns, skill
   use and the interval since the last review.
3. **A restricted reviewer is forked.** It receives a transcript and only `memory`,
   `skills_list`, `skill_view`, `skill_manage`, `read_file` and `search_files`. It never talks
   to the user and never mutates the live prompt.
4. **The reviewer writes durable lessons.** Facts go to one memory store; procedures go to the
   loaded skill, an existing umbrella, a support file or a new class-level skill. It is
   instructed to avoid duplicate rules, incident narratives and unverified guesses.
5. **Changes are journaled.** Every memory/skill mutation and review outcome becomes an event
   shown by `d-agent journey` and aggregated by `d-agent insights`.
6. **The next session sees the result.** The live prompt stays frozen; a new session reloads
   memory, the skills index and updated procedures.

Manual overrides: `/refine` forces a review, `d-agent refine` does it from a shell, and
`/learn <topic>` runs a skill-authoring turn grounded in the workspace.

### Memory versus skills

| Store | Size | Loaded | Belongs there |
| --- | --- | --- | --- |
| `USER.md` | 1,375 chars | every session | who the user is, communication/work preferences |
| `MEMORY.md` | 2,200 chars | every session | durable environment/project facts, standing conventions |
| Skills | on demand | when relevant | procedures, pitfalls, verification steps, references |

One fact lives in exactly one place. Task procedures do not go to memory; they go to a skill.

## The toolbox

| Toolset | Tools |
| --- | --- |
| `files` | `read_file`, `write_file`, `patch_file`, `list_dir`, `search_files` (glob + grep) |
| `utility` | `system_info` (OS, arch, shell, Termux, CPU count, paths) |
| `git` | `git_status`, `git_diff` (read-only, capped, no shell or pager) |
| `terminal` | `terminal` with timeout, output truncation and dangerous-command approval |
| `web` | `web_fetch`, `web_search` with injection scanning, `download_file` for bounded binaries |
| `tasks` | `todo_write` persistent task list |
| `delegate` | `delegate` subagent with its own session and toolset |
| `memory` | `memory_show/add/remove` on either store |
| `skills` | `skills_list`, `skill_view`, `skill_manage` with read-before-write discipline |
| `sessions` | `sessions_search`, `session_recall` cross-session full-text lookup |

Project context is discovered from `.d-agent.md` / `D_AGENT.md`, `AGENTS.md`, `CLAUDE.md`,
`.cursorrules` and `.cursor/rules/*.mdc`; only one is loaded per session. Content from those
files and from the web is treated as untrusted data and scanned for obvious prompt injection.

## Safety model

- Dangerous shell commands (`rm -rf`, `sudo`, disk writes, credential access, …) require
  approval by default. `--yolo` or `security.approval_mode = "never"` disables the gate for a run.
- The learning reviewer is autonomous but cannot run shell, web, session or delegation tools.
- File writes are gated under `approval_mode = "all"`; memory/skill writes have their own flags.
- Secrets are redacted from `config show`; runtime API keys are `#[serde(skip)]` and never saved.
- Logs redact secret-like values by default. The gateway binds loopback; set a token before
  exposing it beyond localhost. Reports: [SECURITY.md](SECURITY.md).

## Configuration

`~/.d-agent/dagent.json` is the canonical file. `d-agent config show` prints the effective
configuration with runtime keys and secret-like headers redacted.

<details>
<summary><b>Full default config</b></summary>

```json
{
  "agent": {
    "name": "D Agent",
    "provider": "openai",
    "model": "gpt-5.2",
    "max_turns": 120,
    "max_tokens": 4096,
    "temperature": 0.3,
    "context_window": 128000,
    "compress_at": 0.75,
    "protect_last_n": 12
  },
  "providers": {
    "openai": {
      "kind": "openai",
      "base_url": "https://api.openai.com/v1",
      "model": "gpt-4o-mini",
      "auth": "auto",
      "api_key_env": "OPENAI_API_KEY",
      "context_window": 128000,
      "headers": {}
    }
  },
  "memory": {
    "memory_enabled": true,
    "user_profile_enabled": true,
    "memory_char_limit": 2200,
    "user_char_limit": 1375,
    "write_approval": false
  },
  "skills": {
    "enabled": true,
    "write_approval": false,
    "project_discovery": true,
    "index_desc_limit": 60,
    "auto_seed": true,
    "guard_agent_created": true
  },
  "learning": {
    "enabled": true,
    "nudge_interval": 6,
    "min_tool_calls": 3,
    "min_turns_between_reviews": 2,
    "max_reviews_per_session": 8,
    "review_on_correction": true,
    "review_on_complex": true,
    "review_on_skill_use": true,
    "max_review_turns": 10,
    "transcript_chars": 50000
  },
  "security": {
    "approval_mode": "dangerous",
    "terminal_timeout_secs": 120,
    "max_tool_output_chars": 30000,
    "web_timeout_secs": 30,
    "redact_secrets_in_logs": true
  },
  "ui": {
    "color": true,
    "show_reasoning": false,
    "show_tool_args": true,
    "show_learning": true,
    "history_size": 500
  }
}
```

</details>

Useful knobs:

- **`agent.context_window`** is a ceiling. The effective window is the active provider's
  `context_window`, capped by this value (floor 8,000).
- **`agent.fallbacks`** is an array of `{ "provider": "...", "model": "..." }`; failures retry
  and fall back.
- **`agent.toolsets`** empty means every toolset; otherwise load only the listed toolsets.
- **`agent.disabled_tools`** removes individual tools by name.
- **`learning.review_provider` / `review_model`** points reviews at a cheaper model; both are
  required together.
- **`security.approval_mode`** is `never`, `dangerous` or `all`.
- **`skills.create_dir`**, **`skills.external_dirs`** control skill locations.
- **`ui.show_reasoning`** enables reasoning text in the CLI/TUI when the provider returns it.

Environment overrides: `D_AGENT_HOME`, `D_AGENT_PROFILE`, `D_AGENT_PROVIDER`, `D_AGENT_MODEL`,
`D_AGENT_BASE_URL`, `D_AGENT_API_KEY`, `D_AGENT_API_KEY_ENV`, `D_AGENT_PROVIDER_KIND`,
`D_AGENT_AUTH`, `D_AGENT_CONTEXT_WINDOW`, `D_AGENT_MAX_TURNS`, `D_AGENT_LEARNING`,
`D_AGENT_APPROVAL`, `NO_COLOR`. The gateway token is `D_AGENT_GATEWAY_TOKEN` by default.

Profiles isolate everything under `$D_AGENT_HOME/profiles/<name>`:

```bash
d-agent --profile work
```

Complete reference and migration notes: [docs/CONFIG.md](docs/CONFIG.md).

## CLI reference

```
d-agent [OPTIONS] [COMMAND]

Commands:
  (none)     full-screen TUI (default on a terminal)
  chat       line-based REPL, or one-shot with -p
  run        send one prompt, print the answer, exit (--json result, --jsonl stream, --stream tokens)
  sessions   list | show | search | recall | rewind | export | export-all | delete | fork
  memory     show | add | search | remove | consolidate | path
  skills     list | view | search | path | archive | install (URL or local file/dir)
  config     show | get | set | path
  provider   list | add | remove | test
  gateway    OpenAI-compatible HTTP/SSE server (+ /ui browser chat)
  channels   telegram | discord | slack (Socket Mode) | webhook | pairing
  docs       search | list (bundled documentation, embedded, offline)
  bundle     export | import (portable profile archive, secrets stripped)
  claw       older spelling of import-agent (`claw migrate <source>`)
  symbols    cached definition index for a source tree (fn/class/struct/…)
  personality list | show | set | unset (per-profile PERSONALITY.md files)
  setup      persist provider/model/endpoint (flags or terminal prompts)
  import-agent openclaw|claude-code|codex|cursor (dry-run default, --apply writes)
  update     check the latest GitHub release (--apply runs the installer)
  tui        full-screen terminal interface
  model      show or set provider/model
  cron       list | add | remove | enable | disable | run | tick | daemon
  report     self-contained HTML usage and learning dashboard
  insights   cumulative learning and usage statistics (--json for scripts)
  journey    chronological learning journal
  doctor     configuration, database, credentials, skills, writability
  tools      list tools and toolsets
  learn      author or improve a class-level skill
  refine     force a learning review on a session
  version    print version
```

<details>
<summary><b>Shell examples</b></summary>

```bash
d-agent sessions search "migration"
d-agent sessions show <session-id>
d-agent sessions export <session-id> --format md
d-agent sessions fork <session-id> --at 12
d-agent sessions gc --days 30 --keep 5   # prune old transcripts
d-agent completion bash > ~/.d-agent-completion.bash
d-agent memory add "This repo uses pnpm, not npm"
d-agent memory add --user "User prefers terse answers"
d-agent memory consolidate            # dry run: duplicates, near-duplicates, budget
d-agent memory consolidate --apply    # remove exact duplicates only
d-agent sessions list --json          # scripts never parse tables
d-agent skills view systematic-debugging
d-agent config get providers.openai.base_url
d-agent config set learning.nudge_interval 4
d-agent config set security.approval_mode '"never"'
d-agent model openrouter/anthropic/claude-sonnet-4.5
d-agent learn "how to release this crate"
d-agent refine --session <session-id>
d-agent run "summarize the diff" --json
d-agent run "summarize the diff" --jsonl > events.jsonl
d-agent doctor --network   # also sends one tiny paid completion
```

`config set` accepts JSON scalars, arrays and objects. Strings need JSON quoting:
`'"never"'`, `'["files","terminal","web"]'`.

</details>

<details>
<summary><b>REPL commands</b></summary>

| Command | Purpose |
| --- | --- |
| `/help` | show commands |
| `/new` | start a fresh session with current config |
| `/session <id>` | resume a session |
| `/sessions` | list recent sessions |
| `/status` | session, model, token and learning stats |
| `/model [ref]` | show or change provider/model |
| `/personality [name|none]` | show, select or clear a personality |
| `/memory [show\|add\|remove]` | inspect or edit either memory store |
| `/skills`, `/skill <name>`, `/<skill-name>` | list skills or load one into the live context |
| `/learn <topic>` | author/update a skill |
| `/refine` | force a learning review now |
| `/compact` | summarize older context now |
| `/journey [n]`, `/insights` | learning history and statistics |
| `/tools` | available tools |
| `/exit` | quit |

</details>

## Roadmap

Honest status. Shipped: lifecycle hooks, custom slash commands, session export
([Extending the harness](#extending-the-harness)), scheduled prompts, the HTML
report and provider-level streaming ([Automation and reports](#automation-and-reports)).

| Item | Status |
| --- | --- |
| Scheduled prompts (`d-agent cron`) | shipped |
| Usage dashboard (`d-agent report`) | shipped |
| Token-level streaming from providers | shipped for CLI/TUI; `gateway --live-stream` forwards deltas as SSE |
| Session fork at a message cutoff | shipped — `sessions fork <id> --at N` |
| MCP client (stdio + HTTP servers as tools, resources) | shipped — [docs/MCP.md](docs/MCP.md) |
| `--json` for `sessions`, `skills`, `cron`, `journey`, `doctor` | shipped |
| Memory consolidation planner (`memory consolidate`) | shipped — dry run by default |
| Review on repeated tool errors | shipped — `learning.min_tool_errors` |
| Gateway concurrency cap and `/metrics` | shipped — [docs/GATEWAY.md](docs/GATEWAY.md) |
| Multi-platform chat gateways (Telegram/Discord/Slack/WhatsApp/email + generic webhook) | shipped — `d-agent channels` |
| Web UI (gateway `/ui`), browser automation (headless + CDP), voice/image media tools | shipped |
| Terminal backends for Docker/SSH, profile bundles for moving machines | shipped |
| Signal channel, live multi-machine sync, native mobile/desktop apps | not implemented |

## Development

```bash
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test --all
cargo build --release --locked
```

The offline suite injects a scripted provider and runs a local mock OpenAI server, so it needs
no API keys and no network. It covers the agent loop, tool round trips, frozen prompts, the
full learning review, JSON config/migration, universal provider headers, the TUI editor state,
the gateway over real HTTP with auth, SSE, sessions and per-session serialization, plus CLI
integration. Matrix and optional live checks: [docs/TESTING.md](docs/TESTING.md).

Contributions: read [CONTRIBUTING.md](CONTRIBUTING.md).

## Parity with Hermes

The learning-loop design, prompt structure and progressive-skill model are inspired by
[NousResearch/hermes-agent](https://github.com/NousResearch/hermes-agent). D Agent is an
independent Rust implementation, not a fork or a wrapper. Core parity includes curated memory,
progressive skills, skill self-improvement, post-turn review, session search, cross-session
recall, a full TUI, a gateway, subagents, compression, approvals, universal providers and JSON
config.

Known deltas — image generation, browser automation, multi-machine sync and voice — are
documented in [docs/PARITY.md](docs/PARITY.md). D Agent does not claim 100% parity; it claims a
working, tested agent harness with the important learning loop intact.

## Security

D Agent runs model-generated commands and edits files. Treat it as a capable local developer
tool, not a sandbox: dangerous actions are gated, secrets are redacted, and the reviewer is
restricted — but there is no container isolation. Hardening guidance and responsible disclosure:
[SECURITY.md](SECURITY.md).

## Attribution

The learning-loop design and parts of the review prompt language are adapted from
[NousResearch/hermes-agent](https://github.com/NousResearch/hermes-agent), which is MIT
licensed. The Rust implementation, tool layer, storage schema, prompts, TUI and gateway are
independently written. See [NOTICE](NOTICE) and [THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md).

D Agent itself is released under the MIT license.

---

<div align="center">
<img src="assets/brand/footer-wave.svg" alt="D Agent footer waves" width="100%">
<br>
<sub><b>D AGENT</b> — the agent that grows with you ·
<a href="#">back to top</a> ·
<a href="https://github.com/dikaofcx/d-agent/issues">issues</a> ·
<a href="https://github.com/dikaofcx/d-agent/releases">releases</a></sub>
</div>
