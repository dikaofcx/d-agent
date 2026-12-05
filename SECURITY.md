# Security

D Agent runs model-generated commands and edits files. Treat it as a capable local developer tool,
not as a sandbox.

## Reporting

Please report suspected vulnerabilities privately through GitHub Security Advisories on
<https://github.com/dikaofcx/d-agent/security/advisories/new>. Do not open a public issue with a
working exploit or a real credential.

## Credential handling

- Runtime keys (`--api-key` / `D_AGENT_API_KEY`) are held in memory and skipped by serialization.
- Prefer `api_key_env` over literal keys in `dagent.json`.
- `.env` is gitignored; existing environment variables are never overwritten by `.env` values.
- `d-agent config show` redacts runtime keys and secret-like headers.
- Gateway tokens are read from `D_AGENT_GATEWAY_TOKEN` by default and are never printed.
- The project has no telemetry endpoint and sends nothing except provider requests, web tools the
  model invokes, and gateway responses.

## Execution model

- `security.approval_mode = "dangerous"` (default) gates destructive shell commands.
- `"all"` also gates file writes.
- `--yolo` / `"never"` removes gates for a run. Use it only in trusted, disposable workspaces.
- The learning reviewer cannot execute shell, web, session or delegation tools.
- The gateway has no interactive approver; approval-required actions fail rather than wait.
- The TUI denies approval-required actions unless started with `--yolo`.

D Agent does not provide container isolation. If you run untrusted prompts or expose the gateway,
put it in a container or VM with the least privilege it needs, and do not mount credentials it does
not require.

## Gateway exposure

- Default bind is `127.0.0.1`.
- Set a bearer token before exposing `/v1/*` beyond localhost.
- `--cors` is permissive; pairing it with no token lets any visited website call the local agent.
- There is no built-in rate limiting or multi-tenant quota. Use a normal API gateway in front for
  untrusted clients.
- Protect `state.db`: it contains full conversations, tool output and learning events.

## Supported versions

Security fixes target the latest `main` and the most recent tagged release. This project is early;
pin a commit if you deploy it in an automated environment.
