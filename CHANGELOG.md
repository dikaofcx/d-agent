# Changelog

## 0.19.0 — 2026-12-17

### Added

- Telegram inline pickers: `/model` and `/persona` without arguments send
  a message with one button per choice (`sm:<index>` / `sp:<index>`
  callback data). Picking one applies the per-chat override, starts a
  fresh session, answers the callback and rewrites the message with the
  result. Admin tiers are enforced against the callback user, and stale
  choices (provider removed, persona deleted) are reported safely.

## 0.18.1 — 2026-12-17

### Fixed

- The GHCR container job builds linux/amd64 only: pulling the QEMU
  binfmt image from Docker Hub kept hitting anonymous rate limits and
  failing release runs. Release binaries are unaffected.

## 0.18.0 — 2026-12-17

### Added

- Telegram approval buttons: a blocked tool now offers an inline
  Approve/Deny keyboard, and `callback_query` updates are dispatched
  (poll and webhook), answered, resolved against the pending approval and
  reflected back into the message. Text `/approve` and `/deny` still
  work.
- `/goal <text>` sets a per-chat standing goal injected at the head of
  every prompt, so a long-running chat keeps its objective across turns;
  `/goal` shows it, `/goal clear` removes it.

## 0.17.0 — 2026-12-17

### Added

- MCP server mode: `d-agent mcp serve` exposes D Agent's built-in
  tools to any MCP client over stdio (newline-delimited JSON-RPC 2.0:
  `initialize`, `tools/list`, `tools/call`, `ping`). Each server process
  owns a dedicated session, honours toolsets/disabled tools, and follows
  the normal approval policy unless started with `--yolo`.
- Offline unit tests for initialize/list/call plus an end-to-end test
  that spawns the real binary and speaks the protocol.

## 0.16.1 — 2026-12-16

### Fixed

- Integration tests no longer fail to compile without cargo's
  `CARGO_BIN_EXE_*` env: they resolve the binary at runtime and fall back
  to the target profile directory next to the test executable.
- Telegram bot tokens embedded in URLs are redacted from retry logs, tool
  errors and hook-visible messages (`/bot<redacted>`), so logs and
  journals never carry the credential.

### Added

- `/restart` in the CLI, TUI and Telegram starts a fresh session and
  says that the process itself is restarted by its supervisor (systemd,
  launchd, container). Unknown-command fallthrough no longer sends
  `/restart` to the model as a prompt.

## 0.16.0 — 2026-12-16

### Added

- Telegram blocking approvals (`channels.telegram_approvals`): a
  dangerous tool sends the chat the exact request and waits until a user
  replies `/approve` or `/deny` (or `telegram_approval_timeout_secs`
  passes and the call auto-denies). Updates are dispatched concurrently
  with per-chat serialization, and slash commands bypass the chat lock
  so the decision can land while the turn is waiting. The runtime is now
  multi-threaded to support `block_in_place`.
- Admin slash commands: `/ban <id>`, `/unban <id>`, `/banned`,
  `/global_reset` (clears every chat session) and `/admin` (lists them),
  plus `/stats` as an alias of `/usage`. Banned senders are ignored
  before pairing or allowlist checks.

### Fixed

- `/approve` no longer toggles `/yolo`; it resolves the pending approval
  as documented, and `/deny` rejects it.

## 0.15.0 — 2026-12-16

### Added

- TUI status bar: model (truncated), estimated context use against the
  provider window with green/yellow/orange/red thresholds, cumulative
  session tokens, estimated cost when `limits.price_usd_per_mtok` is
  set, elapsed time and a `YOLO` badge. Context and token counts refresh
  after every turn, compaction or review.
- `send_photo` tool: post a local image (png/jpg/webp/gif ≤10 MiB) to a
  Telegram chat with an optional caption; approval-gated, multipart,
  covered by a fake Bot API test.
