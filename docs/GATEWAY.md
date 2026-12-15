# Gateway

`d-agent gateway` exposes the agent through an OpenAI-compatible HTTP API. It is the same `Agent`
as the CLI: the same tools, memory, skills, session store, approvals and learning loop. It is not a
mock proxy and it does not forward raw requests to an upstream provider.

```bash
export D_AGENT_GATEWAY_TOKEN=...   # optional but strongly recommended
d-agent --provider local gateway --host 127.0.0.1 --port 8642
```

The server prints its listening address. Port `0` binds an ephemeral port, which is useful in tests
and containers.

## Routes

| Method | Path | Auth | Response |
| --- | --- | --- | --- |
| `GET` | `/health` | no | `{status, version, model, provider, sessions}` |
| `GET` | `/v1/models` | yes* | OpenAI model list with the configured model |
| `POST` | `/v1/chat/completions` | yes* | OpenAI chat completion or SSE stream |
| `GET` | `/v1/sessions` | yes* | `{object:"list", data:[Session…]}` |
| `GET` | `/v1/sessions/{id}` | yes* | `{session:…, messages:n}` |
| `GET` | `/metrics` | yes* | counters: requests, completed, errors, rejected, tokens, inflight |

`*` Auth is required only when a token was configured. If no token is configured, `/v1/*` is open.
The default bind is `127.0.0.1`; do not bind a public interface without a token.

## Authentication

The token comes from `--token` or, by default, `D_AGENT_GATEWAY_TOKEN`:

```bash
d-agent gateway --port 8642 --token-env MY_GATEWAY_TOKEN
```

Clients send:

```http
Authorization: Bearer <token>
```

Missing or wrong tokens return `401` with an OpenAI-shaped error object. `/health` stays open for
load balancers and container probes.

## Chat completions

Non-streaming:

```bash
curl -sS http://127.0.0.1:8642/v1/chat/completions \
  -H "Authorization: Bearer $D_AGENT_GATEWAY_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "model": "local-model",
    "messages": [
      {"role": "system", "content": "Be concise."},
      {"role": "user", "content": "List the files in this directory."}
    ]
  }'
```

Response shape:

```json
{
  "id": "chatcmpl_…",
  "object": "chat.completion",
  "created": 1796475705,
  "model": "local-model",
  "choices": [{
    "index": 0,
    "message": {"role": "assistant", "content": "…"},
    "finish_reason": "stop"
  }],
  "usage": {"prompt_tokens": 12, "completion_tokens": 34, "total_tokens": 46},
  "d_agent_session_id": "ses_…"
}
```

Streaming:

```bash
curl -N http://127.0.0.1:8642/v1/chat/completions \
  -H "Authorization: Bearer $D_AGENT_GATEWAY_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"model":"local-model","stream":true,"messages":[{"role":"user","content":"hello"}]}'
```

Events use `chat.completion.chunk` with a `delta.role` first, content deltas next, a final
`finish_reason: "stop"` with usage and then the literal sentinel:

```text
data: [DONE]
```

By default the agent finishes the turn before SSE is written: the stream is a compatibility
feature. Add `--live-stream` to forward provider deltas while the turn runs:

```bash
d-agent gateway --port 8642 --live-stream
```

With live streaming the first event carries `delta.role`, each provider delta becomes a
`delta.content` chunk, tool calls still run inside the same turn, and the final event carries
`finish_reason: "stop"` plus usage. A provider without a streaming transport sends the complete
answer as one chunk, so clients do not need a separate code path. An error after the stream has
started arrives as a JSON `error` event before `[DONE]`.

## Sessions

Every response carries:

- `x-session-id` response header
- `d_agent_session_id` in the JSON body (and in every SSE chunk)

Reuse the header on later requests to append to the same durable session:

```bash
curl -sS http://127.0.0.1:8642/v1/chat/completions \
  -H "Authorization: Bearer $D_AGENT_GATEWAY_TOKEN" \
  -H "x-session-id: ses_…" \
  -H "Content-Type: application/json" \
  -d '{"model":"local-model","messages":[{"role":"user","content":"and now the tests"}]}'
```

