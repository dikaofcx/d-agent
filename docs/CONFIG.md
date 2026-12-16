# Configuration

D Agent uses a single JSON file:

```text
~/.d-agent/dagent.json
```

`D_AGENT_HOME` changes the home directory; `--profile name` (or `D_AGENT_PROFILE`) switches to
`$D_AGENT_HOME/profiles/name/`. `d-agent config path` prints the active path.

A legacy `config.toml` is still read when no `dagent.json` exists. It is converted to JSON on load
and the TOML file is left in place; JSON becomes canonical. If both exist, JSON wins. Delete the
old file after verifying the migration.

`d-agent config show` prints the effective configuration recursively and redacts runtime keys and
secret-like header values. `d-agent config get <dotted.key>` reads one value. `d-agent config set
<dotted.key> <json>` accepts JSON scalars, arrays and objects:

```bash
d-agent config set learning.nudge_interval 4
d-agent config set security.approval_mode '"never"'
d-agent config set agent.toolsets '["files","terminal","web"]'
d-agent config set providers.work.headers '{"X-Org":"research"}'
```

The value is validated after deserialization; invalid types or unknown providers are rejected and
the file is not changed.

## Precedence

For the active provider, values are resolved in this order:

1. CLI one-off flags (`--endpoint`, `--provider-kind`, `--auth-style`, `--key-env`,
   `--window`, `--extra-header`, `--api-key`)
2. Environment overrides (`D_AGENT_*`)
3. `dagent.json`
4. built-in defaults

`--api-key` / `D_AGENT_API_KEY` are runtime-only and never serialized.

## Top-level schema

```json
{
  "agent": {},
  "providers": {},
  "mcp": {},
  "memory": {},
  "skills": {},
  "learning": {},
  "hooks": {},
  "security": {},
  "limits": {},
  "ui": {}
}
```

Unknown fields are ignored by serde defaults; missing fields use the defaults below.

### `agent`

| Field | Default | Notes |
| --- | --- | --- |
| `name` | `"D Agent"` | display name |
| `provider` | `"openai"` | must exist in `providers` |
| `model` | `"gpt-4o-mini"` | model id sent to the provider |
| `fallbacks` | `[]` | `[{ "provider": "...", "model": "..." }]` |
| `max_turns` | `120` | model turns per user turn |
| `max_turn_seconds` | `1800` | wall-clock ceiling for one user turn (provider + tools); `0` disables |
| `provider_stall_seconds` | `180` | abort a provider call that makes no progress for this long; `0` disables |
| `delegate_timeout_secs` | `900` | ceiling for one `delegate_task` child turn; `0` disables |
| `max_tokens` | `4096` | completion budget |
| `temperature` | `0.3` | omitted when `null` |
| `context_window` | `128000` | ceiling for the provider window |
| `compress_at` | `0.75` | compression threshold fraction |
| `protect_last_n` | `12` | recent messages kept verbatim |
| `platform` | `"cli"` | stored with sessions |
| `system_message` | `null` | optional operator instructions in the stable tier |
| `auto_title` | `false` | generate a short session title with one tiny completion after the first turn |
| `delegate_provider` / `delegate_model` | `null` | provider/model route for `delegate_task` subagents |
| `toolsets` | `[]` | empty = all; otherwise only these |
| `disabled_tools` | `[]` | individual tool names to remove |

The effective context window is:

```text
min(provider.context_window, max(agent.context_window, 8000))
```

Fallback providers are tried after retryable primary failures. A fallback that cannot be built is
skipped; configuration validation rejects unknown fallback names.

### `providers`

See [PROVIDERS.md](PROVIDERS.md) for the full schema. Minimal example:

```json
{
  "providers": {
    "work": {
      "kind": "openai",
      "base_url": "https://llm.example.com/v1",
      "model": "qwen3-coder",
      "auth": "auto",
      "api_key_env": "WORK_API_KEY",
      "context_window": 128000,
      "headers": {}
    }
  }
}
```

### `memory`

| Field | Default | Notes |
| --- | --- | --- |
| `memory_enabled` | `true` | expose/load `MEMORY.md` |
| `user_profile_enabled` | `true` | expose/load `USER.md` |
| `memory_char_limit` | `2200` | hard budget |
| `user_char_limit` | `1375` | hard budget |
| `write_approval` | `false` | require approval for memory writes |

Budgets are enforced on the final joined entry set. A failed batch leaves memory and disk unchanged.

When a store fills up, `d-agent memory consolidate` finds exact duplicates (removable with `--apply`),
near duplicates and over-long entries, and reports budget pressure. It never rewrites text: merging two
rules stays a human decision.