- Every channel surface (Telegram poll/webhook, Discord, Slack,
  WhatsApp, email, generic webhook) fires the `hooks.gateway_start`
  event with its platform name.
- Telegram `/approve` as an alias of `/yolo` (admin-gated), and approval
  denials in the terminal/process tools now name the way to allow the
  command (`/yolo on` in chat, `--yolo` in the CLI).

### Fixed

- Hardened the Windows process test (poll exit status up to 10s) so CI
  stops flagging a slow reaper as a failure.

## 0.14.1 — 2026-12-16

### Fixed

- The agent no longer stalls by asking permission for ordinary reversible
  workspace work (git init, scaffolding files/directories, choosing a
  conventional layout). The prompt now defaults to action and reserves
  questions for genuinely irreversible, out-of-workspace decisions.
- TUI: `ui.show_reasoning = false` now actually suppresses reasoning
  events; they were still appended to the transcript.
- Provider retries log the attempt number and the real cause of a failed
  request (connect/DNS/TLS vs timeout vs body/decode) instead of a bare
  "error sending request"; exhausted chains add a connectivity hint when
  the failures look network-related.

### Changed

- Longer defaults for large tasks: `agent.max_turn_seconds` 600 → 1800,
  `agent.delegate_timeout_secs` 240 → 900. The timeout error names the
  config key and its CLI override, and notes that tool results are saved.

## 0.14.0 — 2026-12-16

### Added

- Telegram gateway maturity: Markdown→HTML auto rendering (code fences,
  emphasis, links, headings, quotes, tables, task lists), selectable
  parse mode with plain fallback, refresh-loop typing indicator,
  progressive `sendMessageDraft` streaming for private chats with edit
  fallback, streamed tool-progress lines, link-preview control, emoji
  reactions, reply threading, voice-in/voice-out (`/voice on|off|tts`),
  footer toggle, rich-message attempt with HTML fallback, FloodWait-aware
  4k chunking, and webhook mode (`setWebhook` + secret header check)
  beside long polling.
- A ~40-command Telegram slash surface from one registry, paginated
  `/commands`, admin tiering, DM pairing with codes, lockout and
  `channels pairing list|approve|revoke|clear`, per-chat overrides
  (model/provider/temperature/system/persona/yolo), forum-topic session
  isolation, `telegram_topic_skills` bindings, `telegram_require_mention`
  (getMe-resolved), `setMyCommands` registration and
  `channels directory` writing `channel_directory.json`.
- Sticker intake: static packs described once by the vision model and
  cached in `sticker_cache.json` by `file_unique_id`; animated/video
  placeholders; cached descriptions injected per message.
- `send_message` tool for outbound Telegram/webhook delivery with the
  same renderer and chunking as the channel loop.
- Discord gateway, Slack Socket Mode, WhatsApp Cloud API (HMAC-verified),
  email (IMAP poll + SMTP reply), and a generic webhook channel; Telegram
  media intake (voice, photo, document, sticker) with per-chat sessions.
- Gateway: upstream `/v1/models` passthrough, `/v1/embeddings`,
  `/v1/audio/transcriptions`, `/v1/audio/speech` passthrough,
  `DELETE /v1/sessions/{id}`, `GET /v1/sessions/{id}/messages`, image
  parts saved for the vision tool, browser UI at `/ui` with session
  picker, Prometheus text metrics (`?format=prometheus`), per-token caps
  and `--pidfile` with graceful SIGINT/SIGTERM shutdown.
- Resilience: `agent.max_turn_seconds`, `provider_stall_seconds`,
  `delegate_timeout_secs`, provider retries honoring server retry hints,
  empty/`finish_reason: length` answers retried with a doubled budget,
  and search fallbacks (DuckDuckGo html/lite → Bing with redirect
  decoding) so `web_search` reports quickly instead of hanging.
