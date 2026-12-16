# MCP servers

D Agent speaks the Model Context Protocol over stdio or Streamable HTTP. A configured server's
tools become ordinary agent tools, so the model can call GitHub, Postgres,
Playwright, Linear or anything else that ships an MCP server — without a line of
Rust.

## Configuration

`dagent.json`:

```json
{
  "mcp": {
    "enabled": true,
    "startup_timeout_secs": 15,
    "call_timeout_secs": 60,
    "max_tools_per_server": 64,
    "servers": [
      {
        "name": "fs",
        "command": "npx",
        "args": ["-y", "@modelcontextprotocol/server-filesystem", "/home/me/src"],
        "env": {},
        "enabled": true
      }
    ]
  }
}
```

| Field | Default | Meaning |
| --- | --- | --- |
| `enabled` | `true` | master switch for MCP discovery |
| `startup_timeout_secs` | `15` | handshake + `tools/list` budget per server |
| `call_timeout_secs` | `60` | one `tools/call` round trip |
| `max_tools_per_server` | `64` | cap on tools imported from one server |
| `servers[].name` | — | unique; used in the exposed tool name |
| `servers[].command` | — | executable, no shell interpolation |
| `servers[].args` | `[]` | arguments passed verbatim |
| `servers[].env` | `{}` | extra environment for the child process (stdio) |
| `servers[].enabled` | `true` | skip a server without deleting it |
| `servers[].transport` | `"stdio"` | `stdio` or `http` (Streamable HTTP; SSE response bodies are also parsed) |
| `servers[].url` | — | endpoint for the `http` transport (required there; `command` may be empty) |
| `servers[].headers` | `{}` | extra HTTP headers (`http` transport) |

Set it from the shell without editing JSON by hand:

```bash
d-agent config set mcp.servers '[{"name":"fs","command":"npx","args":["-y","@modelcontextprotocol/server-filesystem","/tmp"]}]'
```

A legacy config without an `mcp` section loads unchanged: the section is
optional and defaults to no servers. An older map-shaped section is also
accepted and converted to `servers` on load:

```json
{"mcp": {"fs": {"command": "npx", "args": ["-y", "@modelcontextprotocol/server-filesystem", "/tmp"]}}}
```

## Tool naming

Every remote tool is exposed as `mcp__<server>__<tool>`, sanitized to ASCII
letters, digits, `_` and `-`, and capped at 64 characters. `read file` on server
`fs` becomes `mcp__fs__read_file`.

`ToolSchema.inputSchema` from the server is passed through unchanged, and the
`readOnlyHint` annotation decides whether the tool joins the parallel read batch
or runs sequentially.

## Lifecycle

1. **Discovery** runs once per agent start: spawn the server (stdio) or open a
   blocking HTTP client (`http`), send `initialize`
   (`protocolVersion: 2024-11-05`, `clientInfo: d-agent/<version>`), send
   `notifications/initialized`, request `tools/list`, then kill the process
   (stdio) or drop the client (http; any `Mcp-Session-Id` is captured and
   replayed within the operation).
2. **Execution** starts fresh per call, repeats the handshake, sends
   `tools/call`, and kills/discards the session when the answer arrives.
   HTTP responses may be plain JSON or an SSE body with one JSON-RPC
   message per `data:` line.

Per-call spawn keeps isolation simple: a wedged or crashed server cannot poison
the session, and a leaked process cannot outlive its request. The cost is server
startup time on each call, which is why slow servers (browser automation) should
be enabled deliberately.

A failing server never blocks the agent. Discovery errors are printed once with
the `mcp:` prefix, the server is skipped, and the rest of the toolset still
works.

## Inspecting servers

```bash
d-agent mcp list          # configured servers, discovered tools, errors
d-agent mcp test fs       # start one server and list what it advertises
d-agent tools             # every loaded tool, including mcp__* entries
```

`d-agent tools` only reports MCP tools when servers are configured and reachable;
discovery runs on that command too.

## Security

- The child process runs with your privileges. There is no sandbox, exactly like
  the `terminal` tool. Enable only servers you would run by hand.
- Config validation rejects empty names, duplicate names and empty commands.
- The learning reviewer's toolset is fixed (`memory`, `skills_*`, `read_file`,
  `search_files`). MCP tools are never given to it, so an autonomous review
  cannot reach the network, a database or a remote API.
- MCP tool calls are not approval-gated in this version: approval covers shell
  commands and file writes. Use `agent.disabled_tools` or
  `agent.toolsets = ["mcp", ...]` to narrow what loads.

## Troubleshooting

| Symptom | Cause |
| --- | --- |
| `starting MCP server 'x' (... not found or not executable)` | `command` is not on `PATH`; use an absolute path |
| `timed out after 15s waiting for the MCP server` | server printed a banner instead of JSON-RPC |
| `MCP tools/list failed: ...` | server rejected the handshake; check its `protocolVersion` |
| Tools missing from `d-agent tools` | `mcp.enabled = false`, `agent.toolsets` excludes `mcp`, or the name is in `agent.disabled_tools` |
| Every call takes seconds | expected: each call starts the server again |

## Not implemented

- Resources, prompts, sampling, roots and elicitation; only `tools/list` and
  `tools/call` are used.
- OAuth or credential negotiation — put tokens in `env`/`headers`.
- Long-lived server processes with reconnection, and server-initiated SSE
  streams on a separate GET endpoint (Streamable HTTP POST + SSE bodies only).

## Serving D Agent as an MCP server

`d-agent mcp serve` exposes this agent's built-in tools to another MCP
client (Claude Desktop, an IDE, another agent) over stdio. Each server
process creates its own session, so calls keep a transcript and todos:

```bash
d-agent mcp serve            # dangerous tools follow the approval policy
d-agent mcp serve --yolo     # trusted local integrations only
```

Supported methods: `initialize`, `notifications/initialized`,
`tools/list`, `tools/call`, `ping`. Tools are named exactly as in
`d-agent tools`; results come back as `content[0].text` with
`isError: true` on tool failure. Client configuration:

```json
{
  "mcpServers": {
    "d-agent": { "command": "/path/to/d-agent", "args": ["mcp", "serve"] }
  }
}
```

Approvals are denied in server mode unless `--yolo` is passed or
`security.approval_mode` is `"never"` — an unattended client must be
trusted before dangerous commands run.
