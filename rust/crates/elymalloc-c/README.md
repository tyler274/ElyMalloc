# elymalloc-c

C ABI `libc` malloc override library (`libmimalloc.so.3` / `libmimalloc-secure.so.3`) backed by the pure-Rust [`elymalloc`](https://crates.io/crates/elymalloc) allocator core.

Part of the **Elysian Systems Stack**: [PhiLia093](https://github.com/tyler274/PhiLia093) | [Elysia](https://github.com/tyler274/Elysia) | [ElyLD](https://github.com/tyler274/ElyLD) | [ElyMalloc](https://github.com/tyler274/ElyMalloc).

## Usage

Build the `cdylib` and `staticlib` artifacts from the `rust/` workspace:

```sh
cargo build --release -p elymalloc-c
# Optional secure SONAME (mitigations are always enabled):
cargo build --release -p elymalloc-c --features secure
```

Preload `libmimalloc.so.3` via `LD_PRELOAD` or link the static archive directly into C/C++ targets.

## Features

- `default`: standard `libmimalloc.so.3` exports (`malloc`, `calloc`, `realloc`, `free`, `posix_memalign`, `aligned_alloc`, and `mi_*` APIs).
- `debug-fill`: forwards `elymalloc/debug-fill` diagnostic memory fills.
- `secure`: selects the `libmimalloc-secure.so.3` SONAME (security mitigations are always on).

## Safety and Verification

This crate wraps the `elymalloc` core behind `extern "C"` entry points verified by the repository C ABI test harness, `rust/tests/tcb-unsafe-audit.sh`, and CI benchmarks.

## Links and License

- Repository: https://github.com/tyler274/ElyMalloc
- Workspace guide: https://github.com/tyler274/ElyMalloc/tree/main3/rust
- License: MIT (derived from Microsoft [mimalloc](https://github.com/microsoft/mimalloc), MIT License).