- CLI: `send_message`, `channels pairing|directory`, `provider models`,
  `bundle export|import`, `sessions recall|rewind|stats|export-all`,
  `skills search|install`, `memory search`, `docs search|list`,
  `symbols`, `profiles`, `z` scripting one-shot (`--usage-file`,
  exit 0/1/2/130), `chat -p --stream`, `run --stream`, `/history`,
  `/save`, `/branch`, `/resume`, `/snapshot`, `/profile`, `/agents`,
  `/bg`, `/rewind`, `/undo`, `/retry`, `/title`, `/persona`, `/insights
  [days]`, shell mode `!cmd`, config edit, update channels
  (`stable`/`canary`).
- Media and browser: `vision`, `generate_image`, `edit_image`,
  `transcribe_audio`, `speak_text`, persistent CDP browser sessions
  (navigate/text/screenshot/evaluate/click/type) plus legacy headless
  dump/screenshot; native Gemini provider.
- Low-memory builds: `lowmem` profile + `scripts/build-lowmem.sh`,
  trimmed tokio/chrono features, universal `install.sh` that detects
  the install dir, updates PATH, and builds from source on Termux.
- Docs: PARITY, CONFIG, PROVIDERS, MCP, GATEWAY, TESTING, AUTOMATION,
  BRAINSTORM, FOLLOWUPS, ROADMAP refreshed; Dockerfile + GHCR release
  image.

### Fixed

- Windows startup stack overflow (top-level future) by running the CLI
  on a 128 MiB-stack worker thread.
- Headless SIGINT registration now synchronous, so a signal right after
  `run.start` still emits `run.cancelled` with exit 130.
- Bundle path validation rejects leading-slash entries on Windows.
- Email multipart bodies prefer the text/plain part; DuckDuckGo parsers
  are independent per markup variant.

## 0.13.0 — 2026-12-16

### Added

- Hermes-parity surfaces, all in Rust: native Gemini provider
  (`kind: "gemini"`, buffered + SSE streaming, presets for `gemini`);
  terminal backends `docker`/`ssh` beside `local`
  (`security.terminal_backend`); media tools `vision`, `generate_image`,
  `transcribe_audio`, `speak_text` against the active OpenAI-compatible
  endpoint (`media.*` config); a `browser` tool driving a local headless
  Chromium (DOM text / screenshot); MCP Streamable HTTP transport
  (`transport: "http"`, JSON or SSE response bodies, session-id replay).
- Messaging channels: `d-agent channels telegram` (Bot API long-poll,
  per-chat durable sessions, `/new` `/status` `/help` `/stop`, optional
  `channels.telegram_allowed_chats`) and `d-agent channels webhook`
  (generic `POST /webhook`, optional `x-d-agent-token`). The HTTP gateway
  also serves a minimal browser chat UI at `/ui`.
- Personalities: `personalities/<name>.md` per profile, selected with
  `d-agent personality set|list|show|unset` or `/personality` in the REPL
  and TUI; appended to the stable prompt tier for new sessions.
- `d-agent setup` (flags or terminal prompts, `--test` verifies the
  provider), `d-agent import-agent openclaw|claude-code|codex|cursor`
  (dry-run plan by default, `--apply` copies SOUL/memory/skills,
  `--migrate-secrets` copies allowlisted `.env` keys only), and
  `d-agent update` (checks the latest GitHub release; `--apply` runs the
  installer).
- `d-agent run --stream` (answer tokens to stdout as they arrive),
  `skills install <url|file|dir>`, `sessions export --format trajectory`
  (JSONL training trajectories), and an approval audit log
  (`logs/approvals.jsonl`, `security.approval_audit`).
- Channels: Discord gateway bot and Slack Socket Mode adapters
  (`d-agent channels discord|slack`, per-channel durable sessions,
  image intake), Telegram voice-note transcription and photo/document
  intake, and cron result delivery (`cron add --deliver
  telegram:<chat>|webhook:<url>`). TUI transcript rendering is cached
  across keystrokes by entry revision.