With a session header, only the newest user message is new information; the agent already owns the
prior conversation.

Without a session header the request is stateless. The gateway folds the supplied `user` and
`assistant` messages into one prompt so OpenAI clients that resend full history keep context. This
does not persist a durable session across requests unless you reuse the returned id.

Requests for the same session are serialized with an async mutex. Different sessions run
concurrently. The gateway caches at most 64 live agents (least-recently-used eviction); evicted
agents are reconstructed from SQLite on the next request.

## Request mapping

| OpenAI field | Behavior |
| --- | --- |
| `messages[].role = system/developer` | prepended as client instructions for this request |
| `messages[].role = user/assistant` | text is extracted; prior turns are folded for stateless requests |
| `messages[].content` string or text-part array | supported |
| `stream` | SSE transport |
| `model` | must equal the configured model; otherwise `400` |
| `user` | used as the title for a newly created session |
| `tools`, `functions`, `response_format`, images | not interpreted by the gateway; the agent has its own tools |

The gateway serves exactly one configured provider/model. This is intentional: model routing belongs
in provider configuration, and rejecting unknown ids avoids silently answering as the wrong model.
Use several gateway processes or a fronting router for multiple models.

## Limits and metrics

`--max-concurrent` (default `16`) caps chat completions running at once. A request that arrives
when every slot is busy gets an OpenAI-shaped `429` instead of queueing without bound:

```bash
d-agent gateway --port 8642 --max-concurrent 4
```

`--token-cap N` (default `0`, disabled) gives each bearer token a cumulative
token budget: usage is counted from provider-reported prompt+completion
tokens, and requests past the cap return `429`. Clients without a token
share one `anonymous` bucket.

`--pidfile <path>` writes the server pid while it runs (removed on clean
shutdown via Ctrl+C) for systemd/launchd supervision.

`--rate-limit N` (default `0`, disabled) allows `N` chat completions per minute per client
address. The excess gets a `429` with `Retry-After` in seconds, so a looping client cannot spend
the owner's budget in a tight retry loop. The window resets every 60 seconds and is tracked per
source IP, separately from the concurrency cap:

```bash
d-agent gateway --port 8642 --rate-limit 30
```

`/metrics` returns a small JSON snapshot for dashboards and alerts:

```bash
curl -sS http://127.0.0.1:8642/metrics -H "Authorization: Bearer $D_AGENT_GATEWAY_TOKEN"
```

```json
{
  "uptime_secs": 3600,
  "max_concurrent": 16,
  "inflight": 1,
  "requests": 42,
  "completed": 40,
  "errors": 1,
  "rejected": 1,
  "prompt_tokens": 12000,
  "completion_tokens": 3400
}
```

Counters are process-local and reset on restart. There is no OpenTelemetry exporter by design.

## Security and deployment

- Bind loopback unless you put the service behind a trusted proxy.
- Always set a token before exposing it; `--cors` without a token exposes the agent to any website
  the browser visits.
- The gateway has no request rate limiting or per-token quota. Put it behind your normal API gateway
  if it is multi-tenant.
- Agent tool execution still uses the configured approval mode. A gateway has no interactive
  approver, so approval-required actions fail rather than block.
- Session contents live in the configured D Agent SQLite database. Protect that file.
- Never log the `Authorization` header or `D_AGENT_GATEWAY_TOKEN`. D Agent does not print either.

Reverse-proxy notes: preserve the `Authorization`, `x-session-id`, `Content-Type` and streaming
headers; disable response buffering for `/v1/chat/completions` when `stream` is used.

## Tests

The gateway tests in `src/gateway.rs` start a mock OpenAI-compatible provider and the gateway on
port `0`, then exercise:

- `/health` and the unauthenticated probe;
- bearer auth rejection and success;
- `/v1/models`;
- non-streaming chat with a real HTTP round trip;
- session reuse via `x-session-id` and `d_agent_session_id`;
- `/v1/sessions` listing;
- SSE chunks ending in `[DONE]`;
- stateless prompt folding.

No test requires an external API key. See [TESTING.md](TESTING.md).
