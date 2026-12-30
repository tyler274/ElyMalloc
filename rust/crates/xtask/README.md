# xtask

Pure-Rust, zero-dependency (`#![forbid(unsafe_code)]`, `publish = false`) workspace verification, proof-discovery, and pre-commit hook installer for ElyMalloc.

## Commands

```text
cargo run --manifest-path rust/Cargo.toml -p xtask -- proofs verify [--verus] [--lean] [--kani] [--loom] [--miri]
cargo run --manifest-path rust/Cargo.toml -p xtask -- check
cargo run --manifest-path rust/Cargo.toml -p xtask -- hooks install [--dry-run] [--force]
```

- `proofs verify`: runs dual-mode manifest discovery (legacy `formal/proof-manifest.toml` and crate-local `**/proofs/manifest.toml`) and monotonic proof-ratchet checks (`formal/proof-ratchet.json`), then optionally invokes Verus, Lean, Kani, Loom, and Miri.
- `check`: runs `proofs verify` followed by `scripts/check-unsafe-ratchet.py` and `scripts/check-no-moss-refs.sh`.
- `hooks install`: installs a pre-commit hook that invokes `xtask check` (`--dry-run` prints the planned hook without writing; `--force` replaces an existing hook).

## Manifest discovery

Proof manifests may live in:

1. `formal/proof-manifest.toml` (global `[ratchet]` thresholds and any legacy entries).
2. `rust/crates/<crate>/proofs/manifest.toml` or `crates/<crate>/proofs/manifest.toml` (colocated proof entries whose `proof` and `targets` paths resolve relative to the `proofs/` directory).

Proof files are discovered under `formal/verus/*.rs`, `formal/lean/*.lean`, and `{rust/,}crates/**/proofs/{verus/*.rs,lean/*.lean}`.
