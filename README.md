# D Agent

**A self-improving terminal agent written in Rust.** D Agent works on real repositories, remembers
what it learns, and gets better at recurring work instead of starting from zero every session.

The learning loop is modeled on the architecture pioneered by
[Hermes Agent](https://github.com/NousResearch/hermes-agent): a frozen prompt prefix, curated
long-term memory, progressive-disclosure skills, searchable session history, and a restricted
post-turn reviewer that turns experience into durable procedures. This is an independent Rust
implementation — not a wrapper or a fork.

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

## What it does

- **Persistent, curated memory.** Two small stores: `MEMORY.md` for environment/project facts and
  `USER.md` for who the user is and how they want work done. Hard character budgets force
  consolidation instead of unbounded append-only logs.
- **Progressive skills.** `skills_list` shows names and descriptions; `skill_view` loads the full
  `SKILL.md`; support files under `references/`, `templates/`, `scripts/`, `assets/`, and
  `examples/` load only when needed. Skills are patched in place when they turn out to be wrong.
- **Post-turn learning review.** After a correction, a complex turn, skill use, or every
  `learning.nudge_interval` user turns, a fresh reviewer receives the transcript and a restricted
  toolset. It can read files and write memory/skills — nothing else. It never talks to the user and
  never mutates the live prompt.
- **Frozen prompt prefix.** The system prompt is rendered once per session. Memory and skill writes
  reach disk immediately but do not change the running prefix, preserving provider prefix-cache
  hits and avoiding mid-conversation instruction drift.
- **Session history and cross-session recall.** Every message is stored in SQLite. FTS5 search when
  available, a portable `LIKE` fallback otherwise. The agent can search earlier sessions and read
  their tails before asking the user to repeat context.
- **Real tools, real verification.** Shell, file read/write/patch, regex search, web fetch/search,
  todos, delegation, memory, skills, and session search. Independent read-only calls run in
  parallel; mutations run in dependency order.
- **Native provider support.** OpenAI-compatible chat completions plus a native Anthropic Messages
  adapter, with retry and provider fallback.

## Install

Requirements: Rust 1.85+ and a C compiler (SQLite is bundled; no system SQLite or `pkg-config`
needed).

```bash
git clone https://github.com/d-agent/d-agent.git
cd d-agent
cargo install --path .
# or:
./install.sh
```

The binary is `d-agent`. Run `d-agent doctor` after installation.

## Quick start

```bash
export OPENAI_API_KEY=sk-...          # or ANTHROPIC_API_KEY / OPENROUTER_API_KEY / DEEPSEEK_API_KEY
d-agent                               # interactive session
d-agent run "explain this repository" # one-shot
d-agent chat -p "fix the failing test" # one-shot through the chat subcommand
d-agent chat -c                       # continue the latest session
d-agent --provider ollama             # local model via Ollama
```

Credentials can also live in `~/.d-agent/.env`:

```dotenv
OPENAI_API_KEY=sk-...
# ANTHROPIC_API_KEY=...
# OPENROUTER_API_KEY=...
```

On first run D Agent creates `~/.d-agent/config.toml`, `state.db`, memory files, and seeds six
bundled skills. Existing environment variables are never overwritten by `.env` values.

## CLI

```
d-agent [OPTIONS] [COMMAND]

Commands:
  chat       Interactive chat (default) or one-shot with -p
  run        Send one prompt, print the answer, exit
  sessions   list | show | search | delete
  memory     show | add | remove | path
  skills     list | view | path | archive
  config     show | get | set | path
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
d-agent config set learning.nudge_interval 4
d-agent model openrouter/anthropic/claude-sonnet-4.5
d-agent learn "how to release this crate"
d-agent refine --session <session-id>
d-agent doctor --network   # also sends one tiny paid completion
```

### Interactive commands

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

`~/.d-agent/config.toml` is created on first run. Useful knobs:

```toml
[agent]
provider = "openai"
model = "gpt-4o-mini"
max_turns = 120
max_tokens = 4096
temperature = 0.3
compress_at = 0.75
protect_last_n = 12
# toolsets = ["files", "terminal", "web", "memory", "skills", "sessions", "todo"]
# disabled_tools = ["web_search"]
# system_message = "Extra stable-tier instructions"

[providers.deepseek]
kind = "openai"                       # openai | anthropic
base_url = "https://api.deepseek.com/v1"
api_key_env = "DEEPSEEK_API_KEY"
context_window = 128000

[memory]
memory_char_limit = 2200
user_char_limit = 1375
write_approval = false

[learning]
enabled = true
nudge_interval = 6
min_tool_calls = 3
min_turns_between_reviews = 2
max_reviews_per_session = 8
review_on_correction = true
review_on_complex = true
review_on_skill_use = true
max_review_turns = 10
transcript_chars = 50000
# review_provider = "deepseek"       # optional cheaper reviewer
# review_model = "deepseek-chat"     # required when review_provider is set

[security]
approval_mode = "dangerous"           # never | dangerous | all
terminal_timeout_secs = 120
max_tool_output_chars = 30000
web_timeout_secs = 30

[ui]
color = true
show_tool_args = true
show_learning = true
show_reasoning = false
```

Environment overrides: `D_AGENT_HOME`, `D_AGENT_PROFILE`, `D_AGENT_PROVIDER`, `D_AGENT_MODEL`,
`D_AGENT_BASE_URL`, `D_AGENT_API_KEY`, `D_AGENT_MAX_TURNS`, `D_AGENT_LEARNING`,
`D_AGENT_APPROVAL`, `NO_COLOR`.

Profiles isolate everything under `$D_AGENT_HOME/profiles/<name>`:

```bash
d-agent --profile work
```

## How the learning loop works

1. **The turn runs normally.** The model receives the frozen system prompt, curated memory, the
   skills index, and the message history.
2. **Signals are classified.** The harness checks whether the user correction language fired,
   whether the turn was tool-heavy, whether a skill was loaded, and how long since the last review.
3. **A restricted reviewer is forked.** It gets a transcript plus a review prompt and only
   `memory`, `skills_list`, `skill_view`, `skill_manage`, `read_file`, and `search_files`.
4. **The reviewer writes durable lessons.** Facts go to one memory store; procedures go to the
   loaded skill, an existing umbrella, a support file, or a new class-level skill. It is told to be
   active, avoid duplicate rules, avoid environment-specific failures and incident narratives, and
   never record unresolved guesses as validated workflows.
5. **Changes are journaled.** Every memory/skill mutation and review outcome becomes an event shown
   by `d-agent journey` and aggregated by `d-agent insights`. Skill loads/successes feed ranking.
6. **The next session sees the result.** The live prompt stays frozen; a new session reloads memory,
   the skills index, and the updated procedures.

Manual overrides: `/refine` forces a review, `d-agent refine` does it from a shell, and
`/learn <topic>` runs a skill-authoring turn grounded in the workspace.

### Memory versus skills

| Store | Size | Loaded | Belongs there |
| --- | --- | --- | --- |
| `USER.md` | 1,375 chars | every session | who the user is, communication/work preferences |
| `MEMORY.md` | 2,200 chars | every session | durable environment/project facts, standing conventions |
| Skills | on demand | when relevant | procedures, pitfalls, verification steps, references |

One fact lives in exactly one place. Task procedures do not go to memory; they go to a skill.

## Safety model

- Dangerous shell commands (`rm -rf`, `sudo`, disk writes, credential access, etc.) require approval
  by default. `--yolo` or `security.approval_mode = "never"` disables that gate for the run.
- The learning reviewer is autonomous but cannot run shell, web, session, or delegation tools.
- `AGENTS.md`, `CLAUDE.md`, `.cursorrules`, and web content are treated as untrusted data; obvious
  prompt-injection patterns are blocked or flagged.
- Secrets are redacted from `config show`; `.env` values are loaded only if not already present.
- Session review transcripts are internal and hidden from normal session lists/search.

## Files

```
~/.d-agent/
├── config.toml
├── .env
├── state.db                 # sessions, messages, FTS index, metrics, learning events
├── memories/MEMORY.md
├── memories/USER.md
├── skills/                  # user + seeded skills
├── history.txt              # interactive line history
├── SOUL.md                  # optional identity override
└── logs/ cache/ pending/
```

Project context is discovered from `.d-agent.md` / `D_AGENT.md`, `AGENTS.md`, `CLAUDE.md`,
`.cursorrules`, and `.cursor/rules/*.mdc`; only one is loaded per session.

## Development

```bash
cargo fmt
cargo test                 # unit + CLI tests; no network required
cargo build --release
cargo run -- --provider ollama doctor
```

The test suite injects a scripted `Provider`, so the agent loop, tool round-trips, frozen prompt
behavior, and the full learning review are exercised without API keys or network access.

See [ARCHITECTURE.md](ARCHITECTURE.md) for module-level detail.

## Attribution

The learning-loop design and parts of the review prompt language are adapted from
[NousResearch/hermes-agent](https://github.com/NousResearch/hermes-agent), which is MIT licensed.
The Rust implementation, tool layer, storage schema, prompts, and bundled skills are independently
written. See [NOTICE](NOTICE) and [THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md).

D Agent itself is released under the MIT license.

## Status

D Agent 0.1 is a working single-binary harness: real provider calls, real SQLite persistence, real
tools, and a real learning review. It does not yet include a TUI, image generation, browser
automation, or multi-machine sync. Contributions and reproducible bug reports are welcome.

---

**D Agent** — the agent that grows with you.
