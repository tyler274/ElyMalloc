<div align="center">

<img src="../../../doc/elymalloc-logo.png" alt="ElyMalloc — Hi♪ Love Elf♥ emblem" width="200" />

# ElyMalloc for Rust

**Hi♪ Love Elf♥ — `no_std` Core Allocator**

<sub>**Elysian Systems Stack:** [PhiLia093](https://github.com/tyler274/PhiLia093) · [Elysia](https://github.com/tyler274/Elysia) · [ElyLD](https://github.com/tyler274/ElyLD) · **ElyMalloc**</sub>

</div>

ElyMalloc features Elysia's **Hi♪ Love Elf♥** motif (original fan-inspired artwork, not official HoYoverse assets).


`elymalloc` is a `no_std` allocator with thread-local heaps and arenas.
It implements `GlobalAlloc` without depending on Rust's `alloc` crate. On Unix
it uses libc for OS services. It does not export a replacement C `malloc`.

## Use as the global allocator

Run `cargo add elymalloc` or add this dependency to your application's `Cargo.toml`:

```toml
[dependencies]
elymalloc = "3.7.2"
```

Declare the allocator once in the final application, not in a reusable library:

```rust
use elymalloc::ElyMalloc;

#[global_allocator]
static GLOBAL: ElyMalloc = ElyMalloc;

fn main() {
    let mut bytes = Vec::from([1_u8, 2, 3]);
    bytes.extend_from_slice(&[4, 5]);
    assert_eq!(bytes, [1, 2, 3, 4, 5]);
}
```

## Features and limits

- No features are enabled by default. `allocator-api` adds `core::alloc::Allocator`
  implementations for `ElyMalloc`, `HeapAlloc` and `ArenaAlloc` on Rust 1.100+.
- `debug-fill` enables diagnostic memory fills. Never assume a fresh allocation
  is initialized unless you used a zeroing API.
- `uefi` and `kernel` expose platform adapters. Freestanding applications must
  install backing memory hooks before allocating and keep them valid while in use.
  UEFI Boot Services cannot be used after `ExitBootServices`.
- On `wasm32-unknown-unknown` and `wasm32-wasip1`, linear memory can grow but
  cannot shrink. Do not rely on OS guard pages or thread isolation there.

Prefer Rust collections over raw pointers. For raw allocations, check for null,
initialize before reading, and free each block exactly once through the same
allocator. Encoded free lists and padding checks cannot make invalid accesses safe.

See the [Rust workspace](https://github.com/tyler274/ElyMalloc/tree/main3/rust)
for the separate C ABI build, testing and benchmarks. Licensed under MIT.