### `skills`

| Field | Default | Notes |
| --- | --- | --- |
| `enabled` | `true` | enable skills |
| `write_approval` | `false` | require approval for skill writes |
| `create_dir` | `null` | default creation root; otherwise the primary skills dir |
| `external_dirs` | `[]` | additional read roots |
| `project_discovery` | `true` | discover project-level skills |
| `index_desc_limit` | `60` | description characters in the index |
| `auto_seed` | `true` | seed bundled skills on first use |
| `guard_agent_created` | `true` | protect agent-created skill metadata |

Existing skill files are patched in place. `read-before-write` is enforced: a patch requires a
fresh `skill_view` in the same tool context.

### `learning`

| Field | Default | Notes |
| --- | --- | --- |
| `enabled` | `true` | master switch |
| `nudge_interval` | `6` | user turns between interval reviews |
| `min_tool_calls` | `3` | “complex turn” threshold |
| `min_tool_errors` | `2` | failed tool calls in a turn that warrant a review |
| `review_on_tool_errors` | `true` | review after repeated tool errors |
| `min_turns_between_reviews` | `2` | cooldown |
| `max_reviews_per_session` | `8` | hard cap |
| `review_on_correction` | `true` | trigger on correction language |
| `review_on_complex` | `true` | trigger on tool-heavy turns |
| `review_on_skill_use` | `true` | trigger when a skill is loaded |
| `review_provider` | `null` | optional alternate reviewer provider |
| `review_model` | `null` | required with `review_provider` |
| `max_review_turns` | `10` | reviewer model turns |
| `transcript_chars` | `50000` | transcript cap |
| `verbose` | `false` | verbose review notices |

The reviewer sees only `memory`, `skills_list`, `skill_view`, `skill_manage`, `read_file` and
`search_files`. It is synchronous with the parent turn by design: D Agent does not race a background
writer against the next user message.

### `hooks`

| Field | Default | Notes |
| --- | --- | --- |
| `enabled` | `true` | master switch; disabled hooks are skipped |
| `gateway_start` | `[]` | run once when the gateway or a channel surface starts |
| `session_start` | `[]` | run when a new or resumed session is created |
| `turn_end` | `[]` | run after every completed turn |
| `session_end` | `[]` | run when a CLI, TUI or gateway session exits |
| `timeout_secs` | `10` | per-hook timeout, 1-120 seconds |

Each entry is a shell command executed with `sh -c` (or `cmd /C` on Windows). The event payload is
written to stdin as JSON:

```json
{
  "event": "turn_end",
  "session_id": "ses_…",
  "provider": "openai",
  "model": "gpt-5",
  "timestamp": "2026-12-05T15:24:44Z"
}
```

Hooks are fire-and-observe. Non-zero exits and timeouts are reported on stderr and never abort the
turn or the session. Commands are limited to 4,096 characters.

```bash
d-agent config set hooks.turn_end '["~/.d-agent/hooks/notify.sh"]'
d-agent config set hooks.timeout_secs 10
```

### `mcp`

| Field | Default | Notes |
| --- | --- | --- |
| `enabled` | `true` | master switch for MCP discovery |
| `startup_timeout_secs` | `15` | handshake + `tools/list` per server |
| `call_timeout_secs` | `60` | one `tools/call` round trip |
| `max_tools_per_server` | `64` | cap on imported tools |
| `servers` | `[]` | `[{ "name", "command", "args", "env", "enabled" }]` |

Server names must be unique and commands non-empty; both are checked by
`config set` and at load time. Tools are named `mcp__<server>__<tool>` and are
never handed to the learning reviewer. Details: [MCP.md](MCP.md).

Older configs used a map keyed by server name, which is still accepted and
converted to the `servers` list on load:

```json
{"mcp": {"filesystem": {"command": "npx", "args": ["-y", "@modelcontextprotocol/server-filesystem", "."], "env": {}}}}
```

### `security`

| Field | Default | Notes |
| --- | --- | --- |
| `approval_mode` | `"dangerous"` | `never`, `dangerous`, `all` |
| `terminal_backend` | `"local"` | `local`, `docker` (throwaway container, workspace at `/workspace`), `ssh` (remote host) |
| `terminal_docker_image` | `"alpine:3.20"` | image for the `docker` backend |
| `terminal_ssh_target` | `null` | SSH destination for the `ssh` backend (required there) |
| `approval_audit` | `true` | append every approval decision to `logs/approvals.jsonl` |
| `terminal_timeout_secs` | `120` | shell command timeout |
| `max_tool_output_chars` | `30000` | truncation for tool output |
| `web_timeout_secs` | `30` | web fetch/search timeout |
| `redact_secrets_in_logs` | `true` | redact secret-like values |

