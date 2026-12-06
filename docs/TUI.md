# Terminal UI

The TUI is a full-screen `ratatui` front end over `Agent::run_turn`. It uses the same provider,
tools, session store, memory, skills and learning reviewer as the CLI.

```bash
d-agent                          # bare command starts the TUI on a terminal
d-agent tui
d-agent tui --continue           # resume the most recent session
d-agent tui --resume <session-id>
d-agent --provider work tui      # choose a provider for this run
d-agent --yolo tui               # disable dangerous-command approval in a trusted workspace
d-agent --no-learning tui        # disable automatic review for this run
```

If stdin or stdout is not a terminal, the TUI exits with a clear error instead of emitting escape
codes into a pipe. Use `d-agent chat`, `d-agent run` or `d-agent gateway` for automation.

## Layout

```
┌ D Agent ───────────────────────────────────────────────────────────┐
│ D AGENT  work/qwen3-coder         ses_…  ~/src/project       ready │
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

The header shows the provider/model, session id, working directory and status. The transcript
contains user turns, assistant text, reasoning (if `ui.show_reasoning` is enabled), tool starts,
tool results, learning notices and errors. Assistant text streams as callbacks arrive; tool output
is truncated for display but remains complete in the session transcript.

## Keys

| Key | Action |
| --- | --- |
| `Enter` | send the message or run the command |
| `Shift+Enter`, `Alt+Enter` | insert a newline |
| `Tab` | complete the highlighted slash command |
| `↑` / `↓` | command selection when the palette is open, otherwise input history |
| `←` / `→` | move the cursor |
| `Home` / `End` | start/end of the current line |
| `Delete` / `Backspace` | edit |
| `PgUp` / `PgDn` | scroll the transcript |
| mouse wheel | scroll the transcript |
| `Esc` | dismiss the command palette |
| `Ctrl+Z` | undo the last edit run |
| `Ctrl+Y` | redo |
| `Ctrl+K` | kill from the cursor to the end of the line (newline when already there) |
| `Ctrl+U` | kill from the start of the line to the cursor |
| `Ctrl+C` | cancel the running turn; quit when idle |
| `Ctrl+D` | cancel the running turn; quit when idle |

When the palette is open, typing a complete command and pressing `Enter` runs it immediately; `Tab`
or `Enter` on a partial command fills it in.

Bracketed paste is enabled: pasting a block of text arrives as one event instead of a burst of key
presses, CRLF is normalized to `\n`, the whole paste is a single undo step, and anything beyond
100,000 characters is truncated rather than freezing the editor. Typing runs group into one undo
step; moving the cursor or running a kill starts a new one.

## Commands

| Command | Purpose |
| --- | --- |
| `/help` | show the command list |
| `/new` | start a fresh session with the current config |
| `/session <id>` | resume a specific session |
| `/sessions` | list recent sessions |
| `/model [provider/model]` | show or change model; a change starts a new session |
| `/memory` | show memory budgets and rendered contents |
| `/skills` | list installed skills |
| `/skill <name>` | load a skill into the live context |
| `/learn <topic>` | run a grounded skill-authoring turn |
| `/refine` | force a learning review |
| `/compact` | summarize older context |
| `/journey` | recent learning events |
| `/insights` | usage and learning totals |
| `/tools` | tools and toolsets |
| `/status` | session/model/cwd/status |
| `/exit` or `/quit` | quit |

A slash command that is not recognized is treated as a skill name, so `/systematic-debugging`
loads that skill. Unknown names show a hint instead of executing anything.

## Approvals and safety

The TUI is asynchronous: the agent turn runs in a tokio task while the UI keeps drawing. A tool that
needs approval sends a request to the same event loop and blocks until it is answered.

- A modal shows the exact action and accepts `y`/`Enter` to approve, `n`/`Esc` to deny. `Ctrl+C`
  denies and cancels the turn.
- An unanswered request is denied after five minutes, so a background job can never hang forever.
- Commands classified as dangerous under `security.approval_mode = "dangerous"`, file writes under
  `"all"` and memory/skill writes with `write_approval = true` all use the same modal.
- `--yolo`, or `security.approval_mode = "never"`, removes the approval requirement for this run.
- Every decision is shown in the transcript next to the action.

`Ctrl+C` aborts the in-flight turn and returns to the prompt. Messages written before the abort
are already persisted, so the session stays consistent; the unfinished assistant reply is not
saved. Slash commands that would take the agent lock (`/new`, `/session`, `/model`, `/skill`,
`/compact`, `/refine`) are refused while a turn runs, so the interface never blocks on the lock.
`/tools` builds its own read-only registry instead of waiting for the agent.

## Persistence

- Messages are persisted exactly like CLI messages, so `d-agent sessions show <id>` and
  `d-agent sessions search` see TUI sessions.
- `/model` and `/new` create a new session; `/session` resumes an existing one.
- The transcript is bounded in memory (older entries are dropped from the view, not from SQLite).
- Thinking/reasoning is displayed only when the provider returns it and `ui.show_reasoning` is on.

## Tests

`src/tui.rs` unit tests cover Unicode cursor editing, multiline navigation, history, command-prefix
matching and the non-TTY guard. The compiled-binary test `tui_requires_an_interactive_terminal`
verifies that piping the TUI fails cleanly. Rendering itself is exercised manually with the same
agent callback stream; the TUI contains no separate business logic that bypasses the agent.
