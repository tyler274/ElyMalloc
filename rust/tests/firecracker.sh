#!/usr/bin/env bash
# Boot the Firecracker guest (rust/firecracker.nix) on /dev/kvm and run suites
# inside: default c-abi (both SONAMEs) + musl preload smoke; NIX_BROWSERS=1
# adds Firefox/Chromium/Electron. Args go to `elymalloc-harness firecracker`
# (e.g. --suites c-abi, --guest DIR, --dry-run). Exit code is the guest's.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
export RUSTUP_TOOLCHAIN="${RUSTUP_TOOLCHAIN:-stable}"
cd "$ROOT"
exec cargo run -q -p elymalloc-harness -- firecracker "$@"