- Browser CDP mode: persistent per-agent Chromium sessions
  (`action=navigate|text|screenshot|evaluate|click|type`, optional
  `media.browser_cdp_url`), profile bundles
  (`d-agent bundle export|import`, stored-zip, secrets stripped,
  dry-run import), and subagent routing
  (`agent.delegate_provider`/`delegate_model`).
- WhatsApp Cloud API channel (`d-agent channels whatsapp`, HMAC-SHA256
  verified webhooks, voice/image intake), an agent-facing `cron` tool,
  5-field cron expressions (`cron add --cron`), `edit_image` media tool,
  `sessions export-all` trajectory batches, `insights --days`,
  `/undo` + `/retry` + `/usage` in the REPL and TUI, and the `cron` tool.
- Gateway: upstream `/v1/models` passthrough (per wire format),
  `DELETE /v1/sessions/{id}`, image_url message parts saved for the
  vision tool, and the browser UI now resumes its session across reloads.
- Provider presets for xAI, Mistral, Groq and Together (plus env
  auto-detection), `tools --enable/--disable` persisted config,
  `doctor --fix` (dirs, bundled skills, VACUUM, stale cron locks),
  `d-agent claw migrate` alias, and a GHCR container-image release job.
- `provider models` (upstream model listing), gateway session
  transcripts (`GET /v1/sessions/{id}/messages`), `chat -p --stream`,
  `/title` session renaming, opt-in `agent.auto_title`, and
  `update --channel canary` (newest prerelease).
- `sessions recall` (cross-session FTS + model summary), `sessions
  rewind --at N` with `/rewind` in REPL/TUI, `skills search`,
  `memory search`, gateway transcript endpoint tests, and
  `GET /v1/sessions/{id}/messages`.
- Email channel (`d-agent channels email`): IMAP polling with
  RFC2047/quoted-printable/base64 decoding, per-sender sessions, and
  SMTP replies (implicit TLS off-loopback, AUTH LOGIN).
- `notify` tool (Termux/notify-send/osascript), insights cost estimates
  when `limits.price_usd_per_mtok` is configured, gateway upstream-model
  passthrough tests, TUI click-to-cursor in the input box, and a session
  picker in the gateway web UI.
- Gateway `/v1/embeddings` passthrough, `session_search` optional
  model summarization, MCP resources (`__list_resources` /
  `__read_resource` synthetic tools over stdio and HTTP), and Telegram
  voice-in/voice-out replies via the TTS endpoint.
- `config edit` ($VISUAL/$EDITOR with validation), `sessions rename`,
  and `-` stdin prompts for `run`/`chat -p` (piping).
- Graceful SIGTERM shutdown for `gateway` and `cron daemon` (pidfile
  cleanup under systemd), `channels status` credential report,
  `d-agent profiles` listing, and `sessions stats` token totals.
- Gateway audio passthrough (`/v1/audio/transcriptions`,
  `/v1/audio/speech`) and a `doctor` terminal-backend check
  (docker/ssh binary presence).
- Prometheus text format for the gateway `/metrics` endpoint
  (`?format=prometheus` or `Accept: text/plain`).
- Telegram gateway maturity: Markdown->HTML auto render (code spans,
  bold/italic/strike, links, headings, blockquotes, tables/task lists in
  <pre>), parse_mode auto|html|markdown|none with plain-text fallback,
  refresh-loop typing indicator, link-preview control, emoji reactions,
  reply threading per `reply_to_mode`, voice replies (voice-in ->
  voice-out) with `/voice on|off|tts`, footer toggle, rich-message
  attempt (sendRichMessage) with HTML fallback, 4k chunking with
  FloodWait-aware retry, and webhook mode (setWebhook + secret header
  verification) alongside long polling.
