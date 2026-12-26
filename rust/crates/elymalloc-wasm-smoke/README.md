# `elymalloc-wasm-smoke`

libc-less WASM GlobalAlloc smoke for elymalloc

## Metadata

- **Repository:** [`tyler274/ElyMalloc`](https://github.com/tyler274/ElyMalloc)
- **Path:** `rust/crates/elymalloc-wasm-smoke`
- **Version:** `3.8.3`
- **License:** `MIT`
- **Properties:** `#![no_std]`, Binary crate, Library crate

## Build & Test

```sh
cargo test -p elymalloc-wasm-smoke
```

*(Target-specific `no_std`/UEFI crates may require `--target` flags matching repository CI.)*
