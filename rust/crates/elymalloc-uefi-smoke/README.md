# `elymalloc-uefi-smoke`

Headless UEFI + OVMF smoke binary for elymalloc (--features uefi)

## Metadata

- **Repository:** [`tyler274/ElyMalloc`](https://github.com/tyler274/ElyMalloc)
- **Path:** `rust/crates/elymalloc-uefi-smoke`
- **Version:** `3.7.2`
- **License:** `MIT`
- **Properties:** `#![no_std]`, Binary crate

## Build & Test

```sh
cargo test -p elymalloc-uefi-smoke
```

*(Target-specific `no_std`/UEFI crates may require `--target` flags matching repository CI.)*
