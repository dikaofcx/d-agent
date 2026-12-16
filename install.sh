#!/usr/bin/env bash
# Install D Agent — globally, on any Unix, without hardcoding a directory.
#
# From a checkout: builds the current source (low-memory profile) and
# installs the binary. From the network: downloads the latest release
# binary and verifies its checksum.
#
#   curl -fsSL https://raw.githubusercontent.com/dikaofcx/d-agent/main/install.sh | bash
#
# Where the binary lands (first match wins, nothing is hardcoded):
#   1. $D_AGENT_INSTALL_DIR when set
#   2. $XDG_BIN_HOME when set
#   3. ~/.local/bin (the XDG user bin directory)
#   4. the first writable directory already on $PATH
#   5. $CARGO_HOME/bin (or ~/.cargo/bin)
#
# If the chosen directory is not on $PATH, the installer appends an
# `export PATH=...` line (marked `# d-agent`) to your shell startup file
# (~/.bashrc, ~/.zshrc, ~/.config/fish/config.fish, or ~/.profile),
# and symlinks the binary into the first writable $PATH entry when one
# exists, so `d-agent` works immediately in the current shell too.
#
# Environment overrides:
#   D_AGENT_VERSION      release tag to install, e.g. v0.14.1 (default: latest)
#   D_AGENT_INSTALL_DIR  destination directory (default: auto-detected above)
#   D_AGENT_REPO         GitHub owner/repo (default: dikaofcx/d-agent)
#   D_AGENT_BASE_URL     download base override (for mirrors and tests)
#   D_AGENT_BINARY       copy this prebuilt binary instead of building/downloading
set -euo pipefail

REPO="${D_AGENT_REPO:-dikaofcx/d-agent}"
VERSION="${D_AGENT_VERSION:-}"
CARGO_HOME_RESOLVED="${CARGO_HOME:-${HOME}/.cargo}"

say() { printf '%s\n' "$*"; }
die() { printf 'error: %s\n' "$*" >&2; exit 1; }

need() { command -v "$1" >/dev/null 2>&1 || die "$1 is required"; }

in_path() {
  case ":${PATH}:" in
    *":$1:"*) return 0 ;;
    *) return 1 ;;
  esac
}

writable_dir() {
  # Succeeds when $1 exists or can be created and written to.
  [ -n "$1" ] || return 1
  mkdir -p "$1" 2>/dev/null || return 1
  [ -w "$1" ]
}

first_writable_on_path() {
  local oldIFS="$IFS"
  IFS=:
  for dir in $PATH; do
    IFS="$oldIFS"
    if [ -n "$dir" ] && [ -d "$dir" ] && [ -w "$dir" ]; then
      printf '%s\n' "$dir"
      return 0
    fi
    IFS=:
  done
  IFS="$oldIFS"
  return 1
}

choose_install_dir() {
  if [ -n "${D_AGENT_INSTALL_DIR:-}" ]; then
    printf '%s\n' "$D_AGENT_INSTALL_DIR"
    return 0
  fi
  if [ -n "${XDG_BIN_HOME:-}" ]; then
    printf '%s\n' "$XDG_BIN_HOME"
    return 0
  fi
  if writable_dir "${HOME}/.local/bin"; then
    printf '%s\n' "${HOME}/.local/bin"
    return 0
  fi
  local on_path
  if on_path="$(first_writable_on_path)"; then
    printf '%s\n' "$on_path"
    return 0
  fi
  printf '%s\n' "${CARGO_HOME_RESOLVED}/bin"
}

shell_rc_file() {
  case "$(basename "${SHELL:-bash}")" in
    fish)
      if [ -n "${XDG_CONFIG_HOME:-}" ]; then
        printf '%s\n' "${XDG_CONFIG_HOME}/fish/config.fish"
      else
        printf '%s\n' "${HOME}/.config/fish/config.fish"
      fi
      ;;
    zsh) printf '%s\n' "${ZDOTDIR:-$HOME}/.zshrc" ;;
    *) printf '%s\n' "${HOME}/.bashrc" ;;
  esac
}

ensure_on_path() {
  local dir="$1"
  if in_path "$dir"; then
    return 0
  fi
  # PATH line for the detected shell, appended once (marked, idempotent).
  local rc line
  rc="$(shell_rc_file)"
  case "$(basename "${SHELL:-bash}")" in
    fish) line="fish_add_path \"$dir\" # d-agent" ;;
    *) line="export PATH=\"$dir:\$PATH\" # d-agent" ;;
  esac
  mkdir -p "$(dirname "$rc")"
  if ! grep -Fq '# d-agent' "$rc" 2>/dev/null; then
    printf '\n# d-agent\n%s\n' "$line" >>"$rc"
    say "Added ${dir} to PATH in ${rc} (effective in new shells)."
  fi
  # Make it work right now: link into the first writable PATH entry.
  local on_path
  if on_path="$(first_writable_on_path)"; then
    ln -sf "${dir}/d-agent" "${on_path}/d-agent" 2>/dev/null || true
    say "Linked d-agent into ${on_path} (already on PATH)."
  fi
}

install_binary() {
  local source="$1"
  local dir
  dir="$(choose_install_dir)"
  [ -n "$dir" ] || die "could not determine an install directory"
  mkdir -p "$dir"
  install -m 0755 "$source" "${dir}/d-agent"
  ensure_on_path "$dir"
  hash -r 2>/dev/null || true
  say ""
  say "Installed: ${dir}/d-agent"
  if in_path "$dir" || command -v d-agent >/dev/null 2>&1; then
    say "Verify: $(d-agent --version 2>/dev/null || echo 'd-agent --version')"
  else
    say "Open a new shell (or run: export PATH=\"${dir}:\$PATH\"), then: d-agent doctor"
  fi
}

