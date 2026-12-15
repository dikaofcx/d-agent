# Testing and verification

D Agent is tested at three levels:

1. **Unit tests** beside modules (`cargo test --lib`).
2. **Real HTTP gateway tests** against a mock OpenAI-compatible server on an ephemeral port.
3. **CLI integration tests** that execute the compiled binary with an isolated home directory.

The default suite is offline: no API key, no network, no local inference server.

## Commands

```bash
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test --all
cargo build --release --locked
```

Low-memory builds (Termux/Android, 2-4 GiB hosts): the `lowmem` profile
(`opt-level = "s"`, thin LTO, 16 codegen units, no debuginfo/incremental) plus a
job cap keeps peak RSS and `target/` size down:

```bash
JOBS=2 ./scripts/build-lowmem.sh   # binary: target/lowmem/d-agent
```

`Cargo.toml` also trims dev builds (`debug = false`, incremental off) and
the release profile (`codegen-units = 16`, fat LTO) so plain
`cargo build --release` stays cheaper than the old `codegen-units = 1` +
thin-LTO setup on constrained machines.

Focused areas:

```bash
cargo test config::      # JSON, migration, dotted keys, validation
cargo test provider::    # auth headers, adapters, chain behavior
cargo test agent::       # turn loop, tool round trip, frozen prompt, review
cargo test gateway::     # real HTTP + mock provider + SSE + sessions
cargo test --lib tui::   # TUI editor state and non-TTY guard
cargo test --test cli    # compiled-binary behavior
```

## Feature matrix

| Feature | Automated coverage |
| --- | --- |
| JSON config round trip | `config` unit tests, `json_config_is_canonical` |
| Legacy TOML to JSON migration | config unit tests with a temp home |
| Dotted `config get/set` | config unit tests, CLI test |
| Provider add/list/remove | `provider_add_list_and_remove` |
| Universal auth styles and headers | `provider` unit tests |
| Runtime key never serialized | config round-trip test |
| OpenAI adapter request/response | provider tests and mock gateway |
| Anthropic adapter translation | provider unit tests |
| Gemini adapter translation | provider unit tests |
| Terminal backends (docker/ssh argv) | `tools::terminal` unit tests |
| Media base64/multipart helpers | `tools::media` unit tests |
| MCP HTTP transport | raw-socket fake server in `mcp` tests |
| Channels state/chunking | `channels` unit tests |
| Personality/setup/import/skills install | CLI integration tests |
| Trajectory export | `export` unit tests |
| Agent loop and tool calls | `agent` tests with scripted provider |
| Frozen prompt across memory writes | `agent` tests |
| Parallel read-only tools | tool registry unit tests |
| Memory budgets and atomic batches | memory unit tests |
| Skill disclosure and read-before-write | skills unit tests |
| Learning review and journal | `agent` and learning unit tests |
| Session persistence/search/resume | session unit tests, CLI tests |
| FTS5 detection and LIKE fallback | session unit tests |
| Context compression | agent unit tests |
| Lifecycle hooks and timeout handling | `hooks` unit tests |
| Hook config validation | config unit tests |
| Custom slash command discovery/expansion | `commands` unit tests |
| Session export Markdown/JSON | `export` unit tests, `sessions_export_rejects_unknown_session` |
| Background process start/output/kill | `tools::process` unit tests |
| Cron schedule math and job store | `cron` unit tests, `cron_add_list_pause_and_remove` |
| HTML report rendering and escaping | `report` unit tests, `report_writes_a_self_contained_dashboard` |
| Provider SSE streaming | `provider::openai::stream_tests` against a local SSE server |
| Agent delta wiring | `agent::tests::streamed_deltas_reach_callbacks` |
| CLI help/version/doctor | `tests/cli.rs` |
| CLI memory and skill workflows | `tests/cli.rs` |
| TUI non-TTY guard | `tui_requires_an_interactive_terminal` |
| TUI editor, history, palette | `src/tui.rs` unit tests |
| Gateway health/auth/models | `gateway_health_auth_chat_and_sessions` |
| Gateway chat + session reuse | same test |
| Per-session serialization | `serializes_requests_for_the_same_session` |
| Gateway SSE `[DONE]` | `gateway_streams_sse_and_rejects_bad_auth` |
| Stateless prompt folding | `stateless_prompt_includes_prior_turns` |

## What the tests do not cover

The default suite does not call a real provider, a real third-party gateway or a real terminal
emulator. Those are integration checks, not unit-test substitutes. In particular:

- The TUI rendering code is exercised by the compiler and by manual/pty smoke tests, not by a
  snapshot suite. The editor state machine and command matching have unit tests.
- Gateway SSE is transport-level; there is no token-streaming assertion because the provider adapter
  does not stream.
- Provider adapters are tested against local mock HTTP servers, not every vendor.
- The Anthropic SSE path has no HTTP-level test double yet; only the OpenAI SSE
  parser is exercised end to end. Both share the same `SseBuffer` and fall back to
  a buffered request when an endpoint rejects streaming.
- Cron execution (`cron tick` / `cron run`) needs a provider, so only the schedule
  math, the store and the CLI surface are automated. Run one job against a local
  endpoint to check the unattended path.

## Optional live checks

These are intentionally outside `cargo test`; they cost tokens or need a local service. Never put a
real key in a command that is recorded in shell history or CI logs.

### 1. Provider

```bash
export LIVE_API_KEY=...
d-agent --provider live \
  --provider-kind openai \
  --endpoint http://127.0.0.1:8080/v1 \
  --api-key-env LIVE_API_KEY \
  --model your-model \
  --no-learning \
  run "Use the terminal tool to run exactly: pwd. Then reply LIVE_OK."
```

Expected: a tool call line, `LIVE_OK`, and the working directory. This verifies the real HTTP path,
tool execution, persistence and the provider response parser.

### 2. Gateway

```bash
export D_AGENT_GATEWAY_TOKEN=local-test
d-agent --provider live ... gateway --port 18642 &
curl -s http://127.0.0.1:18642/health
curl -s -H "Authorization: Bearer $D_AGENT_GATEWAY_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"model":"your-model","messages":[{"role":"user","content":"Reply GATEWAY_OK"}]}' \
  http://127.0.0.1:18642/v1/chat/completions
```

Also check `stream: true` ends with `[DONE]`, and reuse the returned session id to confirm the next
reply sees prior context.

### 3. TUI

Run `d-agent tui` in a real terminal. Send one prompt, check that tool lines and the final answer
render, scroll with PgUp/PgDn, open `/`, complete a command with Tab, and quit with Ctrl+C. Piping the
same command must fail with `requires an interactive terminal`.

## CI

`.github/workflows/ci.yml` runs a `ubuntu-latest` / `windows-latest` / `macos-latest` matrix on
every push and pull request. Each leg runs `cargo fmt --all -- --check`, clippy with warnings
denied and the full offline test suite; the Linux leg also builds the locked release binary.
`fail-fast` is off, so a Windows-only regression still reports the other platforms. No secrets
are configured in CI.

## Reproducing a bug

Include:

- `d-agent --version` and `rustc --version`;
- the subcommand/flags, with credentials removed;
- whether the provider is OpenAI-compatible or Anthropic-compatible;
- `d-agent doctor` output (redact paths if needed);
- the exact error text and the session id, if persistence is involved.

Open an issue at <https://github.com/dikaofcx/d-agent/issues>.


