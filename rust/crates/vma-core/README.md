# vma-core

Pure-Rust Vulkan Memory Allocator matching the AMD VMA 3.4 C ABI contract.

Part of the **Elysian Systems Stack**: [PhiLia093](https://github.com/tyler274/PhiLia093) | [Elysia](https://github.com/tyler274/Elysia) | [ElyLD](https://github.com/tyler274/ElyLD) | [ElyMalloc](https://github.com/tyler274/ElyMalloc).

## Usage

```toml
[dependencies]
vma-core = "3.4.0"
```

For C/C++ consumers seeking a `libVulkanMemoryAllocator` shared or static library, see the companion [`vma-c`](https://github.com/tyler274/ElyMalloc/tree/main3/rust/crates/vma-c) crate.

## Safety and Verification

- Built and checked across host unit tests, clippy, and the repository's `tcb-unsafe-audit.sh` gate.
- On non-`wasm32` targets, uses `libc` for minimal platform integration.

## Links and License

- Repository: https://github.com/tyler274/ElyMalloc
- Rust workspace: https://github.com/tyler274/ElyMalloc/tree/main3/rust
- License: MIT (part of ElyMalloc, derived from Microsoft [mimalloc](https://github.com/microsoft/mimalloc), MIT License).