# ---------- prebuilt binary supplied by the caller ----------

if [ -n "${D_AGENT_BINARY:-}" ]; then
  [ -f "${D_AGENT_BINARY}" ] || die "D_AGENT_BINARY not found: ${D_AGENT_BINARY}"
  install_binary "${D_AGENT_BINARY}"
  exit 0
fi

# ---------- from a source checkout ----------

script_dir="$(cd "$(dirname "$0")" 2>/dev/null && pwd || true)"
if [ -n "$script_dir" ] && [ -f "$script_dir/Cargo.toml" ] && [ -d "$script_dir/src" ]; then
  cd "$script_dir"
  need cargo
  say "Building d-agent from source (lowmem profile)..."
  if [ -x ./scripts/build-lowmem.sh ]; then
    JOBS="${JOBS:-2}" ./scripts/build-lowmem.sh >/dev/null
    binary="${script_dir}/target/lowmem/d-agent"
  else
    cargo build --release --locked
    binary="${script_dir}/target/release/d-agent"
  fi
  [ -f "$binary" ] || die "build did not produce ${binary}"
  install_binary "$binary"
  exit 0
fi

# ---------- from a GitHub release ----------

need curl
need tar

case "$(uname -s)" in
  Linux)
    # Termux reports Linux but the GNU target needs bionic/glibc care:
    # prefer the android target when TERMUX_VERSION is present.
    if [ -n "${TERMUX_VERSION:-}" ]; then
      os=android
    else
      os=linux
    fi
    ;;
  Darwin) os=darwin ;;
  *) die "unsupported system for the prebuilt installer: $(uname -s); build from source or download the archive from https://github.com/${REPO}/releases" ;;
esac

case "$(uname -m)" in
  x86_64 | amd64)
    target="x86_64-unknown-linux-gnu"
    [ "$os" = darwin ] && target="x86_64-apple-darwin"
    ;;
  arm64 | aarch64)
    target="aarch64-unknown-linux-gnu"
    [ "$os" = darwin ] && target="aarch64-apple-darwin"
    [ "$os" = android ] && target="aarch64-linux-android"
    ;;
  *) die "unsupported architecture: $(uname -m)" ;;
esac

if [ -z "$VERSION" ]; then
  VERSION="$(curl -fsSL "https://api.github.com/repos/${REPO}/releases/latest" \
    | sed -n 's/.*"tag_name": *"\([^"]*\)".*/\1/p' | head -n 1)"
  [ -n "$VERSION" ] || die "could not determine the latest release; set D_AGENT_VERSION"
fi

# Termux/Android: release archives are glibc/gnu or macOS binaries and
# will not run under bionic. Download the tagged source archive instead
# and build natively (cargo is required).
if [ "$os" = android ]; then
  need cargo
  tmp="$(mktemp -d)"
  trap 'rm -rf "$tmp"' EXIT
  src_url="https://github.com/${REPO}/archive/refs/tags/${VERSION}.tar.gz"
  say "Android/Termux: building ${VERSION} from source (${src_url})..."
  curl -fsSL -o "${tmp}/src.tar.gz" "$src_url" || die "source download failed: ${src_url}"
  tar -xzf "${tmp}/src.tar.gz" -C "$tmp"
  src_dir="$(find "$tmp" -maxdepth 1 -type d -name "d-agent-*" | head -n 1)"
  [ -n "$src_dir" ] || die "unexpected source archive layout"
  cd "$src_dir"
  if [ -x ./scripts/build-lowmem.sh ]; then
    JOBS="${JOBS:-2}" ./scripts/build-lowmem.sh >/dev/null
    binary="${src_dir}/target/lowmem/d-agent"
  else
    cargo build --release --locked
    binary="${src_dir}/target/release/d-agent"
  fi
  [ -f "$binary" ] || die "build did not produce ${binary}"
  install_binary "$binary"
  exit 0
fi

asset="d-agent-${target}.tar.gz"
base="${D_AGENT_BASE_URL:-https://github.com/${REPO}/releases/download/${VERSION}}"

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

say "Downloading ${asset} (${VERSION})..."
curl -fsSL -o "${tmp}/${asset}" "${base}/${asset}" || die "download failed: ${base}/${asset}"
curl -fsSL -o "${tmp}/SHA256SUMS" "${base}/SHA256SUMS" || die "checksum list missing for ${VERSION}"

expected="$(awk -v name="$asset" '$2 == name || $2 == "*" name { print $1 }' "${tmp}/SHA256SUMS")"
[ -n "$expected" ] || die "no checksum entry for ${asset}"

if command -v sha256sum >/dev/null 2>&1; then
  actual="$(sha256sum "${tmp}/${asset}" | awk '{ print $1 }')"
elif command -v shasum >/dev/null 2>&1; then
  actual="$(shasum -a 256 "${tmp}/${asset}" | awk '{ print $1 }')"
else
  die "sha256sum or shasum is required to verify the download"
fi
[ "$expected" = "$actual" ] || die "checksum mismatch for ${asset}"

tar -xzf "${tmp}/${asset}" -C "$tmp"
binary="$(find "$tmp" -type f \( -name d-agent -o -name d-agent.exe \) | head -n 1)"
[ -n "$binary" ] || die "archive did not contain the d-agent binary"

say "Installing ${VERSION}..."
install_binary "$binary"
