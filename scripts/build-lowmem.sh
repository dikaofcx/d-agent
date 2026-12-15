#!/usr/bin/env bash
# Memory- and disk-frugal build for constrained hosts (Termux/Android, small
# VPS, CI runners with 2-4 GiB RAM).
#
#   ./scripts/build-lowmem.sh           # release-lowmem binary, jobs=2
#   JOBS=1 ./scripts/build-lowmem.sh    # safest on very small devices
#   JOBS=4 ./scripts/build-lowmem.sh    # desktop-class hosts
#
# Why this is cheap:
#   * --profile lowmem: opt-level=s, no debuginfo, no incremental artifacts
#   * CARGO_BUILD_JOBS caps parallel rustc processes (peak RSS is per-job)
#   * RUSTFLAGS=-C debuginfo=0 keeps .rlib small in target/
#   * CARGO_INCREMENTAL=0 avoids the extra incremental/ cache tree
set -euo pipefail
cd "$(dirname "$0")/.."

export CARGO_BUILD_JOBS="${JOBS:-2}"
export CARGO_INCREMENTAL=0
export RUSTFLAGS="${RUSTFLAGS:-} -C debuginfo=0 -C strip=symbols"

echo "building d-agent --profile lowmem (jobs=${CARGO_BUILD_JOBS})"
cargo build --profile lowmem --locked "$@"

bin="target/lowmem/d-agent"
ls -lh "${bin}"
echo "target size: $(du -sh target | cut -f1)"
"${bin}" --version
