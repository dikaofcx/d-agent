<div align="center">

<img src="assets/brand/d-agent-banner.svg" alt="D Agent — the agent that grows with you" width="100%">

**A self-improving coding agent written in Rust.**  
Works on real repositories, remembers what it learns, and turns recurring work into reusable skills.

[![CI](https://github.com/dikaofcx/d-agent/actions/workflows/ci.yml/badge.svg)](https://github.com/dikaofcx/d-agent/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-35d6e8.svg)](LICENSE)
[![Rust 1.85+](https://img.shields.io/badge/rust-1.85%2B-5b8cff.svg)](https://www.rust-lang.org)

[Quick start](#quick-start) · [Providers](#universal-providers) · [TUI](#terminal-ui) · [Gateway](#http-gateway) · [Learning loop](#how-the-learning-loop-works) · [Configuration](#configuration) · [Parity](docs/PARITY.md)

</div>

---

D Agent is a single binary with four surfaces over one agent engine:

| Surface | Command | What it is |
| --- | --- | --- |
| **CLI / REPL** | `d-agent` | Scriptable one-shot runs and a full interactive session |
| **TUI** | `d-agent tui` | Full-screen terminal interface with transcript, tool activity and command palette |
| **Gateway** | `d-agent gateway` | OpenAI-compatible HTTP + SSE API backed by the same agent loop |
| **Library** | `d_agent` | Embeddable agent with callbacks and injectable providers |

It speaks **OpenAI-compatible** and **native Anthropic Messages** wire formats, so hosted gateways,
self-hosted inference servers and custom endpoints can all drive it. Configuration is JSON
(`dagent.json`) — not a Python file, not a pile of vendor-specific environment variables.

## Why another agent harness?

- **It learns on purpose.** A restricted post-turn reviewer converts corrections and complex work
  into curated memory and progressive skills. It is not an unbounded chat log.
- **It stays fast.** The system prompt is frozen for the life of a session, preserving prefix-cache
  hits. Memory and skill edits reach disk immediately but never mutate the running prompt.
- **It is universal.** Any OpenAI-compatible endpoint or Anthropic-compatible endpoint works:
  custom auth headers, custom base URLs, extra headers, per-provider models and context windows.
- **It has real surfaces.** The CLI, TUI and HTTP gateway all drive the same `Agent`, with the same
  tools, persistence and learning loop. Approval policy is shared too; the gateway fails closed when
  an action requires an interactive approval.
- **It is one Rust binary.** No Python runtime, no virtualenv, no framework. SQLite is bundled.

## Feature overview

| Area | Included |
| --- | --- |
| Agent loop | Tool calling, parallel read-only tools, retries, fallback providers, context compression |
| Memory | `MEMORY.md` + `USER.md`, hard character budgets, atomic batches, injection scanning |
| Skills | Progressive disclosure, `SKILL.md`, support files, create/patch/delete, ranking, read-before-write |
| Learning | Correction/complex/skill-use/interval triggers, restricted reviewer, journal and insights |
| Sessions | SQLite persistence, FTS5 search (with LIKE fallback), resume, delete, cross-session recall |
| Tools | Shell, file read/write/patch, glob/grep, web fetch/search, todos, delegation, memory, skills, sessions |
| Providers | OpenAI-compatible + Anthropic Messages, generic auth styles, headers, env or literal keys |
| Interfaces | CLI/REPL, full-screen TUI, OpenAI-compatible HTTP/SSE gateway, embeddable library |
| Safety | Dangerous-command approval, reviewer whitelist, secret redaction, `.env` without overwrites |
| Ops | `doctor`, structured project context, profiles, JSON config, CI, integration tests |

## Install

Requirements: **Rust 1.85+** and a C compiler (SQLite is compiled in). No system SQLite or
`pkg-config` is required.

```bash
git clone https://github.com/dikaofcx/d-agent.git
cd d-agent
cargo install --path . --locked
d-agent doctor
```

Or run the installer:

```bash
./install.sh
```

The binary is named `d-agent`. Release builds use thin LTO, one codegen unit and stripped symbols.

## Quick start

```bash
# Uses the detected provider from the environment, or the built-in defaults.
export OPENAI_API_KEY=sk-...        # or ANTHROPIC_API_KEY, OPENROUTER_API_KEY, DEEPSEEK_API_KEY
d-agent                             # interactive REPL
d-agent tui                         # full-screen terminal UI

d-agent run "explain this repository"
d-agent chat -p "fix the failing test"
d-agent chat -c                     # continue the latest session
```

Credentials can also live in `~/.d-agent/.env`:

```dotenv
OPENAI_API_KEY=sk-...
# ANTHROPIC_API_KEY=...
# OPENROUTER_API_KEY=...
```

Existing environment variables are never overwritten by `.env` values. On first run D Agent creates
`~/.d-agent/dagent.json`, `state.db`, memory files and six bundled skills. A legacy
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
`--key-env`, `--window` and `--extra-header`. A runtime `--api-key` is held in memory only and is
never serialized. Credential resolution order is:

1. `--api-key` / `D_AGENT_API_KEY` (runtime only)
2. the provider's literal `api_key` in `dagent.json`
3. the provider's `api_key_env`
4. `<PROVIDER>_API_KEY`
5. the kind default (`OPENAI_API_KEY` or `ANTHROPIC_API_KEY`)

Auth styles are `auto` (bearer for OpenAI, `x-api-key` for Anthropic), `bearer`, `x-api-key`,
`api-key` and `none`. User-supplied headers are applied last and win. Built-in provider presets
include OpenAI, OpenRouter, Anthropic, DeepSeek, Nous, Ollama and LM Studio. See
[docs/PROVIDERS.md](docs/PROVIDERS.md) for the full matrix and troubleshooting.

## Terminal UI

`d-agent tui` is a full-screen `ratatui` interface over the real agent loop. It streams assistant
text, reasoning (if shown), tool starts/results and learning notices into a scrollable transcript,
with a multiline editor, history, slash-command completion and mouse scrolling.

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
| `Ctrl+C` | quit when idle; waits for the current turn |
| `Ctrl+D` | quit |

Slash commands: `/help`, `/new`, `/session <id>`, `/model [provider/model]`, `/memory`,
`/skills`, `/skill <name>`, `/learn <topic>`, `/refine`, `/compact`, `/journey`, `/insights`,
`/tools`, `/status`, `/exit`.

Approval-required commands are **denied** in the TUI by default. Use the CLI when you need an
interactive approval, or start the TUI with `--yolo` in a trusted workspace. The TUI refuses to
start when stdin/stdout are not a terminal, so piped automation should use `d-agent run` or the
gateway. See [docs/TUI.md](docs/TUI.md).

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

Routes:

| Method | Path | Purpose |
| --- | --- | --- |
| `GET` | `/health` | status, version, configured model/provider, session count |
| `GET` | `/v1/models` | the configured model in OpenAI list format |
| `POST` | `/v1/chat/completions` | non-streaming or SSE streaming chat |
| `GET` | `/v1/sessions` | recent durable sessions |
| `GET` | `/v1/sessions/{id}` | one session and its message count |

Responses include `x-session-id` and `d_agent_session_id`. Send `x-session-id` on the next request to
append to that session; otherwise the gateway treats the request as stateless and folds the full
supplied conversation into the prompt. `stream: true` emits OpenAI-style `chat.completion.chunk`
events followed by `[DONE]`. The provider layer currently produces a complete answer before the SSE
events are written, so streaming is transport-level, not token-level.

Security defaults: binds `127.0.0.1`, `/v1/*` requires a bearer token when one is configured, and
`/health` is unauthenticated for probes. `--cors` enables permissive CORS and should be paired with a
token. The gateway serves one configured provider/model; a request for another model is rejected
with a clear error. See [docs/GATEWAY.md](docs/GATEWAY.md).

## How the learning loop works

```
        user turn
            │
            ▼
   ┌─────────────────┐      tool calls       ┌──────────────────┐
   │   Agent loop    │ ◄───────────────────► │  Tools (files,   │
   │  (src/agent.rs) │                       │  shell, web, ...)│
   └────────┬────────┘                       └──────────────────┘
            │
            │ correction / complex turn / skill use / interval
            ▼
   ┌─────────────────┐    restricted tools   ┌──────────────────┐
   │ Learning review │ ────────────────────► │ memory + skills  │
   │ (src/learning)  │                       │   on disk        │
   └─────────────────┘                       └────────┬─────────┘
                                                     │
                                      next session reloads the prompt
```

1. **The turn runs normally.** The model receives the frozen system prompt, curated memory, the
   skills index and the message history.
2. **Signals are classified.** The harness checks correction language, tool-heavy turns, skill use
   and the interval since the last review.
3. **A restricted reviewer is forked.** It receives a transcript and only `memory`, `skills_list`,
   `skill_view`, `skill_manage`, `read_file` and `search_files`. It never talks to the user and never
   mutates the live prompt.
4. **The reviewer writes durable lessons.** Facts go to one memory store; procedures go to the
   loaded skill, an existing umbrella, a support file or a new class-level skill. It is instructed to
   avoid duplicate rules, incident narratives and unverified guesses.
5. **Changes are journaled.** Every memory/skill mutation and review outcome becomes an event shown
   by `d-agent journey` and aggregated by `d-agent insights`.
6. **The next session sees the result.** The live prompt stays frozen; a new session reloads memory,
   the skills index and updated procedures.

Manual overrides: `/refine` forces a review, `d-agent refine` does it from a shell, and
`/learn <topic>` runs a skill-authoring turn grounded in the workspace.

### Memory versus skills

| Store | Size | Loaded | Belongs there |
| --- | --- | --- | --- |
| `USER.md` | 1,375 chars | every session | who the user is, communication/work preferences |
| `MEMORY.md` | 2,200 chars | every session | durable environment/project facts, standing conventions |
| Skills | on demand | when relevant | procedures, pitfalls, verification steps, references |

One fact lives in exactly one place. Task procedures do not go to memory; they go to a skill.

## CLI reference

```
d-agent [OPTIONS] [COMMAND]

Commands:
  chat       Interactive chat (default) or one-shot with -p
  run        Send one prompt, print the answer, exit
  sessions   list | show | search | delete
  memory     show | add | remove | path
  skills     list | view | path | archive
  config     show | get | set | path
  provider   list | add | remove | test
  gateway    OpenAI-compatible HTTP/SSE server
  tui        Full-screen terminal interface
  model      show or set provider/model
  insights   cumulative learning and usage statistics
  journey    chronological learning journal
  doctor     configuration, database, credentials, skills, writability
  tools      list tools and toolsets
  learn      author or improve a class-level skill
  refine     force a learning review on a session
  version    print version
```

Examples:

```bash
d-agent sessions search "migration"
d-agent sessions show <session-id>
d-agent memory add "This repo uses pnpm, not npm"
d-agent memory add --user "User prefers terse answers"
d-agent skills view systematic-debugging
d-agent config get providers.openai.base_url
d-agent config set learning.nudge_interval 4
d-agent config set security.approval_mode '"never"'
d-agent model openrouter/anthropic/claude-sonnet-4.5
d-agent learn "how to release this crate"
d-agent refine --session <session-id>
d-agent doctor --network   # also sends one tiny paid completion
```

`config set` accepts JSON scalars, arrays and objects. Strings need JSON quoting:
`'"never"'`, `'["files","terminal","web"]'`.

### REPL commands

| Command | Purpose |
| --- | --- |
| `/help` | show commands |
| `/new` | start a fresh session with current config |
| `/session <id>` | resume a session |
| `/sessions` | list recent sessions |
| `/status` | session, model, token and learning stats |
| `/model [ref]` | show or change provider/model |
| `/memory [show\|add\|remove]` | inspect or edit either memory store |
| `/skills`, `/skill <name>`, `/<skill-name>` | list skills or load one into the live context |
| `/learn <topic>` | author/update a skill |
| `/refine` | force a learning review now |
| `/compact` | summarize older context now |
| `/journey [n]`, `/insights` | learning history and statistics |
| `/tools` | available tools |
| `/exit` | quit |

## Configuration

`~/.d-agent/dagent.json` is the canonical file. `d-agent config show` prints the effective
configuration with runtime keys and secret-like headers redacted. A minimal working file:

```json
{
  "agent": {
    "name": "D Agent",
    "provider": "work",
    "model": "qwen3-coder",
    "max_turns": 120,
    "max_tokens": 4096,
    "temperature": 0.3,
    "context_window": 128000,
    "compress_at": 0.75,
    "protect_last_n": 12
  },
  "providers": {
    "work": {
      "kind": "openai",
      "base_url": "https://llm.example.com/v1",
      "model": "qwen3-coder",
      "auth": "auto",
      "api_key_env": "WORK_API_KEY",
      "context_window": 128000,
      "headers": {
        "X-Organization": "research"
      }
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

Useful knobs:

- **`agent.context_window`** is a ceiling. The effective window is the active provider's
  `context_window`, capped by this value (minimum floor 8,000).
- **`agent.fallbacks`** is an array of `{ "provider": "...", "model": "..." }`; failures retry and
  fall back.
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

See [docs/CONFIG.md](docs/CONFIG.md) for the complete reference and migration notes.

## Files

```
~/.d-agent/
├── dagent.json              # canonical JSON configuration
├── .env                     # optional credentials; never overwritten
├── state.db                 # sessions, messages, FTS index, metrics, learning events
├── memories/MEMORY.md
├── memories/USER.md
├── skills/                  # user + seeded skills
├── history.txt              # interactive line history
├── SOUL.md                  # optional identity override
└── logs/ cache/ pending/
```

Project context is discovered from `.d-agent.md` / `D_AGENT.md`, `AGENTS.md`, `CLAUDE.md`,
`.cursorrules` and `.cursor/rules/*.mdc`; only one is loaded per session. Content from those files
and from the web is treated as untrusted data and scanned for obvious prompt injection.

## Safety model

- Dangerous shell commands (`rm -rf`, `sudo`, disk writes, credential access, etc.) require approval
  by default. `--yolo` or `security.approval_mode = "never"` disables that gate for the run.
- The learning reviewer is autonomous but cannot run shell, web, session or delegation tools.
- File writes are gated under `approval_mode = "all"`; memory/skill writes have their own flags.
- Secrets are redacted from `config show`; runtime API keys are `#[serde(skip)]` and never saved.
- Logs redact secret-like values by default.
- The gateway binds loopback by default. Set a token before exposing it beyond localhost.

## Development

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --all
cargo build --release --locked
```

The offline suite injects a scripted provider and runs a local mock OpenAI server, so it needs no
API keys and no network. It covers the agent loop, tool round trips, frozen prompts, the full
learning review, JSON config/migration, universal provider headers, the TUI editor state, the
gateway over real HTTP with auth, SSE, sessions and per-session serialization, plus CLI integration.
See [docs/TESTING.md](docs/TESTING.md) for the feature-by-feature matrix and optional live checks.

See [ARCHITECTURE.md](ARCHITECTURE.md) for module-level detail and
[docs/PARITY.md](docs/PARITY.md) for an honest comparison with Hermes Agent.

Contributions: read [CONTRIBUTING.md](CONTRIBUTING.md). Security reports: see [SECURITY.md](SECURITY.md).

## Hermes parity

The learning-loop design, prompt structure and progressive-skill model are inspired by
[NousResearch/hermes-agent](https://github.com/NousResearch/hermes-agent). D Agent is an independent
Rust implementation, not a fork or a wrapper. Core parity includes curated memory, progressive
skills, skill self-improvement, post-turn review, session search, cross-session recall, a full TUI,
a gateway, subagents, compression, approvals, universal providers and JSON config.

Known deltas are documented in [docs/PARITY.md](docs/PARITY.md), notably image generation, browser
automation, multi-machine sync and voice surfaces. D Agent does not claim 100% parity; it claims a
working, tested agent harness with the important learning loop intact.

## Attribution

The learning-loop design and parts of the review prompt language are adapted from
[NousResearch/hermes-agent](https://github.com/NousResearch/hermes-agent), which is MIT licensed.
The Rust implementation, tool layer, storage schema, prompts, TUI and gateway are independently
written. See [NOTICE](NOTICE) and [THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md).

D Agent itself is released under the MIT license.

---

**D Agent** — the agent that grows with you.
