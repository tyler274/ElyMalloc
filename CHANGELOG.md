# Changelog

All notable changes to the ElyMalloc Rust crates are documented in this file.
Versions follow [Semantic Versioning 2.0.0](https://semver.org/).

## [Unreleased]

### Added

- Added pure-safe `xtask` and colocated Verus proofs under `crates/**/proofs/`
  (`#47`, `DAB-3493`).
- Added zero-import, zero-`sorry` `ElyMallocSecure.lean` proof in
  `rust/crates/elymalloc-core/proofs/lean/` (`#48`, `DAB-3498`).

### Changed

- Read `elymalloc` version dynamically from `Cargo.toml` in Nix packaging and
  formatted with `nixfmt` (`#46`).
- Added `#![forbid(unsafe_code)]` to `elymalloc-leptos-smoke/src/main.rs` and
  formatted `rust/{browsers,firecracker,mold,vma,world}.nix` with `nixfmt`
  (`#52`, `DAB-3498`, `DAB-3495`).

### Fixed

- Fixed stale `Version: 3.7.2` in `mimalloc.pc` inside `rust/package.nix` and
  updated `.github/workflows/{semver-check,release-publish}.yml` to
  `_elysian_realm/crates/formal/elysian-release-guard/Cargo.toml` (`#48`,
  `DAB-3498`).
- Fixed Miri strict-provenance UB in `vma`/`verify` and burned down all
  `kani::assume` calls to `0` (`#50`).
- Dropped redundant outer `IrqGuard` from `GlobalAlloc::alloc_zeroed` and
  `alloc::calloc` so zeroing runs with local IRQs restored, and generated
  `mimalloc-config-version.cmake` dynamically from `Cargo.toml` (`3.8.5`,
  replacing stale `3.7.2`) (`#51`, `DAB-3498`).

## [3.8.5] - 2026-12-29

### Fixed

- **Kernel IRQ re-entrancy (`#44`, `DAB-3486`)**:
  - Added nestable RAII `IrqGuard` in `spin.rs` backed by `os::irq_save` / `os::irq_restore` (no-op on non-kernel targets) and reused it in `SpinGuard` and `SpinLockCore::try_lock` (fixing eager `then_some` to lazy `bool::then(|| ...)` caught by Loom DPOR).
  - Guarded `GlobalAlloc::{alloc, alloc_zeroed, dealloc, realloc}`, public `alloc.rs` mutation entry points, and `heap.rs` per-CPU `Theap` mutation/walk entry points so same-CPU hardware IRQs cannot corrupt `local_free` or `pages_free_direct`.

### Changed

- Updated `.github/workflows/release-publish.yml` to resolve publish versions dynamically from `cargo metadata --no-deps --format-version 1` in topological order instead of hardcoded `3.8.3` strings (`DAB-3479`).
- Bumped `elymalloc`, `elymalloc-c`, and `elymalloc-atg-bounds` from `3.8.4` to `3.8.5` (`vma-core` and `vma-c` remain at `3.4.0`; `MI_MALLOC_VERSION` remains `30702`).

## [3.8.4] - 2026-12-27

### Changed

- Bumped workspace package version to `3.8.4` (`#42`, `DAB-2091`; tagged `v3.8.4` at `439b46e`).

## [3.8.3] - 2026-12-25

### Security

- **VMA & C ABI hardening (`#32`, `DAB-1292`)**:
  - `vma-core`: Saturating byte accounting and `align_up` in `FreeListCore`; OOB, wraparound, exact-duplicate, and overlapping double-free rejection in `FreeListCore::free` with checked coalescing; `checked_guard_range`; checked `VirtualBlock::next_id` allocation.
  - `elymalloc-c`: Pure-safe `#![no_std]` `#![forbid(unsafe_code)]` `cabi_guards` module wired into `mi_calloc`, `mi_realloc`, `mi_reallocf`, `mi_free`, `mi_usable_size`, `mi_*_aligned`, `mi_posix_memalign`, and `mi_*_aligned_at`, preserving `errno` and `report_error` semantics on overflow/invalid-alignment/poison rejections.
  - `elymalloc-atg-bounds`: Added 4 Loom DPOR concurrency tests (`loom_tests.rs`).

### Changed

- Added `formal/verus/w74a_vma_cabi_invariants.rs` (14 `proof fn`s, 0 escapes) and bumped `formal/proof-ratchet.json` (`#31`, `#32`) to `verus_proof_fns: 22`, `kani_harnesses: 58`, `loom_tests: 22`, `max_verus_escapes: 0`, `max_kani_assumes: 47`.
- Published `v3.8.2` release summary and Zen 5 benchmark table in `readme.md` (`#30`, `DAB-1212`).
- Bumped `elymalloc`, `elymalloc-c`, and `elymalloc-atg-bounds` from `3.8.2` to `3.8.3` (`vma-core` and `vma-c` remain at `3.4.0` matching the AMD VMA 3.4 C ABI; `MI_MALLOC_VERSION` remains `30702`).

## [3.8.2] - 2026-12-25

### Security

- **EM-1 (`CWE-362`, `options.rs`)**: Replaced `INIT_DONE: AtomicBool` with a 3-state `INIT_STATE: AtomicU8` (`UNINIT = 0`, `INITING = 1`, `DONE = 2`) using `compare_exchange(UNINIT, INITING, AcqRel, Acquire)`, `spin_loop()` waiting while `INITING`, and `store(DONE, Release)` strictly after all default values and `apply_env()` finish. Prevents concurrent callers on the `Acquire` fast path from observing uninitialized `0` for security/default options while keeping the steady-state fast path as a single `Acquire` load.
- **EM-2 (`heap.rs`)**: Upgraded `(*page).thread_free.load(Ordering::Relaxed)` in `maybe_retire()` to `Ordering::Acquire` so empty-page retirement synchronizes-with remote `page::push_thread_free` `Release` stores before `page::destroy`.
- Added Loom DPOR tests `loom_options_3state_init_never_observes_zero` and `loom_maybe_retire_acquire_sees_remote_push_thread_free`.
- Bumped `elymalloc`, `elymalloc-c`, and `elymalloc-atg-bounds` from `3.8.1` to `3.8.2` (`vma-core` and `vma-c` remain at `3.4.0` matching the AMD VMA 3.4 C ABI).

## [3.8.1] - 2026-12-25

### Performance

19x-20x wall-clock speedup and 36%-41% instruction reduction on Cyrene Zen 5 (`elymalloc-bench --release`, best of 3 runs; zero API changes, zero weakened security invariants):

- `options::init`: `#[inline]` `Acquire` fast path eliminating `LOCK XCHG` on every `options::get()`.
- `quarantine`: track `EVER_USED` so default `free()` skips TLS ring creation, `pthread_getspecific`, and 32-slot scans; split `free_quarantine_slow` so the 1 KiB `Insert<32>` frame is never allocated when quarantine is disabled.
- `profile`: check `enabled_profiler(th)` (`#[inline]`) before `in_recursive_setup()` and `os::thread_id()` in `on_malloc`; mark `on_free` `#[inline]` with `#[cold]` slow path.
- `stats`: guard `peak.fetch_max(cur, Relaxed)` with `if cur > peak.load(Relaxed)` in `peak_add` to avoid redundant `LOCK CMPXCHG` loops on steady-state allocations.
- `tls`: check `INIT_OWNER`/`IN_BOOTSTRAP`/`CREATE_OWNER` before calling `os::thread_id()`.
- `heap`/`page`/`alloc`: add internal `malloc_bin_page`, `write_padding_on_page`, and single-pass `check_free_and_user` to eliminate duplicate `page_map::get`, `is_block_start`, `decode_padding`, and `(*page).heap.load` calls; guard `page::collect` in `maybe_retire` with relaxed null check; guard `os::reuse` on `purge_expire != 0`; short-circuit `stat_size` for non-guarded pages; remove unused private `malloc_bin` wrapper; mark `crate::init` and `page::pop_or_collect` `#[inline]`.

| Benchmark | `3.8.0` best wall / insns | `3.8.1` best wall / insns | Speedup |
| --- | --- | --- | --- |
| `malloc-free-16` (2M) | 2087.4 ms / 2.210B | 108.2 ms / 1.378B | 19.3x (-37.6% insns) |
| `malloc-free-64` (2M) | 2081.4 ms / 2.296B | 109.6 ms / 1.428B | 19.0x (-37.8% insns) |
| `malloc-free-1024` (400k) | 410.3 ms / 424.4M | 20.4 ms / 249.2M | 20.2x (-41.3% insns) |
| `malloc-free-65536` (20k) | 20.8 ms / 22.1M | 1.1 ms / 13.2M | 19.1x (-40.4% insns) |
| `calloc-64` (400k) | 413.4 ms / 460.8M | 21.3 ms / 287.2M | 19.4x (-37.7% insns) |
| `realloc-16-4096` (200k) | 450.6 ms / 511.2M | 21.8 ms / 325.8M | 20.7x (-36.3% insns) |

## [3.8.0] - 2026-12-25

### Added

- Standalone `.github/workflows/miri.yml` running Miri Tree Borrows with leak checking enabled (`-Zmiri-tree-borrows -Zmiri-strict-provenance` on `elymalloc-atg-bounds`, `-Zmiri-tree-borrows` on `elymalloc --all-features`).
- Additional Loom DPOR concurrency tests in `elymalloc` (`loom_double_checked_init_once_and_visibility` and `loom_spinlock_acquire_release_counter_visibility`).

### Changed

- Bumped workspace package version for `elymalloc`, `elymalloc-c`, and `elymalloc-atg-bounds` from `3.7.2` to `3.8.0` (including internal path-dependency floor in `elymalloc-c`, `release-publish.yml`, and publishable crate READMEs).
- Aligned `.github/workflows/rewrite.yaml` Kani steps to `kani-version: "0.68.0"`.
- `vma-core` and `vma-c` remain at `3.4.0` matching the AMD VMA 3.4 C ABI.
- `MI_MALLOC_VERSION` remains `30702` matching the C mimalloc 3.7.2 ABI contract.