- Telegram slash surface grew to ~40 commands via one registry:
  /start /help /commands (paginated) /new /status /usage /whoami
  /version /ping /model /providers /compress /rollback /rewind /undo
  /retry /stop /memory /skills /skill /tools /voice /footer /yolo /busy
  /diff /set_home /reload_mcp /curator /system /persona /temp /reasoning
  /fast /imagine /search /logs /title /pair /topic /broadcast, plus
  custom command files and /<skill> shortcuts. Admin tiering
  (telegram_admin_users / telegram_user_commands), DM pairing codes,
  per-chat overrides (model/provider/temperature/system/persona/yolo),
  setMyCommands registration, and forum-topic session isolation.
- Provider resilience: retries raised to 2 with exponential backoff that
  honors server retry hints, empty/truncated (finish_reason length)
  answers retried with a doubled token budget (capped 32k), streaming
  fallback to buffered, and an actionable final error that keeps the
  gateway/channel loops alive instead of dying.
- Telegram E2E test against a fake Bot API (`tests/telegram_mock.rs`)
  proving setMyCommands registration, inline typing action, and an
  HTML-rendered /status reply; `D_AGENT_TELEGRAM_API` points the
  channel at a local Bot API server or test double.
- Telegram completion pass: sticker intake with a vision-generated
  description cache (`sticker_cache.json`, file_unique_id keyed, animated
  placeholders), native `sendMessageDraft` streaming for private chats
  with automatic edit fallback, tool progress lines in the streamed
  placeholder, and `channels pairing list|approve|revoke|clear` for DM
  approvals. Gateway writes `gateway_state.json` and fires
  `hooks.gateway_start` on startup; channels gained the same hook.
- `send_message` tool (agent can post to `telegram:<chat_id>` or a
  webhook with the same HTML rendering/chunking), group
  `telegram_require_mention` gate (getMe username, @mention or
  reply-to-bot), and `channels.telegram_api_base` for local Bot API
  servers/tests.
- Forum-topic skill bindings (`channels.telegram_topic_skills`): a
  message in a bound chat/thread preloads that skill before the turn;
  `channels directory` writes `channel_directory.json` (known chats,
  threads, session ids, titles) for scripts and send targets.
- DM pairing hardening: five failed `/pair` attempts lock the caller
  out for five minutes (state persisted in channels.json).
- Queue-clearing follow-ups: `d-agent docs search` over embedded docs,
  a cached repo symbol map (`symbols` tool + `d-agent symbols` CLI),
  session token/cost budgets (`limits.max_tokens_per_session`,
  `max_cost_usd_per_session` with `price_usd_per_mtok` estimates),
  gateway per-token cumulative caps (`gateway --token-cap`), `--pidfile`
  with clean Ctrl+C shutdown for `gateway` and `cron daemon`, skill
  confidence decay (recorded failures multiply ranking score down), and
  review journal events recording the triggering user turn.
- Universal installer: `install.sh` detects the install directory
  (override, `$XDG_BIN_HOME`, `~/.local/bin`, first writable `$PATH`
  entry, `$CARGO_HOME/bin`) instead of hardcoding one, appends the PATH
  export to the detected shell rc file when needed, links into the first
  writable `$PATH` entry, and can install a prebuilt binary via
  `D_AGENT_BINARY`.
- Low-memory builds: `lowmem` Cargo profile + `scripts/build-lowmem.sh`
  (job-capped, no debuginfo/incremental), trimmed dev/release profiles,
  tokio feature trim, and a `Dockerfile` for container installs.

## 0.12.0 — unreleased

### Added

- `seq` and `call_id` in the headless JSONL stream: every line carries a
  1-based `seq` in line order, and `tool.start`, `tool.output`, `tool.end` and
  `approval.denied` carry the provider's `call_id` so one tool call can be
  paired unambiguously. Both are additive to schema 1.
- `run.cancelled` terminal event: SIGINT and SIGTERM end `run --jsonl` with one
  validated terminal event instead of a truncated stream, exiting `130` and
  `143`. No `run.end` follows.