### `limits`

| Field | Default | Notes |
| --- | --- | --- |
| `max_tokens_per_turn` | `0` | prompt + completion tokens a single turn may spend; `0` disables. Checked locally after every model response, before tool calls continue. |
| `max_tokens_per_session` | `0` | prompt + completion tokens the whole session may spend (earlier turns included); `0` disables |
| `max_cost_usd_per_session` | `0` | estimated session cost ceiling in USD; enforced only when `price_usd_per_mtok` is set |
| `price_usd_per_mtok` | `0` | assumed blended price per 1M tokens for cost estimates (`D_AGENT_PRICE_PER_MTOK`) |

A turn that crosses the limit stops with an error that names the limit; the session and all messages written so far are already saved, so raising the limit and resuming continues from that point.

### `ui`

| Field | Default | Notes |
| --- | --- | --- |
| `color` | `true` | ANSI color in CLI |
| `show_reasoning` | `false` | render provider reasoning |
| `show_tool_args` | `true` | show tool arguments |
| `show_learning` | `true` | show learning notices |
| `history_size` | `500` | interactive history entries |

### `media`

Media tools (`vision`, `generate_image`, `transcribe_audio`, `speak_text`)
call the active provider's OpenAI-compatible endpoints.

| Field | Default | Notes |
| --- | --- | --- |
| `vision_model` | `null` | `null` = the agent model |
| `image_model` | `"gpt-image-1"` | per-call `model` arg overrides |
| `transcription_model` | `"whisper-1"` | |
| `tts_model` | `"tts-1"` | |
| `tts_voice` | `"alloy"` | |
| `max_image_mb` | `10` | cap for `vision` input files |
| `browser_cdp_url` | `null` | DevTools websocket URL for the browser tool's CDP mode; `null` spawns local Chromium |

### `channels`

| Field | Default | Notes |
| --- | --- | --- |
| `telegram_token_env` | `"TELEGRAM_BOT_TOKEN"` | env var holding the bot token for `d-agent channels telegram` |
| `telegram_allowed_chats` | `[]` | chat ids allowed to drive the bot; empty = anyone (set this) |
| `telegram_allowed_users` | `[]` | user ids allowed to drive the bot |
| `telegram_admin_users` | `[]` | user ids with full slash access when tiering is on |
| `telegram_user_commands` | `[]` | non-admin slash commands (empty = built-in safe defaults) |
| `telegram_parse_mode` | `"auto"` | `auto` (Markdown→HTML), `html`, `markdown`, `none` |
| `telegram_streaming` | `"off"` | `off`, `auto`, `draft`, `edit` (progressive edits) |
| `telegram_disable_link_previews` | `false` | suppress link previews |
| `telegram_reactions` | `false` | add an emoji reaction to handled messages |
| `telegram_guest_mode` | `false` | allow @mentions from non-allowlisted groups |
| `telegram_reply_to_mode` | `"off"` | `off`, `first`, `all` |
| `telegram_rich_messages` | `false` | try `sendRichMessage` for tables/task lists, falling back to HTML |
| `telegram_max_commands` | `60` | commands registered via setMyCommands (cap 100) |
| `telegram_require_mention` | `false` | groups only answer when the bot is @mentioned or replied to |
| `telegram_approvals` | `false` | block dangerous tool calls until the chat sends `/approve` or `/deny` |
| `telegram_approval_timeout_secs` | `300` | auto-deny after this many seconds (5-3600) |
| `telegram_bot_username` | `""` | cached bot username (filled from getMe when empty) |
| `telegram_api_base` | `""` | Bot API base override for local servers/tests |
| `telegram_topic_skills` | `[]` | `[{chat_id, thread_id?, skill}]` binds forum topics to a skill preloaded per turn |
| `telegram_pairing` | `false` | DM pairing codes for unauthorized users (admin `/pair`) |
| `telegram_webhook_url` | `""` | public HTTPS URL for webhook mode (needs the secret env) |
| `telegram_webhook_port` | `8443` | local bind port in webhook mode |
| `telegram_webhook_secret_env` | `"TELEGRAM_WEBHOOK_SECRET"` | env var with the secret header value |

