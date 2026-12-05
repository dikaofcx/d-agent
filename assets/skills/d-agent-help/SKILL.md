---
name: d-agent-help
description: D Agent setup, config, memory, skills, tools, and CLI help
version: 1.0.0
metadata:
  d-agent:
    category: general
    tags: [help, configuration, memory, skills]
---

# D Agent Help

## When to Use
Use when the user asks how D Agent works, how to configure it, where its files live, how memory or skills work, why a tool failed, or how to change model/provider.

## Procedure
1. Inspect the live state before answering. Prefer `d-agent config show`, `d-agent doctor`, `d-agent tools`, `d-agent skills list`, and `d-agent memory show` over guessing.
2. Explain the two learning stores:
   - `memory` (`~/.d-agent/memories/MEMORY.md`): small, always-loaded facts about the environment.
   - `user` (`~/.d-agent/memories/USER.md`): small, always-loaded facts about the user.
   - Skills (`~/.d-agent/skills/`): on-demand procedures loaded with `skill_view`.
   - Sessions (`~/.d-agent/state.db`): full history, searched with `session_search`.
3. Explain the learning loop: after complex turns, corrections, skill use, or every `learning.nudge_interval` turns, D Agent reviews the transcript and writes durable lessons to memory or skills. `/refine` forces a review; `/learn <topic>` authors a skill.
4. For provider changes, edit `~/.d-agent/config.toml` or run `d-agent model provider/model`, then start a new session so the prompt is rebuilt.
5. For configuration keys, run `d-agent config get <dotted.key>` and `d-agent config set <dotted.key> <value>`.

## Key Paths
- Config: `~/.d-agent/config.toml` (named profiles: `~/.d-agent/profiles/<name>/`)
- Credentials: environment variables or `~/.d-agent/.env`
- Memory: `~/.d-agent/memories/MEMORY.md`, `~/.d-agent/memories/USER.md`
- Skills: `~/.d-agent/skills/<name>/SKILL.md`
- Sessions: `~/.d-agent/state.db`
- Pending reviews: `~/.d-agent/pending/`

## Pitfalls
- Memory is a frozen snapshot for the running session. A fact written now appears in the *next* session's prompt; use `d-agent memory show` to inspect live disk state.
- Do not put task procedures in memory. They belong in a skill.
- Do not claim a memory or skill was saved unless the tool result says it was.
- On an OpenAI-compatible provider, an empty API response often means the model name is wrong; check the provider's `/models` endpoint.
- `d-agent doctor` is read-only. It never sends a paid completion unless `--network` is passed.

## Verification
- `d-agent doctor` reports config, database/FTS5, credentials, skills, and writability.
- `d-agent memory show` and `d-agent skills list` show the live stores.
- `d-agent insights` shows reviews, facts, skills, and reuse counts since installation.