- Immutable schema URLs: schema 1 of both machine outputs is published under
  `docs/schema/1/`, with `$id` pointing there, so consumers can pin it. The
  files under `docs/` stay identical and track the newest version.
- Project site installer: `https://dikaofcx.github.io/d-agent/install.sh`
  downloads the prebuilt release archive and checks `SHA256SUMS`. No Rust
  toolchain or cargo needed.
- TUI approval modal: dangerous tools (and write approvals) now block on a centered modal
  that shows the exact action. `y`/`Enter` approves, `n`/`Esc` denies, `Ctrl+C` denies and
  cancels the turn, and an unanswered request is denied after five minutes. The TUI no longer
  refuses every dangerous action outright.
- `download_file` tool: streams a URL to disk with a 25 MiB cap (`max_bytes`), writes parent
  directories, reports bytes and content type, and asks for approval first. `web_fetch` still
  returns text; this is for PDFs, screenshots and archives.
- Cron overlap lock: each job takes a pid/timestamp lock under `<home>/locks/cron/`, so a
  daemon tick or a manual run cannot start the same job twice. Stale locks older than six
  hours are reclaimed.
- Headless event stream: `d-agent run --jsonl` prints one typed JSON object per
  line (`run.start`, `turn.start`/`turn.end`, `tool.start`/`tool.end`,
  `approval.denied`, `status`, `learning`, `error`,
  `run.end`) with schema version 1 and session ids. Exit codes are stable: `0`
  finished, `1` failed, `2` bad usage, `3` approvals denied. `--json` is
  unchanged and conflicts with `--jsonl`. See
  [docs/HEADLESS.md](docs/HEADLESS.md).
- `tool.output` events: `run --jsonl` now writes terminal output as it arrives
  (stdout and stderr chunks between `tool.start` and `tool.end`, capped at
  65,536 characters per call), so a long command is visible in CI logs while it
  runs. Interactive front ends are unchanged.
- Published JSON Schema for both machine outputs: the headless stream
  (`docs/headless-events.schema.json`, schema 1) and the `run --json` result
  (`docs/run-json.schema.json`). CI validates them in `tests/headless_schema.rs`
  against a real run, a failure stream, the notice events and a `--json`
  payload. A CI job also runs the composite action against `v0.12.0` on Linux,
  macOS and Windows so a broken release asset fails before the next release.
- Composite GitHub Action (`action.yml`) that downloads the matching release,
  runs a prompt headlessly, writes `events.jsonl` and exposes `exit-code`,
  `events`, `session-id`, `status` and `text`. A release workflow builds the
  per-target archives it downloads.

## 0.11.0 — 2026-12-06

### Added

- Project site at <https://dikaofcx.github.io/d-agent/>: a Vite + React + TypeScript
  landing page on ThreeUI (`DimensionalField`, `BrandOrbs`, `ConnectivityGraph`,
  `GradientBeamCta`) with the previous policy pages kept as static files under
  `/legal/`, deployed by `.github/workflows/pages.yml`. Every claim on the page
  points at the file that supports it.

## 0.10.0 — 2026-12-06

### Added

- TUI input: bracketed paste (one event, CRLF normalized, 100k character cap,
  single undo step), undo/redo (`Ctrl+Z` / `Ctrl+Y`) with typing-run grouping,
  and kill-line editing (`Ctrl+K`, `Ctrl+U`).

## 0.9.0 — 2026-12-06

### Changed

- Turns are journaled. The first user message and an open `turn_journal` marker
  commit together; the turn metric, its learning events and the completion
  marker commit together at the end. Opening a database rolls back a turn that
  never completed, so a crash cannot leave an orphaned user message in history.

### Fixed

- A stale open marker from an older turn no longer risks deleting newer work;
  only the newest open turn is rolled back, older markers are just closed.

## 0.8.0 — 2026-12-06

### Added