Stickers from static Telegram sticker packs are described once by the
vision model and cached in `sticker_cache.json` (keyed by
`file_unique_id`); later sightings inject the cached description.
Animated/video stickers inject an emoji placeholder. Manage approvals
with `d-agent channels pairing list|approve <code>|revoke <user>|clear`.
| `discord_token_env` | `"DISCORD_BOT_TOKEN"` | env var for `d-agent channels discord` |
| `discord_allowed_users` | `[]` | Discord user ids allowed to drive the bot |
| `slack_app_token_env` | `"SLACK_APP_TOKEN"` | env var for the Socket Mode app token (`xapp-...`) |
| `slack_bot_token_env` | `"SLACK_BOT_TOKEN"` | env var for the Slack bot token (`xoxb-...`) |
| `slack_allowed_users` | `[]` | Slack user ids allowed to drive the bot |
| `whatsapp_token_env` | `"WHATSAPP_TOKEN"` | env var for the WhatsApp Cloud API token |
| `whatsapp_verify_token_env` | `"WHATSAPP_VERIFY_TOKEN"` | env var for the Meta webhook verify token |
| `whatsapp_app_secret_env` | `"WHATSAPP_APP_SECRET"` | env var for HMAC signature checks (empty disables) |
| `whatsapp_phone_number_id` | `""` | Meta phone number id for replies |
| `whatsapp_allowed_users` | `[]` | WhatsApp sender numbers allowed to drive the bot |
| `email_imap_host` / `email_imap_port` | `""` / `993` | IMAP endpoint for `d-agent channels email` (loopback speaks plaintext, others implicit TLS) |
| `email_smtp_host` / `email_smtp_port` | `""` / `465` | SMTP endpoint for replies (AUTH LOGIN) |
| `email_address` | `""` | From address for replies (empty = login user) |
| `email_user_env` / `email_pass_env` | `"EMAIL_USER"` / `"EMAIL_PASSWORD"` | credential env vars |
| `email_allowed_senders` | `[]` | sender addresses allowed to drive the agent |
| `email_poll_secs` | `30` | IMAP poll interval |

### `agent.personality`

Named personality file (`personalities/<name>.md` under the profile root),
selected with `d-agent personality set <name>` or `/personality <name>`.
Appended to the stable prompt tier for new sessions; `null` disables it.

## Environment variables

| Variable | Effect |
| --- | --- |
| `D_AGENT_HOME` | home directory |
| `D_AGENT_PROFILE` | profile name |
| `D_AGENT_PROVIDER` | active provider |
| `D_AGENT_MODEL` | active model |
| `D_AGENT_PROVIDER_KIND` / `D_AGENT_API_KIND` | active provider kind |
| `D_AGENT_BASE_URL` | active provider base URL |
| `D_AGENT_AUTH` | active provider auth style |
| `D_AGENT_API_KEY` | runtime key, never returned by `config show` |
| `D_AGENT_API_KEY_ENV` | active provider key env name |
| `D_AGENT_CONTEXT_WINDOW` | active provider window |
| `D_AGENT_MAX_TURNS` | `agent.max_turns` |
| `D_AGENT_MAX_TOKENS_PER_TURN` | `limits.max_tokens_per_turn` |
| `D_AGENT_MAX_TOKENS_PER_SESSION` | `limits.max_tokens_per_session` |
| `D_AGENT_MAX_COST_PER_SESSION` | `limits.max_cost_usd_per_session` |
| `D_AGENT_PRICE_PER_MTOK` | `limits.price_usd_per_mtok` |
| `D_AGENT_LEARNING` | `1/true/yes/on` enables learning; anything else disables |
| `D_AGENT_APPROVAL` | `never`, `all`, otherwise `dangerous` |
| `NO_COLOR` | disable ANSI color |
| `D_AGENT_GATEWAY_TOKEN` | default gateway bearer token |

A `.env` file in the D Agent home is loaded at startup. Existing environment variables are never
overwritten by `.env` values. The `.env` file is gitignored by the repository.

## Secrets

- The canonical file may contain a literal `providers.<name>.api_key` if you choose to put one
  there. It is written to disk in plain text, like any local config. Prefer `api_key_env`.
- `--api-key` and `D_AGENT_API_KEY` live in memory only and are skipped during serialization.
- `config show` clears runtime keys and redacts secret-like header values.
- Do not commit `dagent.json` if it contains literal keys. The project `.gitignore` excludes `.env`,
  not the config file, because most configs contain no secrets.

## Profiles

```bash
d-agent --profile work doctor
d-agent --profile work tui
D_AGENT_PROFILE=work d-agent run "release this"
```

Profiles isolate config, database, memory, skills, history and logs. They are independent agents
sharing only the installed binary.

## Migration checklist

1. Run any command once with the new binary; watch for the JSON file to appear.
2. `d-agent config show` and compare provider/model/learning settings.
3. `d-agent doctor`.
4. Keep the old `config.toml` until you have verified a session; then delete it.
5. Move any literal API keys to environment variables or `.env`.
