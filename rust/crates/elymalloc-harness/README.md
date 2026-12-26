# `elymalloc-harness`

Test harness: C ABI, wasm, compiler oracle, world/browsers/projects, CPython, Leptos, VMA 3.4

## Metadata

- **Repository:** [`tyler274/ElyMalloc`](https://github.com/tyler274/ElyMalloc)
- **Path:** `rust/crates/elymalloc-harness`
- **Version:** `3.8.3`
- **License:** `MIT`
- **Properties:** Binary crate, Library crate

## Modules

- `src/bench.rs`
- `src/browsers.rs`
- `src/cabi.rs`
- `src/compare.rs`
- `src/crash.rs`
- `src/failset.rs`
- `src/filter.rs`
- `src/firecracker.rs`
- `src/fuzz.rs`
- `src/ids.rs`
- `src/leptos.rs`
- `src/linkers.rs`

## Build & Test

```sh
cargo test -p elymalloc-harness
```

*(Target-specific `no_std`/UEFI crates may require `--target` flags matching repository CI.)*
