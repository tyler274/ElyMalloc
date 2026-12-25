# Changelog

All notable changes to the ElyMalloc Rust crates are documented in this file.
Versions follow [Semantic Versioning 2.0.0](https://semver.org/).

## [3.8.0] - 2026-12-25

### Added

- Standalone `.github/workflows/miri.yml` running Miri Tree Borrows with leak checking enabled (`-Zmiri-tree-borrows -Zmiri-strict-provenance` on `elymalloc-atg-bounds`, `-Zmiri-tree-borrows` on `elymalloc --all-features`).
- Additional Loom DPOR concurrency tests in `elymalloc` (`loom_double_checked_init_once_and_visibility` and `loom_spinlock_acquire_release_counter_visibility`).

### Changed

- Bumped workspace package version for `elymalloc`, `elymalloc-c`, and `elymalloc-atg-bounds` from `3.7.2` to `3.8.0` (including internal path-dependency floor in `elymalloc-c`, `release-publish.yml`, and publishable crate READMEs).
- Aligned `.github/workflows/rewrite.yaml` Kani steps to `kani-version: "0.68.0"`.
- `vma-core` and `vma-c` remain at `3.4.0` matching the AMD VMA 3.4 C ABI.
- `MI_MALLOC_VERSION` remains `30702` matching the C mimalloc 3.7.2 ABI contract.
