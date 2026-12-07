#!/usr/bin/env bash
# Composite action entry point. Runs `d-agent run --jsonl` and publishes the
# event stream plus the exit code as action outputs.
set -uo pipefail

repo="${ACTION_REPOSITORY:-dikaofcx/d-agent}"
temp="${RUNNER_TEMP:-/tmp}"
events="$temp/d-agent-events.jsonl"
: >"$events"

write_output() {
  local name="$1" value="$2"
  {
    printf '%s<<D_AGENT_EOF\n' "$name"
    printf '%s\n' "$value"
    printf 'D_AGENT_EOF\n'
  } >>"${GITHUB_OUTPUT:-/dev/null}"
}

fail() {
  echo "d-agent: $*" >&2
  write_output exit-code 1
  write_output events "$events"
  exit 1
}

binary="${INPUT_BINARY:-}"
if [ -n "$binary" ]; then
  [ -x "$binary" ] || fail "binary input '$binary' is not executable"
else
  case "$(uname -s)-$(uname -m)" in
    Linux-x86_64) target="x86_64-unknown-linux-gnu" ;;
    Linux-aarch64 | Linux-arm64) target="aarch64-unknown-linux-gnu" ;;
    Darwin-arm64) target="aarch64-apple-darwin" ;;
    Darwin-x86_64) target="x86_64-apple-darwin" ;;
    MINGW* | MSYS* | CYGWIN*) target="x86_64-pc-windows-msvc" ;;
    *)
      fail "unsupported runner $(uname -s)-$(uname -m); set the binary input"
      ;;
  esac

  tag="${INPUT_VERSION:-}"
  dir="$temp/d-agent-${tag:-latest}"
  rm -rf "$dir" && mkdir -p "$dir"
  asset="d-agent-$target.tar.gz"
  if [ -n "$tag" ]; then
    url="https://github.com/$repo/releases/download/$tag/$asset"
  else
    url="https://github.com/$repo/releases/latest/download/$asset"
  fi
  curl -fsSL -o "$dir/$asset" "$url" ||
    fail "could not download $asset from $repo${tag:+ at $tag}"
  # Extract from inside the directory: on Windows runners an absolute
  # `D:\...` path makes tar treat the drive letter as a remote host.
  (cd "$dir" && tar -xzf "$asset") || fail "could not extract $asset"
  binary="$dir/d-agent"
  [ -f "$dir/d-agent.exe" ] && binary="$dir/d-agent.exe"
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
