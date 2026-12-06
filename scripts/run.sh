#!/usr/bin/env bash
# Composite action entry point. Runs `d-agent run --jsonl` and publishes the
# event stream plus the exit code as action outputs.
set -uo pipefail

repo="${ACTION_REPOSITORY:-dikaofcx/d-agent}"
events="${RUNNER_TEMP:-/tmp}/d-agent-events.jsonl"
: >"$events"

write_output() {
  local name="$1" value="$2"
  {
    printf '%s<<D_AGENT_EOF\n' "$name"
    printf '%s\n' "$value"
    printf 'D_AGENT_EOF\n'
  } >>"${GITHUB_OUTPUT:-/dev/null}"
}

case "$(uname -s)-$(uname -m)" in
  Linux-x86_64) target="x86_64-unknown-linux-gnu" ;;
  Linux-aarch64 | Linux-arm64) target="aarch64-unknown-linux-gnu" ;;
  Darwin-arm64) target="aarch64-apple-darwin" ;;
  Darwin-x86_64) target="x86_64-apple-darwin" ;;
  MINGW* | MSYS* | CYGWIN*) target="x86_64-pc-windows-msvc" ;;
  *)
    echo "d-agent: unsupported runner $(uname -s)-$(uname -m); set the binary input" >&2
    write_output exit-code 1
    write_output events "$events"
    exit 1
    ;;
esac

binary="${INPUT_BINARY:-}"
if [ -n "$binary" ]; then
  if [ ! -x "$binary" ]; then
    echo "d-agent: binary input '$binary' is not executable" >&2
    write_output exit-code 1
    write_output events "$events"
    exit 1
  fi
else
  release="${INPUT_VERSION:-}"
  if [ -z "$release" ]; then
    auth=()
    [ -n "${GH_TOKEN:-}" ] && auth=(-H "Authorization: Bearer $GH_TOKEN")
    release="$(curl -fsSL "${auth[@]}" \
      "https://api.github.com/repos/${repo}/releases/latest" 2>/dev/null \
      | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' \
      | head -n 1)"
    if [ -z "$release" ]; then
      echo "d-agent: no release found for ${repo}; set the version input or pass a binary" >&2
      write_output exit-code 1
      write_output events "$events"
      exit 1
    fi
  fi
  asset="${repo}/releases/download/${release}/d-agent-${target}.tar.gz"
  archive="${RUNNER_TEMP:-/tmp}/d-agent-${release}-${target}.tar.gz"
  extract="${RUNNER_TEMP:-/tmp}/d-agent-${release}"
  auth=()
  [ -n "${GH_TOKEN:-}" ] && auth=(-H "Authorization: Bearer $GH_TOKEN")
  if ! curl -fsSL "${auth[@]}" -o "$archive" "https://github.com/${asset}"; then
    echo "d-agent: could not download ${release} for ${target} from ${repo}" >&2
    write_output exit-code 1
    write_output events "$events"
    exit 1
  fi
  rm -rf "$extract" && mkdir -p "$extract"
  tar -xzf "$archive" -C "$extract"
  binary="${extract}/d-agent"
  [ -f "${extract}/d-agent.exe" ] && binary="${extract}/d-agent.exe"
  chmod +x "$binary" 2>/dev/null || true
fi

# shellcheck disable=SC2086
"$binary" ${INPUT_ARGS:-} run --jsonl "$INPUT_PROMPT" >"$events"
code=$?

last="$(grep '"event":"run.end"' "$events" | tail -n 1)"
session="$(printf '%s' "$last" | jq -r '.session_id // ""' 2>/dev/null)"
status="$(printf '%s' "$last" | jq -r '.status // ""' 2>/dev/null)"
text="$(printf '%s' "$last" | jq -r '.text // ""' 2>/dev/null)"

write_output exit-code "$code"
write_output events "$events"
write_output session-id "$session"
write_output status "$status"
write_output text "$text"
exit "$code"
