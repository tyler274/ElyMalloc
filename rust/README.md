<div align="center">

<img src="../doc/elymalloc-logo.png" alt="ElyMalloc: Hi♪ Love Elf♥ emblem" width="200" />

# ElyMalloc

**Hi♪ Love Elf♥: Hardened Pure-Rust Allocator Workspace**

<sub>**Elysian Systems Stack:** [PhiLia093](https://github.com/tyler274/PhiLia093) · [Elysia](https://github.com/tyler274/Elysia) · [ElyLD](https://github.com/tyler274/ElyLD) · **ElyMalloc**</sub>

</div>

ElyMalloc features Elysia's **Hi♪ Love Elf♥** motif (original fan-inspired artwork, not official HoYoverse assets).


Pure-Rust allocator (ElyMalloc) with a C ABI drop-in for C mimalloc **v3.7.2** (`libmimalloc.so.3`, `mi_*`), plus a pure-Rust AMD VMA **3.4** drop-in. Pending release: **`v3.8.3`** (previous published: `v3.8.2`) (`elymalloc` / `elymalloc-c` / `elymalloc-atg-bounds`; `vma-core` / `vma-c` stay at `3.4.0`), including `v3.8.1` Zen 5 **`19.0x-20.7x`** wall-clock / **`-36.3%` to `-41.3%`** instruction reductions (`#28`, `DAB-1148`) and `v3.8.2` EM-1/EM-2 concurrency hardening (`#29`, `DAB-1179`). See the [top-level README](../readme.md#elymalloc-v383-highlights-zen-5-performance--security-hardening) for the full table.

Crate rustdocs (`//!` / `///`) are the per-module source of truth. This README is the operator map (build, NixOS, harness).

For Rust applications, run `cargo add elymalloc` and see the [quickstart](crates/elymalloc-core/README.md).
From this directory, `cargo doc -p elymalloc --no-deps --open` builds the API
reference and `cargo test -p elymalloc --doc` runs the examples. The Rust
package does not install the C ABI libraries; build those separately below.

## Crates

| Crate | Role |
|-------|------|
| `elymalloc` | `no_std` allocator (pages, heaps, arenas). Always-on `MI_SECURE` mitigations. `GlobalAlloc` via `ElyMalloc`. |
| `elymalloc-c` | `cdylib`/`staticlib`: libc + `mi_*`, SONAME `libmimalloc.so.3` or `libmimalloc-secure.so.3`. |
| `elymalloc-harness` | Oracle, world, browsers, Bun/Serde, Leptos WASM, VMA, wasm, PGO train/use. Logic is unit-tested in the lib. |
| `vma-core` / `vma-c` | AMD VMA 3.4 C ABI (`libVulkanMemoryAllocator.so.3`). |
| `elymalloc-wasm-smoke` / `elymalloc-leptos-smoke` / `elymalloc-alloc-stress` / `elymalloc-bench` | GlobalAlloc smokes and benches. |

## Build

```
cd rust
cargo build --release -p elymalloc-c
```

This produces `target/release/libmimalloc.so` with SONAME `libmimalloc.so.3`. `cargo build --release -p elymalloc-c --features secure` produces the same mitigations with SONAME `libmimalloc-secure.so.3` (C `-DMI_SECURE=ON` / `FULL`). The harness copies that to `target/release/libmimalloc-secure.so`.

### Profile-guided optimization

The native glibc Nix package (`nix build .#elymalloc`) trains LLVM PGO by default (`enablePgo`; musl/cross stay off). Locally:

```
cd rust
cargo run --release -p elymalloc-harness -- pgo
```

Needs `llvm-profdata` on `PATH` or in rustc's sysroot (`rustup component add llvm-tools-preview`). Training runs `elymalloc-bench`, `elymalloc-alloc-stress`, and `tests/{smoke,bench,chaos}.c` under `LD_PRELOAD` of the instrumented `libmimalloc.so` (and the secure SONAME). `pgo` sets `LLVM_PROFILE_FILE`; `pgo-train` assumes the caller already set it.

`cargo check` is clean for `x86_64-unknown-linux-gnu`, `x86_64-unknown-linux-musl`, `aarch64-unknown-linux-{gnu,musl}`, `riscv64gc-unknown-linux-gnu`, `aarch64-apple-darwin`, `x86_64-pc-windows-msvc`, and `wasm32-unknown-unknown`. GitHub Actions workflow `rewrite.yaml` runs those (qemu-user for aarch64/riscv64). Musl cannot emit a `cdylib` unless `-C target-feature=-crt-static` is set (see `.cargo/config.toml`); `c_char` is `u8` on ARM/RISC-V, so path buffers use `libc::c_char` rather than `i8`.

## Test

```
cd rust
./tests/run.sh
# or: cargo test -p elymalloc-harness && cargo run -p elymalloc-harness -- run
./tests/fuzz.sh                   # longer property + heap fuzzer + chaos
# or: cargo run -p elymalloc-harness -- fuzz --steps 65536 --seed 1
```

`cargo test -p elymalloc` already runs seeded property tests (alignment, size-class bins, encoded free-list round-trips, padding canaries, quarantine ring), a sequential heap fuzzer (live-set overlap, `usable_size`, realloc prefix, calloc zeros), and a chaos monkey (threads, cross-thread `free`, `fork`). Default step counts fit CI and qemu; `MIMALLOC_CHAOS_STEPS` / `MIMALLOC_CHAOS_SEED` raise the budget. `MIMALLOC_QEMU=1` skips threads and fork. `c-abi` also compiles `tests/chaos.c` under preload.

Replay GitHub Rewrite jobs in Docker before push:

```
./tests/ci-docker.sh              # linux-x64 core + c-abi (rust:bookworm)
CROSS=1 ./tests/ci-docker.sh      # plus aarch64/riscv64 qemu smokes
./tests/ci-docker-osx.sh          # Darwin via sickcodes/Docker-OSX (needs /dev/kvm)
```

`ci-docker-osx.sh` boots [Docker-OSX](https://github.com/sickcodes/Docker-OSX) headless (SSH `user`/`alpine` on `127.0.0.1:50922`) and runs the same `cargo test` / `elymalloc-c` / `c-abi` steps as the macOS Actions job. That VM is **Intel macOS**, not `macos-14` arm64: it still hits Darwin malloc-zone `fork`, host `EAGAIN` (35), and `PROT_NONE` → `SIGBUS`. It does **not** emulate 16 KiB pages or 128 KiB slices. Hub no longer carries `sickcodes/docker-osx:auto`; the script defaults to `dickhub/docker-osx:auto`. First boot copies the disk between layers and can take 15+ minutes to SSH. `PULL=1` forces a pull; `STOP=1` stops the VM afterwards; `FORCE=1` recreates a stale container.

Nix orchestrates the same suite (glibc and musl) as flake checks. Musl uses `rust-overlay` for `rust-std` so we do not rebuild rustc against musl:

```
nix flake check
# or individually:
nix build .#checks.x86_64-linux.glibc
nix build .#checks.x86_64-linux.musl
nix build .#elymalloc-musl
# rebuild mold with this library statically linked:
nix build .#mold
nix build .#checks.x86_64-linux.mold
nix build .#vma
nix build .#checks.x86_64-linux.vma
nix build .#browsers-preload
```

Compiler suites vs C mimalloc and stock jemalloc (needs `cmake`; `wasmtime` is not required):

```
./tests/oracle-suites.sh
# rustc UI only, still under Rust / C mimalloc / jemalloc:
SUITES=rustc ./tests/oracle-suites.sh
# same as: cargo run -p elymalloc-harness -- oracle
```

This builds C mimalloc with `MI_SECURE=FULL`, locates stock `libjemalloc.so` (`JEMALLOC_SO` or nixpkgs), runs the C ABI and C++ tests against the mimalloc libraries, then compiles GCC / Clang / rustc suite programs **once with the system toolchain** and runs those same binaries under `LD_PRELOAD` of each allocator. A test PASSes only if stdout, stderr, and exit code match a run of the same binary on the system malloc. FAIL sets must not grow vs C mimalloc or jemalloc. `./tests/compiler-preload.sh` is the Rust-only slice. Jemalloc skips GCC/Clang C torture unless `JEMALLOC_FULL=1`. The oracle also links a `#[global_allocator]` stress binary with GNU ld (bfd), gold, LLVM LLD, mold, and Wild, and compiles rustc/gcc under `LD_PRELOAD` of each allocator for those linkers (`./tests/linkers.sh` / `cargo run -p elymalloc-harness -- linkers`). Nixpkgs mold is dynamically linked to C `libmimalloc-secure`; the flake overlay rebuilds mold with this rewrite **statically** linked (`nix build .#mold`). That mold has no `DT_NEEDED` mimalloc; `mi_malloc` is in the binary. `LD_PRELOAD` of another mimalloc onto it is skipped (two copies of the allocator in one process).

## WASM

`elymalloc` targets `wasm32-unknown-unknown` and `wasm32-wasip1` with **no libc, C toolchain, or emscripten**. The OS layer grows linear memory (`memory.grow`); `munmap` cannot shrink it. Threads and `mprotect` guards are no-ops (single process heap).

```
rustup target add wasm32-unknown-unknown wasm32-wasip1
# also: cargo check -p elymalloc --target wasm32-unknown-unknown
./tests/wasm-smoke.sh
```

`wasm-smoke.sh` (or `cargo run -p elymalloc-harness -- wasm-smoke`) builds a `#[global_allocator]` program for both wasm targets, asserts the module does not import libc `malloc`, runs `smoke` and `stress` (sizes, realloc, calloc, aligned, churn, OOM; sequential only) under `wasmtime`, and runs `elymalloc` unit tests on `wasm32-wasip1`.

```rust
use elymalloc::ElyMalloc;

#[global_allocator]
static ALLOC: ElyMalloc = ElyMalloc;
```

### Leptos WASM suites

[Leptos](https://github.com/leptos-rs/leptos) (`leptos` 0.8) is a Rust web framework whose reactive runtime (`reactive_graph`, plus `oco` / `either_of` / `hydration_context` / …) is a real WASM allocator workout: thousands of small heap objects, nested owners, memos, and string churn. The harness clones upstream, injects `elymalloc::ElyMalloc` as `#[global_allocator]` into those crates, and **runs** `cargo test --lib --target wasm32-wasip1` under wasmtime. Compile/link success is not enough. In-tree `elymalloc-leptos-smoke` is the same `reactive_graph` path without a network fetch. `leptos` CSR is `cargo check --target wasm32-unknown-unknown` (DOM tests need a browser; WASI already executed).

```
cd rust
./tests/leptos.sh
# or: cargo run -p elymalloc-harness -- leptos
# LEPTOS_SRC=/path/to/leptos  LEPTOS_REFRESH=1
```

## Vulkan Memory Allocator

Pure-Rust GPU heap manager with AMD [VulkanMemoryAllocator](https://github.com/GPUOpen-LibrariesAndSDKs/VulkanMemoryAllocator) **3.4** C ABI (`vma*` / `Vma*` as in `vk_mem_alloc.h` v3.4.0). Include AMD's header without `VMA_IMPLEMENTATION` (or `crates/vma-c/include/vk_mem_alloc.h`) and link `libVulkanMemoryAllocator.so.3`. Vulkan is called only through `VmaVulkanFunctions` or `libvulkan.so.1`. The virtual allocator needs no GPU.

3.4 ABI extras vs 3.3: `VmaAllocationCreateInfo::minAlignment` (power of two, or 0); `VmaVulkanFunctions::vkGetPhysicalDeviceProperties2KHR`; `vmaAllocateDedicatedMemory` / `vmaCreateDedicatedBuffer` / `vmaCreateDedicatedImage` (optional `pMemoryAllocateNext` on `VkMemoryAllocateInfo`); `vmaGetMemoryWin32Handle2` (Linux stub returns `VK_ERROR_FEATURE_NOT_PRESENT`). `vmaCreateBufferWithAlignment` remains but is obsolete - it folds into `minAlignment`. `VMA_VERSION` is `VK_MAKE_VERSION(3, 4, 0)`. SONAME stays `.so.3`.

Tests: `vma-core` unit tests use in-process fake Vulkan, including a Blender GHOST / OpenXR-style workload (Vulkan 1.2, buffer device address, mapped sequential-write vertex/index/uniform buffers, GPU-only images, pools, stats/budgets/defrag, dedicated + `minAlignment`). The harness also compiles C smokes (`vma-virtual.c`, `vma-abi-34.c`, `vma-blender.c`) against the cdylib.

```
cd rust
cargo test -p vma-core
cargo build --release -p vma-c
./tests/vma-abi.sh
# or: cargo run -p elymalloc-harness -- vma
nix build .#vma
```

## NixOS

The flake overlay adds **`pkgs.elymalloc`** and leaves **`pkgs.mimalloc`** as C mimalloc. NixOS `environment.memoryAllocator.provider` is an enum; stock nixpkgs has `"mimalloc"` but not `"elymalloc"`. This tree ships a drop-in `nixos/modules/config/malloc.nix` (the nixpkgs PR) that adds `"elymalloc"` and preloads both SONAMEs.

```nix
{
  inputs.elymalloc.url = "github:tyler274/ElyMalloc";
  # and in nixos configuration:
  imports = [ elymalloc.nixosModules.memoryAllocator ];
  environment.memoryAllocator.provider = "elymalloc";
}
```

`nixosModules.memoryAllocator` applies `overlays.default` and replaces nixpkgs `config/malloc.nix` so `"elymalloc"` is a valid provider (until that lands upstream). It defaults the provider to `"elymalloc"`.

If the overlay is already in `nixpkgs.overlays` (so mold rebuild order stays explicit), import only the malloc extension:

```nix
nixpkgs.overlays = [ elymalloc.overlays.default ];
imports = [ elymalloc.nixosModules.malloc ];
environment.memoryAllocator.provider = "elymalloc";
```

`provider = "elymalloc"` writes `${pkgs.elymalloc}/lib/libmimalloc.so` and `libmimalloc-secure.so.3` into `/etc/ld-nix.so.preload`. The C ABI/SONAME stay mimalloc; the **NixOS provider name** is ElyMalloc (`elymalloc`, lowercase like `jemalloc`).

`provider = "mimalloc"` continues to mean **C** mimalloc (`pkgs.mimalloc`). Do not overlay-replace `pkgs.mimalloc` if you want both providers. A migration hatch `overlays.replaceMimalloc` still exists for old configs.

Mitigations are always on in ElyMalloc; `elymalloc.override { secureBuild = true; }` is accepted so overlays that used C mimalloc's flag keep evaluating.

### World packages (build + run)

Packages from this machine (`NIXOS_CONFIG`, default `/etc/nixos`) are **run** as real workloads under the rewrite, C mimalloc, and libc - git, openssl, python3 (stdlib slice or store python), Node.js, gcc/g++/rustc/mold, KWin `--virtual --exit-with-session`, plasmashell, kreadconfig6, compression, e2fsprogs, … - not `--version`. PASS means stdout, stderr, and exit match libc. Rewrite-only mismatches are FAIL. Injection matches NixOS (`ld-nix.so.preload` via bubblewrap) and lists both `libmimalloc.so` and `libmimalloc-secure.so.3` so nixpkgs mold's `DT_NEEDED` binds the rewrite instead of C mimalloc. The flake check is the sandboxed subset (including python3, node, and mold).

```
nix build .#world-preload
nix build .#checks.x86_64-linux.world-preload
# PATH programs from this NixOS config:
cd rust && cargo run -p elymalloc-harness -- world
./tests/nixos-world.sh
```

A NixOS VM boots with the same `memoryAllocator` option (glibc reads `/etc/ld-nix.so.preload`):

```
nix build .#nixos-malloc
```

Firefox / Chromium / Electron are **run** as allocator smokes (startup, child `/proc/*/maps`, short headless page). Compiler-suite `LD_PRELOAD` is not a substitute. Hide-system-malloc PATH wraps are unwrapped; injection matches NixOS (`ld-nix.so.preload` via bubblewrap).

```
cd rust
# set ELECTRON / CHROMIUM if those binaries are not on PATH
./tests/browsers.sh
# or: cargo run -p elymalloc-harness -- browsers
# optional nixpkgs browsers (large): NIX_BROWSERS=1 ./tests/browsers.sh
nix build .#browsers-preload
```

A libc control must start, spawn children, and finish the page smoke. The rewrite is compared to C mimalloc (`MI_SECURE=FULL`) on the same recipe: a rewrite-only crash is a FAIL. C mimalloc skips `strdup`/`reallocarray`/`__libc_*` overrides by default (`-DMI_OVERRIDE_LIBC_EXTRAS=OFF`) so PartitionAlloc is not handed foreign pointers; both allocators should complete the smokes. Live-host allocator-exclusion wraps stay required when the OS preloads an older C mimalloc that still exports those aliases.

### Bun and Serde test suites

[Bun](https://github.com/oven-sh/bun/) (`test/js/web`, `test/js/node`, `test/js/bun` slices from the matching `bun-v*` tag) and [Serde](https://github.com/serde-rs/serde) (`cargo test --workspace --all-targets`) are **run** under the rewrite, C mimalloc, and libc. PASS means bun pass/fail/ran counts match libc, and serde stdout/stderr/exit match after stripping durations. Rewrite-only mismatches are FAIL. Cases that crash on system malloc are skipped. Injection matches NixOS (`ld-nix.so.preload` via bubblewrap) and lists both mimalloc SONAMEs.

```
cd rust
# nixpkgs bun is used if `bun` is not on PATH
# bun writes scratch under `/tmp/mimalloc-projects` (not `rust/target`) so a
# dirty Nix `path:` flake does not NAR-hash FIFOs / long paths
./tests/projects.sh
# or: cargo run -p elymalloc-harness -- projects
# PROJECTS=bun|serde|all  BUN_FULL=1  BUN_TEST='test/js/web/encoding'  BUN_SRC=  SERDE_SRC=
```

### CPython regrtest

[CPython](https://github.com/python/cpython) `Lib/test` is a real allocator workout (containers, bytes, GC, threads, pickle). NixOS `python3` ships a stub `test` package, so the harness clones matching `Lib/test` and **runs** `python3 -m test` under the rewrite, C mimalloc, and libc. PASS means regrtest result / run / fail / skip / file counts match libc. Rewrite-only mismatches are FAIL. World `python3:stdlib-slice` is a smoke, not this suite.

```
cd rust
./tests/python.sh
# or: cargo run -p elymalloc-harness -- python
# PYTHON3=  CPYTHON_SRC=  CPYTHON_REFRESH=1  CPYTHON_FULL=1  CPYTHON_TEST='test_list test_dict'
```

### Firecracker microVM

`rust/firecracker.nix` builds a guest: the nixpkgs kernel (`vmlinux`), a busybox initramfs that loads the virtio-mmio / virtio-blk / squashfs modules, and a squashfs `/nix/store` containing both cdylibs (glibc and musl), `elymalloc-harness`, gcc, the musl cc, and the `rust/tests` + `test/` sources. Init runs the suites named by `elyrun=` on the kernel command line, prints `ELYMALLOC_FC_EXIT=<rc>` on the serial console, and reboots (`reboot=k`), so Firecracker exits. A missing sentinel is exit 124.

Suites: `c-abi` (the full C ABI check against `libmimalloc.so` and `libmimalloc-secure.so.3`), `musl-smoke` (musl-built smoke / stress / chaos / aliases under `LD_PRELOAD` of both musl SONAMEs; stdout, stderr, and exit code must match the libc run), and `browsers` (only in the `NIX_BROWSERS=1` guest). Needs a read/writable `/dev/kvm`. The QEMU `nixos-malloc` test is kept.

```
nix run .#firecracker                     # c-abi,musl-smoke
nix run .#firecracker -- musl-smoke       # one suite
NIX_BROWSERS=1 ./tests/firecracker.sh     # adds browsers (large closure)
./tests/firecracker.sh --suites c-abi --dry-run
# or: cargo run -p elymalloc-harness -- firecracker  [--guest DIR] [--vcpus N] [--mem-mib M]
# FC_GUEST=  FIRECRACKER=  (nix run runner: FC_TIMEOUT= FC_VCPUS= FC_MEM_MIB= FC_LOG=)
```

### Live system

**Session (does not switch the OS).** This host already preloads C mimalloc via `/etc/ld-nix.so.preload`. Stacking that with another `LD_PRELOAD` is two allocators. `nix run .#live` hides the preload in a mount namespace (bubblewrap) and then preloads the rewrite:

```
nix run .#live -- git --version
nix run .#live -- python3 -c 'print(sum(range(10000)))'
nix run .#live          # shell with the rewrite
```

**Whole OS.** Import the overlay (after or instead of `prev.mimalloc.override { secureBuild = true; }`) and keep `environment.memoryAllocator.provider = "mimalloc"`, then `nixos-rebuild test` (or `boot` / `switch`). Mozilla/Chromium/Electron wraps that bind-mount an empty preload file stay valid.

## Secure mitigations

Always on (Graphene **light** / C `-DMI_SECURE=FULL`): encoded free lists, padding canaries with the lowest canary byte cleared, slack-byte overflow checks (`0xDE`), double-free detection, randomized page free lists, guard pages around page metadata **and at the end of every mimalloc page**, and ASLR-style gaps between OS mappings. Encoded free-list next pointers use `ptr::addr` / `with_exposed_provenance_mut` rather than `as usize` / `as *mut`. Padding fill/compare uses SSE2 (x86_64) or NEON (aarch64). Lengths ≥ 64 bytes use AVX-512 (`AVX512F`+`AVX512BW`) when the CPU and OS enable ZMM state - including Zen 5 - otherwise SSE2. Sampled object guard pages are off until `mi_theap_guarded_set_sample_rate`. Delayed-free quarantine (`mimalloc_quarantine`, KiB) and zero-on-free (`mimalloc_zero_on_free`) default to 0 (Scudo/Graphene-default would break compiler-preload). Install both `libmimalloc.so.3` and `libmimalloc-secure.so.3` so programs that `DT_NEEDED` the secure SONAME (for example nixpkgs mold) can `LD_PRELOAD` or replace the C library.

Release builds can enable C-style debug fill (`0xD0` / `0xDF`) with `--features debug-fill` (off by default; it is always on in the debug profile).

## LD_PRELOAD compiler stress

`tests/compiler-preload.sh` (Rust crate `elymalloc-harness`) compiles GCC, Clang, and rustc suite programs with the system toolchain, then runs the **same binaries** with `LD_PRELOAD`. PASS means stdout, stderr, and exit status match the system malloc - compile success is not enough. Cases that already fail with the system malloc are skipped so only allocator regressions count. `tests/oracle-suites.sh` repeats the runs under C mimalloc (`MI_SECURE=FULL`) and stock jemalloc (same binaries) and requires the Rust FAIL set to be a subset of both. Harness filters and output comparison are unit-tested (`cargo test -p elymalloc-harness`).

## Formal verification (Kani)

`elymalloc` proves layout/bin/padding integer math, a **mmap region table** and **TLS slot** model (`cfg(kani)` backends; production stays unix/`pthread`), **SIMD lane twins** (SSE2/NEON/AVX-512 nests ≡ `write_bytes` / copy / eq; no `core::arch` in Kani), and **real `Page` `init_local_free` / pop / push / `push_thread_free` / collect** (stack `Page`; 64 KiB `page::create` is out of CBMC range). Host tests cover `create` / padding / `destroy` on real mmap; Ghost-page accounting is the spec. `vma-core` proves first-fit / coalesce / `minAlignment` on a fixed-size array twin of the free list (not production `BTreeMap`). Host `cargo test` mirrors each proof with fixed inputs plus `chaos.rs`. Kani is not in nixpkgs; the flake packages the official **0.67.0** GitHub release bundle into `nix develop` (`.#kani`). The GitHub `rewrite.yaml` **kani** job uses the official Kani action and fails if proofs fail.

```
nix develop          # cargo-kani on PATH (no cargo install)
cd rust && ./tests/kani.sh
# or: cargo kani -p elymalloc && cargo kani -p vma-core
```

Without the flake shell, install via rustup:

```
cargo install --locked kani-verifier
cargo kani setup
```

The Kani OS backend is a page-prot table over a static buffer (not the unix 4 MiB segment cache or kernel `mmap`). TLS is two sequential thread ids. SIMD proofs are the integer twins; host tests compare twins to `write_bytes` and to the real `core::arch` path. Encoded free-list next pointers still use `ptr::addr` / `with_exposed_provenance_mut`.

## Benchmarks

Writes `target/malloc-bench/results.csv` plus `ns.svg`, `instructions.svg`, and `index.html` (self-contained grouped bars; no matplotlib/plotters). Allocators: glibc, `rust`, `rust-secure`, `rust-quarantine` (`mimalloc_quarantine=64` KiB; default `rust` stays off), C mimalloc `MI_SECURE=FULL` when cmake works, jemalloc (`JEMALLOC_SO`), and optional `TCMALLOC_SO` / `HARDENED_MALLOC_SO`. Plus `#[global_allocator]` via `elymalloc-bench` (`rust-global`). Reports wall time (`CLOCK_MONOTONIC`) and user-mode instruction counts (`perf_event_open` `PERF_COUNT_HW_INSTRUCTIONS`; 0 if the kernel denies counters). `BENCH_N` divides iteration counts (default `1`).

```
cd rust
./tests/bench.sh
# or: cargo run -p elymalloc-harness -- bench
cargo run --release -p elymalloc-bench
nix build .#elymalloc   # installs $out/bin/elymalloc-bench
```

`nix develop` provides `hyperfine`, `perf`, and `cargo-kani` (Kani 0.67.0 release bundle). Set `HYPERFINE=1` to also run hyperfine on the C bench binary for each allocator.
