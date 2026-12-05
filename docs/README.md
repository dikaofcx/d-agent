# Documentation

Start with the [README](../README.md), then use these pages:

| Page | Contents |
| --- | --- |
| [PROVIDERS.md](PROVIDERS.md) | universal OpenAI/Anthropic endpoints, auth styles, headers, troubleshooting |
| [CONFIG.md](CONFIG.md) | `dagent.json` schema, defaults, environment overrides, profiles, migration |
| [TUI.md](TUI.md) | full-screen terminal keys, commands, approvals, persistence |
| [AUTOMATION.md](AUTOMATION.md) | scheduled prompts (`cron`), HTML report, streaming behavior |
| [MCP.md](MCP.md) | MCP stdio servers as tools: config, naming, lifecycle, security |
| [ROADMAP.md](ROADMAP.md) | prioritized plan, accepted-work rules, release checklist |
| [GATEWAY.md](GATEWAY.md) | HTTP/SSE API, auth, sessions, security, deployment |
| [PARITY.md](PARITY.md) | honest Hermes feature comparison and known gaps |
| [TESTING.md](TESTING.md) | offline test matrix and optional live verification |
| [ARCHITECTURE.md](../ARCHITECTURE.md) | module map, one-turn flow, storage, extension points |

## Design in one paragraph

D Agent keeps a frozen system prompt for a session, persists every message in SQLite, and runs a
restricted post-turn reviewer when a correction, a complex tool-heavy turn, a skill load or the
nudge interval fires. The reviewer can only write curated memory and progressive skills; the live
prompt is never mutated. The next session reloads the result. The CLI, TUI and gateway are thin
surfaces over the same `Agent`, not separate implementations.
