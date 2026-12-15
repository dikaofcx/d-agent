# Brainstorm: what is still missing

Written after 0.4, refreshed at 0.13. Most items below have shipped; the
remainders are marked as such. The rule stays the same: a surface ships
with tests or it is not on this page.

## 1. Platform truth (Linux, Termux, Windows)

| Problem | Why it hurts | Shape |
| --- | --- | --- |
| `bash -lc` is hardcoded for shell tools | Alpine, minimal containers and some Termux setups have `sh`/`ash`, not bash; Windows needs PowerShell | one `shell_command_line()` helper: bash when found, otherwise `sh -c`; PowerShell on Windows |
| Wide characters (CJK, emoji) misplace the TUI cursor | cursor lands inside the glyph; editing feels broken | display-width function, no new dependency |
| Long turns cannot be cancelled in the TUI | Ctrl+C only waits, so a stuck provider pins the interface | keep the turn `JoinHandle`, abort on Ctrl+C, clean state |
| Slash commands lock the agent while a turn runs | `/tools`, `/skill` freeze the whole UI until the turn ends | refuse agent-mutating commands while busy, read tool lists without the lock |
| No platform line in `doctor` | bug reports start with guessing | OS, arch, Termux flag, shell, CPU count |

## 2. Performance

- **TUI transcript rebuild** — every keypress rebuilds every wrapped line.
  Cache the rendered lines keyed by a revision counter and width.
- **`insights` review tokens** — currently parses every review detail string in
  Rust; `json_extract` in SQL aggregates in one pass.
- **Input height** — `lines().count()` ignores wrapping, so a long single line
  renders a one-row editor with a hidden cursor.
- **Scroll clamp** — PageDown compared against entry count, not wrapped line
  count, so "follow" turns on early.

## 3. Missing tools

| Tool | Gap it closes |
| --- | --- |
| `list_dir` | `search_files` finds patterns; there is no cheap "what is here, how big, how new" |
| `system_info` | the agent guesses the platform from error text instead of asking |
| `download_file` | `web_fetch` returns text; binary downloads need shell + curl (later, needs approval design) |
| `git_diff` | shell works but a structured diff would let the reviewer reason about changes (later) |

## 4. Missing skills

- `cross-platform-cli`: shell selection, path separators, line endings, Termux
  storage permissions, Windows quoting. Every harness bug on a new OS repeats
  these.
- `performance-profiling`: measure first, then narrow: `hyperfine`, `perf`,
  `cargo flamegraph`, query plans, allocation counts, and how to report a
  speedup honestly.

## 5. Shipped since this was written (0.13)

- **Sandbox**: `security.terminal_backend = "docker"` runs terminal
  commands in throwaway containers; `ssh` runs them remotely. Off by
  default; the approval policy remains the boundary for `local`.
- **Multi-platform gateway**: Telegram, Discord, Slack (Socket Mode),
  WhatsApp and email channels plus a generic webhook (`d-agent channels`).
- **Web UI**: minimal chat page at the gateway's `/ui`.
- **Voice/images**: `vision`, `generate_image`, `edit_image`,
  `transcribe_audio`, `speak_text` tools; voice notes in Telegram and
  WhatsApp are transcribed, Telegram replies can be spoken.
- **Sync**: profile bundles (`d-agent bundle export|import`); sessions
  move via `sessions export` / trajectory batches. Live multi-machine
  sync and Signal remain open.

## Acceptance

1. Each item above has an offline test or a command that shows the behavior.
2. `cargo fmt`, `clippy -D warnings`, `cargo test --all`, locked release build.
3. Docs change in the same commit as the code.