- `gateway --rate-limit N`: per-client fixed window (60 s) on chat completions,
  returning `429` with `Retry-After`. `0` keeps it disabled. `/metrics` reports
  the configured limit.

## 0.7.0 — 2026-12-06

### Added

- `limits.max_tokens_per_turn` (env `D_AGENT_MAX_TOKENS_PER_TURN`): stop a turn
  once prompt + completion tokens cross the budget. The session is saved, so
  raising the limit and resuming continues normally.

### Fixed

- The provider chain reported the first provider's context window; it now
  reports the smallest window in the chain, so a fallback to a smaller model
  cannot overflow the context after failover.

## 0.6.1 — 2026-12-06

### Fixed

- `list_dir` reports a symlink to a directory as `link … name@` instead of a
  plain directory, and no longer sorts it with directories.
- `system_info` printed `shell:` twice when `SHELL` was set; environment values
  now use `env_<name>` keys, and a test asserts every key appears once.

## 0.6.0 — 2026-12-06

### Added

- `git_status` and `git_diff` read-only tools: branch, porcelain changes, and
  capped staged/unstaged diffs without a shell or pager.
- `d-agent completion <bash|zsh|fish|powershell>` prints a completion script
  generated from the live command tree.
- `d-agent sessions gc [--days N] [--keep N] [--dry-run] [--json]` prunes old
  sessions with their messages, turn metrics, learning events and todos.
  `--days 0` removes everything except the newest `--keep` sessions.
- `docs/FOLLOWUPS.md`: ranked follow-up work with rationale and scope.

### Fixed

- `sessions delete` now also removes turn metrics and learning events, and
  clears `parent_id` on forks of the deleted session instead of leaving
  dangling references.

## 0.5.0 — 2026-12-06

### Added

- `list_dir` read-only tool: one directory with type, size and modification
  time, directories first, dotfiles opt-in, bounded entry count.
- `system_info` read-only tool and a `platform` line in `doctor`: OS, arch,
  shell, Termux flag, CPU count, working/home/temp directories. The agent no
  longer guesses the platform from an error string.
- Two bundled skills, `cross-platform-cli` and `performance-profiling` (eight
  total): shell fallbacks, path/encoding rules, Termux storage, measurement
  discipline and honest speedup reporting.

### Changed

- Shell-backed tools (`terminal`, background processes) pick `bash -lc` when
  bash exists and fall back to `sh -c`, so Alpine/minimal images and Termux
  setups without bash work. Windows keeps PowerShell.
- TUI: `Ctrl+C` cancels the running turn instead of waiting; the footer says
  so. Slash commands that need the agent lock are refused while busy.

### Performance

- `insights` aggregates review tokens in SQLite with `json_extract` instead of
  parsing every review payload in Rust.
- TUI transcript is bounded to 400 entries, scroll paging clamps to the real
  wrapped-line count, and input height/cursor follow display width (CJK and
  emoji take two columns).

### Fixed

- TUI cursor drifted inside wide characters and long wrapped lines.
- PageDown turned on follow mode before reaching the bottom of a wrapped
  transcript.
- `/tools` froze the interface while a turn held the agent lock.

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
- `d-agent sessions fork <id> [--at N] [--title …] [--json]`: copy a message
  prefix into a child session for trying another model or prompt.
- `d-agent gateway --live-stream`: forward provider deltas as SSE chunks while
  the turn runs, with a single-chunk fallback for non-streaming providers.
- Review token cost in `insights` and the HTML report (`review_prompt_tokens`,
  `review_completion_tokens`), plus an MCP command check in `doctor`.
- `d-agent run --json` prints the finished turn (text, session id, usage,
  provider/model, duration and learning outcome) for scripts.
- `d-agent sessions export --format html` writes one self-contained transcript
  page with escaped content and a dark-mode stylesheet.
- `d-agent insights --json` for the same counters in scripts and dashboards.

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
