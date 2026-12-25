# Changelog

All notable changes to the ElyMalloc Rust crates are documented in this file.
Versions follow [Semantic Versioning 2.0.0](https://semver.org/).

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
