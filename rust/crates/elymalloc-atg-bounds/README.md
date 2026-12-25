# elymalloc-atg-bounds

`#![no_std]`, zero-dependency formal model and differential profiler for ElyMalloc AAG/ATG time, space, fragmentation, and cross-CCD cut-rank bounds.

Part of the **Elysian Systems Stack**: [PhiLia093](https://github.com/tyler274/PhiLia093) | [Elysia](https://github.com/tyler274/Elysia) | [ElyLD](https://github.com/tyler274/ElyLD) | [ElyMalloc](https://github.com/tyler274/ElyMalloc).

## Usage

```toml
[dependencies]
elymalloc-atg-bounds = "3.8.1"
```

Use the crate's pure integer model types to check allocation fragmentation (`frag_bps`), remote high-water marks, cross-CCD cut ranks, and conservation invariants across kernel and userspace profiles.

## Safety and Verification

- `#![no_std]` with zero runtime dependencies.
- Verified with host unit tests, strict-provenance Miri Tree Borrows, and zero-`kani::assume` Kani/CBMC harnesses.

## Links and License

- Repository: https://github.com/tyler274/ElyMalloc
- Rust workspace: https://github.com/tyler274/ElyMalloc/tree/main3/rust
- License: MIT (derived from Microsoft [mimalloc](https://github.com/microsoft/mimalloc), MIT License).
