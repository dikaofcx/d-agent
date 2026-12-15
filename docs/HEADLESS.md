# Headless mode and the GitHub Action

`d-agent run --jsonl` is the machine interface: stdout becomes a stream of
typed JSON events, one object per line, flushed as they happen. Nothing else
is printed to stdout — no banner, no deltas, no notices — so a workflow can
read the stream live and keep the final answer from `run.end`.

```bash
d-agent run --jsonl "summarize the diff" > events.jsonl
echo $?   # 0 finished, 1 failed, 2 bad usage, 3 approvals denied
```

`--json` is unchanged: one pretty-printed object when the run ends, published as
[`docs/run-json.schema.json`](run-json.schema.json). It cannot be combined with
`--jsonl`. Machine mode still writes warnings and hook failures to stderr;
stdout is only events.

## Envelope

Every event carries the same envelope:

| Field | Type | Meaning |
| --- | --- | --- |
| `schema` | number | Event schema version. Currently `1`. |
| `event` | string | Event name, one of the types below. |
| `ts` | string | RFC 3339 UTC timestamp. |
| `session_id` | string | Session id. Absent only when the failure happened before a session existed (for example a missing API key). |

Order is stable: `run.start`, then per provider round `turn.start` →
`tool.start` → any `tool.output` → `tool.end` (with `approval.denied` when
needed) → `turn.end`, then exactly one `run.end`.

## Events

### `run.start`

```json
{"schema":1,"event":"run.start","ts":"2026-12-06T03:55:58Z","session_id":"ses_01","prompt":"summarize the diff","cwd":"/work/repo","provider":"openai","model":"gpt-5","version":"0.12.0","interactive":false}
```

### `turn.start` / `turn.end`

One pair per provider round. `turn` counts from 1 inside this `run_turn`.
`tool_calls` on `turn.end` is how many tools that round requested (0 for the
final answer round).

```json
{"schema":1,"event":"turn.start","ts":"...","session_id":"ses_01","turn":1}
{"schema":1,"event":"turn.end","ts":"...","session_id":"ses_01","turn":1,"tool_calls":1}
```

### `tool.start` / `tool.end`

`arguments` is the parsed model arguments when they are valid JSON, otherwise
the raw string. `output` is the tool result; more than 65,536 characters is
truncated and `output_truncated` is `true`.

```json
{"schema":1,"event":"tool.start","ts":"...","session_id":"ses_01","name":"terminal","arguments":{"command":"cargo test"}}
{"schema":1,"event":"tool.end","ts":"...","session_id":"ses_01","name":"terminal","is_error":false,"output":"...","output_truncated":false}
```

### `tool.output`

While the `terminal` tool runs, each chunk it reads from stdout or stderr is
written immediately, so a slow command shows up in a CI log as it works instead
of only when it exits. Chunks sit between that call's `tool.start` and
`tool.end`. Streaming stops after 65,536 characters, and `tool.end` always
carries the captured output. Only `terminal` streams today; other tools report
once at `tool.end`.

```json
{"schema":1,"event":"tool.output","ts":"...","session_id":"ses_01","name":"terminal","chunk":"Compiling d-agent v0.12.0\n"}
```

### `approval.denied`

Headless mode has nobody to ask, so every approval request is denied:

```json
{"schema":1,"event":"approval.denied","ts":"...","session_id":"ses_01","prompt":"Run this command (recursive force delete)?\n  rm -rf build\n[y/N] ","reason":"headless mode has no interactive approver; pass --yolo to allow"}
```

The tool returns `command rejected by approval policy`, the model sees that,
and the run may still finish. Pass `--yolo` (or set
`security.approval_mode = "never"`) to approve everything for one run.

### `status` / `learning`

Human notices from the agent, preserved as events instead of terminal output:
compression notices, `.d-agent` learning review outcomes, and so on.

```json
{"schema":1,"event":"status","ts":"...","session_id":"ses_01","text":"compressed 12 messages"}
{"schema":1,"event":"learning","ts":"...","session_id":"ses_01","text":"review skipped: nothing new"}
```

### `error`

Exactly one, before `run.end`, when the run fails. `kind` is one of
`config` (agent or provider setup), `prompt` (a prompt file or template could
not be resolved), `agent` (provider error, tool loop, turn or token limit) or
`empty_answer` (the model returned no final text).

```json
{"schema":1,"event":"error","ts":"...","session_id":"ses_01","kind":"agent","message":"max turns reached"}
```

### `run.cancelled`

Exactly one, as the last event, when the process receives SIGINT or SIGTERM.
No `run.end` follows; the exit code is `130` for SIGINT and `143` for SIGTERM:

```json
{"schema":1,"event":"run.cancelled","ts":"...","session_id":"ses_01","seq":4,"signal":"SIGINT"}
```

### `run.end`

Exactly one per run, after all other events:

