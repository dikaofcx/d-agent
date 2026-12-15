#!/bin/sh
# Installs the released d-agent binary. No Rust toolchain or cargo needed.
# Served at https://dikaofcx.github.io/d-agent/install.sh
#
# Environment overrides:
#   D_AGENT_VERSION       release tag (default: latest)
#   D_AGENT_INSTALL_DIR   where to put the binary (default: ~/.local/bin)
#   D_AGENT_REPO          GitHub owner/name (default: dikaofcx/d-agent)
set -eu

repo="${D_AGENT_REPO:-dikaofcx/d-agent}"
version="${D_AGENT_VERSION:-latest}"
bin_dir="${D_AGENT_INSTALL_DIR:-$HOME/.local/bin}"

fail() {
    echo "d-agent installer: $*" >&2
    exit 1
}

command -v curl >/dev/null 2>&1 || fail "curl is required"
command -v tar >/dev/null 2>&1 || fail "tar is required"

case "$(uname -s)" in
    Linux) os_part="unknown-linux-gnu" ;;
    Darwin) os_part="apple-darwin" ;;
    MINGW* | MSYS* | CYGWIN*)
        fail "on Windows, download d-agent-x86_64-pc-windows-msvc.tar.gz from https://github.com/${repo}/releases"
        ;;
    *) fail "unsupported OS: $(uname -s)" ;;
esac

case "$(uname -m)" in
    x86_64 | amd64) arch_part="x86_64" ;;
    arm64 | aarch64) arch_part="aarch64" ;;
    *) fail "unsupported architecture: $(uname -m)" ;;
esac

target="${arch_part}-${os_part}"
archive="d-agent-${target}.tar.gz"
if [ "$version" = "latest" ]; then
    base="https://github.com/${repo}/releases/latest/download"
else
    base="https://github.com/${repo}/releases/download/${version}"
fi

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

echo "Downloading ${archive} from ${repo} (${version})..."
curl -fsSL -o "${tmp}/${archive}" "${base}/${archive}" || fail "could not download ${base}/${archive}"

if curl -fsSL -o "${tmp}/SHA256SUMS" "${base}/SHA256SUMS" 2>/dev/null; then
    expected="$(grep "  ${archive}\$" "${tmp}/SHA256SUMS" | cut -d' ' -f1 || true)"
    if [ -n "$expected" ]; then
        if command -v sha256sum >/dev/null 2>&1; then
            actual="$(sha256sum "${tmp}/${archive}" | cut -d' ' -f1)"
        else
            actual="$(shasum -a 256 "${tmp}/${archive}" | cut -d' ' -f1)"
        fi
        [ "$actual" = "$expected" ] || fail "checksum mismatch for ${archive}"
    fi
fi

tar -xzf "${tmp}/${archive}" -C "${tmp}"
[ -f "${tmp}/d-agent" ] || fail "${archive} did not contain a d-agent binary"

mkdir -p "$bin_dir"
if ! install -m 755 "${tmp}/d-agent" "${bin_dir}/d-agent" 2>/dev/null; then
    cp "${tmp}/d-agent" "${bin_dir}/d-agent"
    chmod 755 "${bin_dir}/d-agent"
fi

installed="$("${bin_dir}/d-agent" --version 2>/dev/null || echo d-agent)"
echo "Installed ${installed} to ${bin_dir}/d-agent"
case ":${PATH}:" in
    *":${bin_dir}:"*) ;;
    *) echo "Add ${bin_dir} to PATH: export PATH=\"${bin_dir}:\$PATH\"" ;;
esac
