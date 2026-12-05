#!/usr/bin/env bash
# Build and install D Agent into the Cargo bin directory (default ~/.cargo/bin).
set -euo pipefail

cd "$(dirname "$0")"

if ! command -v cargo >/dev/null 2>&1; then
  echo "error: cargo is required (install Rust from https://rustup.rs)" >&2
  exit 1
fi

echo "Building d-agent in release mode..."
cargo install --path . --locked --force

echo
echo "Installed: $(command -v d-agent || echo "${CARGO_HOME:-$HOME/.cargo}/bin/d-agent")"
echo "Run 'd-agent doctor' to verify the installation."
