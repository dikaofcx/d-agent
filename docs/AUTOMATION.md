# Automation, reports and streaming

Three things turn D Agent from a chat window into a harness that keeps working
without you: scheduled prompts, a report you can hand to someone, and answers
that appear as they are written.

## Scheduled prompts (`d-agent cron`)

A cron job is a prompt plus a schedule. Jobs are stored per profile in
`$D_AGENT_HOME/cron.json` (or `profiles/<name>/cron.json`), so two profiles never
share a schedule.

```bash
# Every two hours, in this repository
d-agent cron add review --prompt "check the diff for regressions" --every 7200

# Once a day at 02:30 local time, against another checkout
d-agent cron add nightly --prompt "run the full test suite and summarize failures" \
  --at 02:30 --cwd ~/src/project

d-agent cron list          # schedule, state, next run, last result
d-agent cron disable review
d-agent cron enable review
d-agent cron run nightly   # fire once now, ignoring the schedule
d-agent cron remove review
```

`--every`, `--at` and `--cron` are mutually exclusive. `--at` takes 24-hour
`HH:MM` in the machine's local timezone; a daily job fires once per day even
if the scheduler was down when its window opened. `--cron` takes a standard
five-field expression (`minute hour day-of-month month day-of-week`, with
`*`, lists, ranges and steps; weekday mornings: `--cron "0 9 * * 1-5"`).
Cron-expression jobs fire only inside their matching minute. `--cwd` pins
the working directory, so a job keeps operating on the repository it was
created for. `--deliver telegram:<chat_id>|webhook:<url>` posts each run's
answer to that target. The agent can also manage jobs itself with the
`cron` tool (`list`/`add`/`remove`/`enable`/`disable`/`run`).

### Running the schedule

```bash
d-agent cron tick      # run everything that is due, then exit (for system cron)
d-agent cron daemon    # check every 60s forever (--interval 300 to change)
```

`tick` is designed for an external scheduler:

```cron
# crontab -e
*/5 * * * * /usr/local/bin/d-agent cron tick >> ~/.d-agent/logs/cron.log 2>&1
```

`daemon` is for a laptop or a container:

```bash
d-agent cron daemon --interval 60
```

A scheduled run is a normal agent turn: the same tools, the same session store,
the same automatic learning review. The turn is persisted as a session titled
`cron: <job>`, the result is written to `cron.json` (`last_run`, `last_status`,
`last_session`), and a `cron_run` (or `cron_error`) event lands in the learning
journal, so `d-agent journey` shows unattended work next to interactive work.

Each job holds a pid/timestamp lock in `$D_AGENT_HOME/locks/cron/` while it runs, so a
daemon tick and a manual `cron run` cannot start the same job twice. A lock older than six
hours is treated as stale and reclaimed.

Approval-required commands are refused in an unattended run. Use `--yolo` on the daemon only
in a trusted workspace.

Both `cron daemon` and `gateway` stop when their terminal closes. Install them as
a service when they must survive logout.

**systemd (Linux, user unit):**

```ini
# ~/.config/systemd/user/d-agent-cron.service
[Unit]
Description=D Agent cron daemon
After=network-online.target

[Service]
ExecStart=%h/.cargo/bin/d-agent cron daemon --interval 60
Restart=on-failure
RestartSec=10

[Install]
WantedBy=default.target
```

```bash
systemctl --user daemon-reload
systemctl --user enable --now d-agent-cron.service
journalctl --user -u d-agent-cron -f
```

For the gateway, use the same unit shape with
`ExecStart=%h/.cargo/bin/d-agent gateway --port 8642` and put
`Environment=D_AGENT_GATEWAY_TOKEN=…` in the `[Service]` section (or an
`EnvironmentFile=` that only your user can read).

**launchd (macOS):**

```xml
<!-- ~/Library/LaunchAgents/dev.d-agent.cron.plist -->
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN"
  "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>dev.d-agent.cron</string>
  <key>ProgramArguments</key>
  <array>
    <string>/usr/local/bin/d-agent</string>
    <string>cron</string><string>daemon</string>
    <string>--interval</string><string>60</string>
  </array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>StandardOutPath</key><string>/tmp/d-agent-cron.log</string>
  <key>StandardErrorPath</key><string>/tmp/d-agent-cron.err</string>
</dict>
</plist>
```

```bash
launchctl load ~/Library/LaunchAgents/dev.d-agent.cron.plist
```

Both units run as your user, so they read the same profile, memory, skills and
session database as your terminal.

## HTML report (`d-agent report`)

```bash
d-agent report                          # writes d-agent-report.html
d-agent report --out ~/reports/week.html
d-agent report --json                   # machine-readable insights instead
```

The file is one self-contained page: no JavaScript, no web fonts, no network.
It contains usage totals, the most-used skills with a reliability bar, recent
sessions and the latest learning-journal entries. Open it directly, print it to
PDF, or attach it to a review.

## Streaming

Assistant text arrives as it is generated instead of after the whole answer is
finished:

- **OpenAI-compatible** endpoints stream `chat.completion.chunk` events, including
  partial tool-call arguments, which are joined back into one call.
- **Anthropic** endpoints stream `content_block_delta` events, including
  `input_json_delta` fragments for tool use.
- Providers that reject streaming (HTTP 400/422/501) or ignore `stream: true`
  and answer with plain JSON fall back automatically to a buffered request, so a
  gateway that does not support SSE keeps working.
- Retries and fallbacks are buffered. Only the first attempt streams, so a
  half-printed answer is never printed twice.

Surfaces: the CLI prints deltas as they arrive (`d-agent run`, `d-agent chat`)
and the TUI renders the finished answer as before. The HTTP gateway sends
transport-level SSE by default; `d-agent gateway --live-stream` forwards the same
deltas while the turn runs. Both shapes are documented in [GATEWAY.md](GATEWAY.md).

Streaming is transport only: it never changes tool execution, approvals,
persistence or the learning loop.
