//! Internal atomic primitive shim.
//!
//! Normally re-exports `core::sync::atomic` with zero overhead (`#![no_std]`).
//! When running exhaustive SMP concurrency verification (`RUSTFLAGS="--cfg loom"`),
//! routes tested concurrency primitives (`ArenaQuota`, `SpinLockCore`,
//! `Page::thread_free`) to `loom::sync::atomic` so Loom model-checks production
//! code directly without duplicating models.

#[cfg(not(all(test, loom)))]
#[allow(unused_imports)]
pub(crate) use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, AtomicUsize, Ordering};

#[cfg(all(test, loom))]
#[allow(unused_imports)]
pub(crate) use loom::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, AtomicUsize, Ordering};
