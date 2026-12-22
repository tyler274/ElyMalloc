# vma-c

C ABI drop-in library (`libVulkanMemoryAllocator`) for AMD Vulkan Memory Allocator 3.4 (`vma*` / `Vma*`), backed by [`vma-core`](https://github.com/tyler274/ElyMalloc/tree/main3/rust/crates/vma-core).

Part of the **Elysian Systems Stack**: [PhiLia093](https://github.com/tyler274/PhiLia093) | [Elysia](https://github.com/tyler274/Elysia) | [ElyLD](https://github.com/tyler274/ElyLD) | [ElyMalloc](https://github.com/tyler274/ElyMalloc).

## Usage

Build the `cdylib` and `staticlib` artifacts from the `rust/` workspace:

```sh
cargo build --release -p vma-c
```

Link the resulting `libVulkanMemoryAllocator` library from C/C++ Vulkan applications using VMA 3.4 headers.

## Safety and Verification

- Exposes `extern "C"` wrappers delegating allocation logic to `vma-core`.
- Checked by the repository VMA 3.4 test harness and `rust/tests/tcb-unsafe-audit.sh`.

## Links and License

- Repository: https://github.com/tyler274/ElyMalloc
- Rust workspace: https://github.com/tyler274/ElyMalloc/tree/main3/rust
- License: MIT (part of ElyMalloc, derived from Microsoft [mimalloc](https://github.com/microsoft/mimalloc), MIT License).
