#!/usr/bin/env bash
# Install D Agent.
#
# From a checkout: builds the current source with cargo.
# From the network: downloads the latest release binary and verifies its checksum.
#
#   curl -fsSL https://raw.githubusercontent.com/dikaofcx/d-agent/main/install.sh | bash
#
# Environment overrides:
#   D_AGENT_VERSION   release tag to install, e.g. v0.12.0 (default: latest)
#   D_AGENT_INSTALL_DIR  destination directory (default: ~/.local/bin)
#   D_AGENT_REPO      GitHub owner/repo (default: dikaofcx/d-agent)
#   D_AGENT_BASE_URL  download base override (for mirrors and tests)
set -euo pipefail

REPO="${D_AGENT_REPO:-dikaofcx/d-agent}"
VERSION="${D_AGENT_VERSION:-}"
INSTALL_DIR="${D_AGENT_INSTALL_DIR:-${HOME}/.local/bin}"

say() { printf '%s\n' "$*"; }
die() { printf 'error: %s\n' "$*" >&2; exit 1; }

need() { command -v "$1" >/dev/null 2>&1 || die "$1 is required"; }

# ---------- from a source checkout ----------

script_dir="$(cd "$(dirname "$0")" 2>/dev/null && pwd || true)"
if [ -n "$script_dir" ] && [ -f "$script_dir/Cargo.toml" ] && [ -d "$script_dir/src" ]; then
  cd "$script_dir"
  need cargo
  say "Building d-agent from source..."
  cargo install --path . --locked --force
  say ""
  say "Installed: $(command -v d-agent || echo "${CARGO_HOME:-$HOME/.cargo}/bin/d-agent")"
  say "Run 'd-agent doctor' to verify the installation."
  exit 0
fi

# ---------- from a GitHub release ----------

need curl
need tar

case "$(uname -s)" in
  Linux) os=linux ;;
  Darwin) os=darwin ;;
  *) die "unsupported system for the prebuilt installer: $(uname -s); build from source (cargo install --path . --locked) or download the archive from https://github.com/${REPO}/releases" ;;
esac

case "$(uname -m)" in
  x86_64 | amd64)
    target="x86_64-unknown-linux-gnu"
    [ "$os" = darwin ] && target="x86_64-apple-darwin"
    ;;
  arm64 | aarch64)
    target="aarch64-unknown-linux-gnu"
    [ "$os" = darwin ] && target="aarch64-apple-darwin"
    ;;
  *) die "unsupported architecture: $(uname -m)" ;;
esac

if [ -z "$VERSION" ]; then
  VERSION="$(curl -fsSL "https://api.github.com/repos/${REPO}/releases/latest" \
    | sed -n 's/.*"tag_name": *"\([^"]*\)".*/\1/p' | head -n 1)"
  [ -n "$VERSION" ] || die "could not determine the latest release; set D_AGENT_VERSION"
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
binary="$(find "$tmp" -type f -name d-agent -o -type f -name d-agent.exe | head -n 1)"
[ -n "$binary" ] || die "archive did not contain the d-agent binary"

mkdir -p "$INSTALL_DIR"
install -m 0755 "$binary" "${INSTALL_DIR}/d-agent"

say ""
say "Installed ${VERSION} to ${INSTALL_DIR}/d-agent"
case ":${PATH}:" in
  *":${INSTALL_DIR}:"*) ;;
  *)
    say ""
    say "Add it to your PATH:"
    say "  export PATH=\"${INSTALL_DIR}:\$PATH\""
    ;;
esac
say "Run 'd-agent doctor' to verify the installation."
