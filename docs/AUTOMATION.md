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

`--every` and `--at` are mutually exclusive. `--at` takes 24-hour `HH:MM` in the
machine's local timezone; a daily job fires once per day even if the scheduler
was down when its window opened. `--cwd` pins the working directory, so a job
keeps operating on the repository it was created for.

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

Approval-required commands are refused in an unattended run, exactly like the
TUI. Use `--yolo` on the daemon only in a trusted workspace.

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
and the TUI renders the finished answer as before. The HTTP gateway still sends
transport-level SSE — the provider completes, then the chunks are written — which
is documented in [GATEWAY.md](GATEWAY.md).

Streaming is transport only: it never changes tool execution, approvals,
persistence or the learning loop.