```json
{"schema":1,"event":"run.end","ts":"...","session_id":"ses_01","status":"ok","text":"Done.","turns":2,"tool_calls":1,"approvals_denied":0,"provider":"openai","model":"gpt-5","duration_ms":1840,"usage":{"prompt_tokens":1200,"completion_tokens":180,"total_tokens":1380},"learning":{"ran":true,"reason":"...","changes":["memory"],"prompt_tokens":0,"completion_tokens":0}}
```

`status` is `ok`, `denied` (finished, but at least one approval was denied) or
`error`. On error the event carries `status` and `approvals_denied` only;
`error` holds the reason.

## Schema

Both machine outputs have a published JSON Schema (2020-12):

| Output | Pinned schema 1 | Latest |
| --- | --- | --- |
| `run --jsonl`, one event per line | [`docs/schema/1/headless-events.schema.json`](schema/1/headless-events.schema.json) | [`docs/headless-events.schema.json`](headless-events.schema.json) |
| `run --json`, one result object | [`docs/schema/1/run-json.schema.json`](schema/1/run-json.schema.json) | [`docs/run-json.schema.json`](run-json.schema.json) |

The event schema describes `schema: 1`: `schema`, `event` and `ts` are always
present, `session_id` once a session exists, and the fields an event requires
are always there with the documented type. The `--json` object carries no
version field of its own; the published file is version 1 of that shape.
Fields may be added to either output without a version bump, so consumers
should ignore keys they do not know.

The files under `docs/schema/1/` are the immutable copies to pin:
`https://raw.githubusercontent.com/dikaofcx/d-agent/main/docs/schema/1/headless-events.schema.json`
and `.../run-json.schema.json`. Their `$id` names that URL. The files directly
under `docs/` are the same bytes and track the newest version.

Every JSONL line has `seq`, counting from 1 in line order, so a consumer can
spot a missing line. `tool.start`, `tool.output`, `tool.end` and
`approval.denied` carry `call_id`, the provider's id for that call, so
concurrent or repeated calls of the same tool stay distinguishable. Both
fields are additions to schema 1 and are not in its `required` lists, so
streams from older builds still validate.

CI runs `tests/headless_schema.rs`, which drives a real `run --jsonl` against a
stub provider and checks that stream, a failure stream and the notice events
against the event schema, plus a real `run --json` against the result schema,
so neither can drift from the code.

## Exit codes

| Code | Meaning |
| --- | --- |
| `0` | Turn finished, answer in `run.end`. |
| `1` | Run failed. An `error` event explains why. |
| `2` | Invalid command line, including `--json --jsonl`. |
| `3` | Turn finished, but one or more approvals were denied. Check `run.end.approvals_denied`. |
| `130` | Stopped by SIGINT (Ctrl-C). `run.cancelled` is the last event. |
| `143` | Stopped by SIGTERM. `run.cancelled` is the last event. |

A run that fails after a denial exits `1`: failure wins over partial success.

## Reading the stream

```bash
d-agent run --jsonl "audit the dependencies" \
  | while IFS= read -r line; do
      printf '%s\n' "$line" | jq -r 'select(.event=="tool.end") | .output'
    done
```

```bash
# Final answer, even when tools ran first
d-agent run --jsonl "explain src/main.rs" | jq -r 'select(.event=="run.end") | .text'
```

## GitHub Action

The repository ships a composite action that downloads the matching release,
runs the prompt, writes the events to a file and exposes them as outputs.

```yaml
- uses: dikaofcx/d-agent@v0.12.0
  id: agent
  with:
    prompt: Review this pull request for regressions and risky changes.
    args: --model openai/gpt-5 --no-learning
  env:
    OPENAI_API_KEY: ${{ secrets.OPENAI_API_KEY }}

- name: Or keep the stream
  uses: actions/upload-artifact@v4
  with:
    name: d-agent-events
    path: ${{ steps.agent.outputs.events }}

- name: Use the answer
  run: printf '%s\n' "${{ steps.agent.outputs.text }}"
```

Inputs:

| Input | Default | Meaning |
| --- | --- | --- |
| `prompt` | required | Prompt sent to `d-agent run`. |
| `version` | latest release | Tag to download, for example `v0.12.0`. |
| `args` | empty | Flags placed before `run`, for example `--yolo --provider ollama`. |
| `binary` | empty | Existing executable to use instead of downloading (useful with a self-hosted runner). |

Outputs: `exit-code`, `events` (absolute path), `session-id`, `status` and
`text`. The job step fails with the agent's exit code, so `3` fails the step
unless you set `continue-on-error: true`; then read `steps.<id>.outputs.status`.

The action pulls `d-agent-<target>.tar.gz` from the release: Linux x86_64 and
aarch64, macOS x86_64 and arm64, Windows x86_64. The release workflow builds
those assets for every pushed `v*` tag. A self-hosted runner with no release
access can pass `binary: /usr/local/bin/d-agent`.
