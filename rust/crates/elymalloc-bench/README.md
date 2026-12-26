# `elymalloc-bench`

GlobalAlloc malloc microbench and pure-safe differential ATG-bounds profiling harness

## Metadata

- **Repository:** [`tyler274/ElyMalloc`](https://github.com/tyler274/ElyMalloc)
- **Path:** `rust/crates/elymalloc-bench`
- **Version:** `3.8.3`
- **License:** `MIT`
- **Properties:** `#![forbid(unsafe_code)]`, Binary crate, Library crate

## Build & Test

```sh
cargo test -p elymalloc-bench
```

*(Target-specific `no_std`/UEFI crates may require `--target` flags matching repository CI.)*
