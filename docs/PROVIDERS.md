# Providers

D Agent has one provider abstraction with three wire adapters:

| `kind` | Wire protocol | Default auth | Endpoint construction |
| --- | --- | --- | --- |
| `openai` | `POST /chat/completions` (OpenAI chat completions) | `Authorization: Bearer` | `<base_url>/chat/completions` |
| `gemini` | `POST /v1beta/models/{model}:generateContent` (+ SSE) | `x-goog-api-key` | `<base>/v1beta/models/{model}:generateContent` |
| `anthropic` | `POST /v1/messages` (Anthropic Messages) | `x-api-key` | root → `<base>/v1/messages`; base ending in `/v1` → `<base>/messages` |
| `gemini` | `POST /v1beta/models/{model}:generateContent` (+ `:streamGenerateContent?alt=sse`) | `x-goog-api-key` | `<base>/v1beta/models/{model}:generateContent` (trailing `/v1` or `/v1beta` on the base URL is stripped) |

Aliases accepted by the CLI and config: `openai-compatible`, `openai-compat`, `oa`,
`anthropic-compatible`, `anthropic-compat`, `claude`, `google`, `google-ai-studio`, `vertex`.

Any endpoint that implements one of those protocols can be used. D Agent does not require an
OpenAI account, an OpenAI base URL or OpenAI-specific environment variables.

## Provider schema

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
      "headers": {
        "X-Organization": "research",
        "HTTP-Referer": "https://example.com"
      }
    }
  }
}
```

Fields:

| Field | Meaning |
| --- | --- |
| `kind` | `openai`, `anthropic` or `gemini` |
| `base_url` | API prefix; must not be empty |
| `model` | Default model when `--provider` is selected without `--model` |
| `auth` | `auto`, `bearer`, `x-api-key`, `api-key`, `goog-api-key`, `none` |
| `api_key` | Literal key, mainly for local-only setups. Prefer `api_key_env` |
| `api_key_env` | Environment variable that holds the key |
| `context_window` | Provider context size; effective window is capped by `agent.context_window` |
| `headers` | Extra request headers. Applied last, so they can override defaults |

`runtime_api_key` is never accepted from JSON and never written: it exists only in memory for
`--api-key` / `D_AGENT_API_KEY`.

## Credential resolution

For a provider named `work`:

1. `runtime_api_key` (`--api-key` or `D_AGENT_API_KEY`)
2. literal `api_key` in `dagent.json`
3. the variable named by `api_key_env`
4. `WORK_API_KEY`
5. `OPENAI_API_KEY` or `ANTHROPIC_API_KEY`, according to `kind`

Local URLs (`localhost`, `127.0.0.1`, `0.0.0.0`, `[::1]`, `host.docker.internal`) and
`auth: "none"` are allowed without a credential.

## Auth styles

| Style | Header |
| --- | --- |
| `auto` | bearer for OpenAI, `x-api-key` for Anthropic |
| `bearer` | `Authorization: Bearer <key>` |
| `x-api-key` | `x-api-key: <key>` |
| `api-key` | `api-key: <key>` |
| `none` | no generated auth header |

If a gateway expects a different header, use `auth: "none"` plus an `Authorization` or custom
header in `headers`. User headers win over generated auth.

## Managing providers

```bash
d-agent provider list
d-agent provider add work --kind openai --base-url https://llm.example.com/v1 \
  --model qwen3-coder --api-key-env WORK_API_KEY --set-default
d-agent provider add claude --kind anthropic --base-url https://api.anthropic.com \
  --model claude-sonnet-4-5 --api-key-env ANTHROPIC_API_KEY
d-agent provider add local --kind openai --base-url http://127.0.0.1:1234/v1 \
  --model local-model --auth none --force
d-agent provider test work
d-agent provider test work --model qwen3-coder
d-agent provider remove work --yes
```

`provider add` refuses to replace an existing name without `--force`. The active provider cannot be
removed until another provider is selected. `provider list` shows `MISSING` for a non-local provider
with no resolvable key, `none` for local/keyless providers and `yes` when a key exists.

## One-off endpoints

Global flags apply to any subcommand and are resolved before the command runs:

```bash
export GATEWAY_KEY=...
d-agent --provider my-gateway \
  --provider-kind openai \
  --endpoint https://llm.example.com/v1 \
  --key-env GATEWAY_KEY \
  --model qwen3-coder \
  --window 64000 \
  --extra-header "X-Organization: research" \
  run "hello"
```

If the provider name does not exist, `--endpoint` creates it in memory for this run. It is not
saved. No command-line flag writes a runtime key to disk.

Flags:

| Flag | Config field |
| --- | --- |
| `--endpoint <URL>` | `providers.<name>.base_url` |
| `--provider-kind <KIND>` | `providers.<name>.kind` |
| `--auth-style <STYLE>` | `providers.<name>.auth` |
| `--api-key <KEY>` | runtime only |
| `--key-env <VAR>` | `providers.<name>.api_key_env` |
| `--window <TOKENS>` | `providers.<name>.context_window` |
| `--extra-header "Name: value"` | `providers.<name>.headers` |

## Built-in presets

`d-agent` starts with OpenAI, OpenRouter, Anthropic, DeepSeek, Nous, Ollama and LM Studio presets.
They are ordinary provider entries; edit or replace them like any other provider. Presets do not
contain secrets.

## Recommended configurations

**Hosted OpenAI-compatible gateway**

```json
{
  "kind": "openai",
  "base_url": "https://gateway.example.com/v1",
  "model": "deepseek-chat",
  "auth": "bearer",
  "api_key_env": "GATEWAY_API_KEY"
}
```

**Anthropic-compatible proxy that expects bearer auth**

```json
{
  "kind": "anthropic",
  "base_url": "https://proxy.example.com",
  "model": "claude-sonnet-4-5",
  "auth": "bearer",
  "api_key_env": "PROXY_API_KEY"
}
```

**Local OpenAI-compatible server**

```json
{
  "kind": "openai",
  "base_url": "http://127.0.0.1:1234/v1",
  "model": "local-model",
  "auth": "none"
}
```

## Troubleshooting

| Symptom | Check |
| --- | --- |
| `missing API key` | `api_key_env`, `<PROVIDER>_API_KEY`, `.env` loading, `--api-key` |
| HTTP 401 | auth style and header name; some gateways want `api-key`, not bearer |
| HTTP 404 | base URL prefix; OpenAI needs `/v1` before `/chat/completions`, Anthropic needs `/v1/messages` |
| HTTP 400 with `max_tokens` | Some reasoning models require `max_completion_tokens`; D Agent selects automatically for `o1`/`o3`/`o4`/`gpt-5`/`gpt-6` family names |
| Empty final answer | inspect reasoning output; increase `agent.max_tokens`; run `--quiet` off to see tool activity |
| Wrong context size | provider `context_window` and `agent.context_window` cap; `config get agent.context_window` |
| Header ignored | user headers win; look for a case/name duplicate |
| Anthropic call hits a different path | if `base_url` ends in `/v1`, the adapter appends `/messages`, otherwise `/v1/messages` |

Use `d-agent doctor` for offline checks and `d-agent doctor --network` for one tiny paid request.
`d-agent provider test <name>` reports the exact provider/model and a short reply.
