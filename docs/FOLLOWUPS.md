# Ranked follow-ups

Ranked by value per unit of risk. "Shipped" means it is in this tree with a
test; the rest are proposals with a scope estimate, not promises.

| # | Item | Why it matters | Rough scope | Status |
| --- | --- | --- | --- | --- |
| 1 | TUI approval dialog | The TUI denies dangerous commands, so users drop to the CLI mid-task. A modal that shows the command and accepts y/n closes the biggest workflow hole. | large: new widget, approval channel into the tool context, tests via a scripted backend | **shipped 0.12.0** |
| 2 | Turn budget guard | One runaway loop can spend a lot of tokens. A per-turn and per-session cap (`--max-tokens`, `--max-cost`, config defaults) that stops cleanly with a notice is cheap insurance. | medium: usage accounting already exists, add checks in the agent loop and CLI flags | **shipped 0.7.0 (per-turn), completed 0.13.0 (session cap + cost estimate)** |
| 3 | Gateway rate limit | `--token` exists, but nothing slows repeated guesses or a noisy client. A small per-IP token bucket returning `429` and `Retry-After` is a few lines next to the existing semaphore. | small/medium: state map with timestamps, tests for the 429 path | **shipped 0.8.0** |
| 4 | Structured git tools | `git diff` through the terminal depends on shell quoting and a pager. Native `git_status`/`git_diff` with capped output give the agent reliable state before edits. | small: two read-only tools, no shell | **shipped 0.6.0** |
| 5 | Shell completions | Users retype subcommands and flags. Generated scripts for bash/zsh/fish/PowerShell cost almost nothing and make the CLI feel finished. | small: one command, four templates, one CLI test | **shipped 0.6.0** |
| 6 | Session GC | `state.db` grows forever; messages, turn metrics and learning events are kept per session. Age- and keep-based pruning with `--dry-run` keeps installs healthy. | small: one store method plus CLI flags; also fixes `delete_session` leaks | **shipped 0.6.0** |
| 7 | `download_file` | `web_fetch` returns text. Screenshots, PDFs and archives need a bounded binary download with a size cap and approval, instead of shelling out to curl. | medium: streaming write, content-length cap, approval prompt, tests with a local server | **shipped 0.12.0** |
| 8 | Cron overlap lock | A slow job plus a short schedule runs the same task twice. A PID/timestamp lock file per job, with stale-lock recovery, prevents duplicate turns. | small: lock helper, daemon check, test with a fake clock | **shipped 0.12.0** |
| 9 | Windows CI | Platform claims are only as good as the last run. A GitHub Actions matrix (ubuntu, windows, macos) running fmt/clippy/test makes regressions visible. | small: workflow file; no code change expected | **shipped** (`.github/workflows/ci.yml` matrix) |
| 10 | `run --stream` | Scripts wait for the whole answer. Streaming stdout while the turn runs improves perceived latency and enables piping. | medium: reuse gateway's delta callbacks, terminal-safe chunking | **shipped 0.13.0** (`run --stream`) |
| 11 | Provider-aware context window | The chain reports the first provider's window; a fallback with a smaller window can overflow after failover. Take the minimum across the chain. | small: change one getter, add a test with two fake providers | **shipped 0.7.0** |
| 12 | Repo symbol map | `search_files` finds text, not definitions. A cached symbol index would cut exploration turns in large repos. | medium: regex declaration index (no parser dep), fingerprint cache, `symbols` tool + CLI | **shipped 0.13.0** |
| 13 | Approval audit log | Approvals and denials are invisible after the fact. Appending them to a JSONL file (command, decision, session) makes incidents reviewable. | small: hook in `ToolContext::approve`, JSONL under `logs/` | **shipped 0.13.0** |
| 14 | Offline docs search | `d-agent docs search <term>` over the bundled docs beats making the model re-read Markdown. | small: docs embedded at compile time (`include_str!`), scored line search | **shipped 0.13.0** |
| 16 | TUI paste, undo, kill-line | A large paste arrived as a burst of key events and `Ctrl+Z` did nothing, which makes long prompts painful to edit. Bracketed paste plus an undo stack fixes it. | small: input state machine, no new dependency | **shipped 0.10.0** |
| 15 | Crash-safe turn journal | Messages, metrics and learning events were separate writes, so a crash could strand a user message with no answer. A journal marker with rollback on open fixes the orphan case. | small/medium: schema, begin/complete methods, recovery test | **shipped 0.9.0** |

## How this list was chosen

- Pain first: anything that blocks a normal workflow (approvals) or risks money
  (budget) outranks polish.
- Reuse: items that ride existing machinery (usage counters, semaphore,
  session store) come before new subsystems.
- Each shipped item had a test that fails without it; each proposed item names
  the test it would need before shipping.
