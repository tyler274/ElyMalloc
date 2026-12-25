//! Exhaustive SMP concurrency model-checking suite using `loom` (M9.1).
//!
//! Run with:
//! `RUSTFLAGS="--cfg loom" cargo test -p elymalloc --release --lib loom_tests -- --test-threads=1`
//!
//! Every test executes the **production** atomic algorithms (`SpinLockCore`,
//! `ArenaQuota`, `page::push_thread_free`, `page::collect`,
//! `page::pop_thread_free_one`) directly over `loom::sync::atomic`, exploring
//! all valid C++11/Rust memory-ordering interleavings without model drift.

extern crate std;

use crate::arena::{ArenaConfig, ArenaQuota};
use crate::page::{self, Block, Page, PAGE_MAGIC};
use crate::partition::PartitionRegistry;
use crate::spin::LoomSpinLock;
use crate::sync::AtomicPtr;
use core::ptr;
use loom::cell::UnsafeCell;
use loom::sync::Arc;
use loom::thread;
use std::boxed::Box;
use std::vec::Vec;

/// Heap-backed `Page` + aligned block storage with proper `loom::sync::atomic::AtomicPtr`
/// lifetime management (`ptr::write` on init, `ptr::drop_in_place` on drop).
struct LoomPageHarness {
    page_raw: *mut Page,
    area_buf: Box<[u64; 64]>, // 512 bytes, 8-byte aligned (up to 8 x 64B blocks)
}

// SAFETY: `LoomPageHarness` owns a dedicated `Page` + block slab whose
// cross-thread accesses follow ElyMalloc's single-owner / multi-producer
// `thread_free` protocol verified by Loom.
unsafe impl Send for LoomPageHarness {}
// SAFETY: Shared references only access `Page::thread_free` via Loom-tracked
// atomic operations or owner-exclusive fields after Loom synchronization.
unsafe impl Sync for LoomPageHarness {}

impl LoomPageHarness {
    const BLOCK_SIZE: usize = 64;
    const CAPACITY: u32 = 4;

    fn new() -> Self {
        let mut area_buf = Box::new([0u64; 64]);
        let area_ptr = area_buf.as_mut_ptr().cast::<u8>();

        let layout = std::alloc::Layout::new::<Page>();
        // SAFETY: `Page` is non-zero-sized and `alloc_zeroed` satisfies its
        // alignment; we immediately `ptr::write` `thread_free` before any read.
        let page_raw = unsafe { std::alloc::alloc_zeroed(layout).cast::<Page>() };
        assert!(!page_raw.is_null());

        // SAFETY: Exclusive ownership of freshly allocated `page_raw` and `area_ptr`.
        unsafe {
            ptr::write(
                &raw mut (*page_raw).thread_free,
                AtomicPtr::new(ptr::null_mut()),
            );
            (*page_raw).magic = PAGE_MAGIC;
            (*page_raw).block_size = Self::BLOCK_SIZE;
            (*page_raw).capacity = Self::CAPACITY;
            (*page_raw).used = Self::CAPACITY;
            (*page_raw).area = area_ptr;
            (*page_raw).map_base = area_ptr;
            (*page_raw).map_size = Self::CAPACITY as usize * Self::BLOCK_SIZE;
            (*page_raw).key1 = 0x1357_9BDF_2468_ACE1u64 as usize;
            (*page_raw).key2 = 0xCAFE_BABE_DEAD_BEEFu64 as usize;
            (*page_raw).local_free = ptr::null_mut();
        }

        Self { page_raw, area_buf }
    }

    /// Return the pointer to block `idx` (`0..CAPACITY`).
    fn block_ptr(&self, idx: usize) -> *mut u8 {
        assert!(idx < Self::CAPACITY as usize);
        // SAFETY: `idx * BLOCK_SIZE < area_buf` byte length (512).
        unsafe {
            self.area_buf
                .as_ptr()
                .cast::<u8>()
                .cast_mut()
                .add(idx * Self::BLOCK_SIZE)
        }
    }

    fn page(&self) -> *mut Page {
        self.page_raw
    }

    /// Walk `local_free` and return all block addresses currently linked on it.
    unsafe fn drain_local_addrs(&self) -> Vec<usize> {
        let mut out = Vec::new();
        let pg = self.page_raw;
        let mut cur = (*pg).local_free;
        while !cur.is_null() {
            assert!(out.len() <= Self::CAPACITY as usize, "cycle in local_free");
            out.push(cur as usize);
            cur = page::block_next(pg, cur);
        }
        (*pg).local_free = ptr::null_mut();
        out
    }
}

impl Drop for LoomPageHarness {
    fn drop(&mut self) {
        let layout = std::alloc::Layout::new::<Page>();
        // SAFETY: `page_raw` was allocated with `layout` and `thread_free` was
        // initialized with `ptr::write`; drop the Loom atomic before freeing.
        unsafe {
            ptr::drop_in_place(&raw mut (*self.page_raw).thread_free);
            std::alloc::dealloc(self.page_raw.cast::<u8>(), layout);
        }
    }
}

/// Sendable block address wrapper for passing raw block pointers into Loom
/// worker threads while preserving provenance.
#[derive(Clone, Copy)]
struct SendPtr(*mut u8);

// SAFETY: Each `SendPtr` is transferred uniquely to one remote-free worker
// thread for a single `page::push_thread_free` call.
unsafe impl Send for SendPtr {}

#[test]
fn loom_spinlock_mutual_exclusion_and_try_lock() {
    loom::model(|| {
        let lock = Arc::new(LoomSpinLock::new());
        let shared = Arc::new(UnsafeCell::new(0usize));

        let l1 = Arc::clone(&lock);
        let s1 = Arc::clone(&shared);
        let t1 = thread::spawn(move || {
            let mut acquired = 0usize;
            if let Some(_g) = l1.try_lock() {
                s1.with_mut(|p| {
                    // SAFETY: Protected by `LoomSpinLock`; Loom's `UnsafeCell`
                    // panics immediately on any concurrent unsynchronized access.
                    unsafe {
                        *p += 1;
                    }
                });
                acquired += 1;
            }
            {
                let _g = l1.lock();
                s1.with_mut(|p| {
                    // SAFETY: Protected by `LoomSpinLock`.
                    unsafe {
                        *p += 1;
                    }
                });
                acquired += 1;
            }
            acquired
        });

        let mut main_acquired = 0usize;
        {
            let _g = lock.lock();
            // Re-entrant `try_lock` while held must fail closed without deadlocking.
            assert!(lock.try_lock().is_none());
            shared.with_mut(|p| {
                // SAFETY: Protected by `LoomSpinLock`.
                unsafe {
                    *p += 1;
                }
            });
            main_acquired += 1;
        }
        if let Some(_g) = lock.try_lock() {
            shared.with_mut(|p| {
                // SAFETY: Protected by `LoomSpinLock`.
                unsafe {
                    *p += 1;
                }
            });
            main_acquired += 1;
        }

        let t1_acquired = t1.join().unwrap();
        let final_val = shared.with(|p| {
            // SAFETY: Both threads have joined; exclusive read.
            unsafe { *p }
        });
        assert_eq!(final_val, main_acquired + t1_acquired);
        assert!(final_val >= 2 && final_val <= 4);
    });
}

#[test]
fn loom_spinlock_three_thread_try_lock_contention() {
    loom::model(|| {
        let lock = Arc::new(LoomSpinLock::new());
        let shared = Arc::new(UnsafeCell::new(0usize));

        let mut handles = Vec::new();
        for _ in 0..2 {
            let l = Arc::clone(&lock);
            let s = Arc::clone(&shared);
            handles.push(thread::spawn(move || {
                if let Some(_g) = l.try_lock() {
                    s.with_mut(|p| {
                        // SAFETY: Protected by `LoomSpinLock`.
                        unsafe {
                            *p += 1;
                        }
                    });
                    1usize
                } else {
                    0usize
                }
            }));
        }

        let main_inc = if let Some(_g) = lock.try_lock() {
            shared.with_mut(|p| {
                // SAFETY: Protected by `LoomSpinLock`.
                unsafe {
                    *p += 1;
                }
            });
            1usize
        } else {
            0usize
        };

        let mut expected = main_inc;
        for h in handles {
            expected += h.join().unwrap();
        }
        // At least one contender must always succeed on an initially unlocked lock.
        assert!(expected >= 1 && expected <= 3);
        let actual = shared.with(|p| {
            // SAFETY: All contender threads have joined.
            unsafe { *p }
        });
        assert_eq!(actual, expected);
    });
}

#[test]
fn loom_arena_quota_try_charge_release_never_exceeds_max() {
    loom::model(|| {
        let max_bytes = 96usize;
        let quota = Arc::new(ArenaQuota::new(ArenaConfig::partition(max_bytes)));

        let q1 = Arc::clone(&quota);
        let t1 = thread::spawn(move || {
            let mut ok = 0u64;
            let mut rej = 0u64;
            if q1.try_charge(64) {
                let s = q1.stats();
                assert!(s.live_bytes <= max_bytes);
                assert!(s.peak_bytes <= max_bytes);
                q1.release(64);
                ok += 1;
            } else {
                rej += 1;
            }
            if q1.try_charge(32) {
                // Exercise atomic `rollback_charge` (failed downstream alloc).
                q1.rollback_charge(32, true);
                rej += 1;
            } else {
                rej += 1;
            }
            (ok, rej)
        });

        let mut ok_main = 0u64;
        let mut rej_main = 0u64;
        if quota.try_charge(64) {
            let s = quota.stats();
            assert!(s.live_bytes <= max_bytes);
            assert!(s.peak_bytes <= max_bytes);
            quota.release(64);
            ok_main += 1;
        } else {
            rej_main += 1;
        }

        let (ok1, rej1) = t1.join().unwrap();
        let st = quota.stats();
        assert_eq!(st.live_bytes, 0, "quota leaked bytes after all releases");
        assert!(st.peak_bytes <= max_bytes, "peak_bytes exceeded max_bytes");
        assert_eq!(st.alloc_count, ok_main + ok1);
        assert_eq!(st.quota_rejections, rej_main + rej1);
    });
}

#[test]
fn loom_arena_quota_three_thread_contention_cap() {
    loom::model(|| {
        let max_bytes = 64usize;
        let quota = Arc::new(ArenaQuota::new(ArenaConfig::hard_rt(max_bytes)));

        let mut handles = Vec::new();
        for _ in 0..2 {
            let q = Arc::clone(&quota);
            handles.push(thread::spawn(move || {
                if q.try_charge(64) {
                    let s = q.stats();
                    assert!(s.live_bytes <= max_bytes);
                    assert!(s.peak_bytes <= max_bytes);
                    q.release(64);
                    (1u64, 0u64)
                } else {
                    (0u64, 1u64)
                }
            }));
        }

        let (mut ok, mut rej) = if quota.try_charge(64) {
            let s = quota.stats();
            assert!(s.live_bytes <= max_bytes);
            assert!(s.peak_bytes <= max_bytes);
            quota.release(64);
            (1u64, 0u64)
        } else {
            (0u64, 1u64)
        };

        for h in handles {
            let (ho, hr) = h.join().unwrap();
            ok += ho;
            rej += hr;
        }
        assert!(ok >= 1, "at least one contender must charge empty quota");
        assert_eq!(ok + rej, 3);
        let st = quota.stats();
        assert_eq!(st.live_bytes, 0);
        assert_eq!(st.peak_bytes, 64);
        assert_eq!(st.alloc_count, ok);
        assert_eq!(st.quota_rejections, rej);
    });
}

#[test]
fn loom_arena_quota_concurrent_charge_and_rollback_to_checkpoint() {
    loom::model(|| {
        let max_bytes = 128usize;
        let quota = Arc::new(ArenaQuota::new(ArenaConfig::partition(max_bytes)));
        assert!(quota.try_charge(64));

        let q1 = Arc::clone(&quota);
        let t1 = thread::spawn(move || {
            let reclaimed = q1.rollback_to_checkpoint(32);
            assert!(reclaimed <= max_bytes);
            reclaimed
        });

        let charged_extra = quota.try_charge(32);
        let st_mid = quota.stats();
        assert!(st_mid.live_bytes <= max_bytes);
        assert!(st_mid.peak_bytes <= max_bytes);

        let reclaimed = t1.join().unwrap();
        let st_after = quota.stats();
        assert!(st_after.live_bytes <= max_bytes);
        assert!(st_after.peak_bytes <= max_bytes);
        // Rollback must never increase live_bytes beyond total charged bytes.
        let total_charged = 64usize + if charged_extra { 32 } else { 0 };
        assert_eq!(st_after.live_bytes + reclaimed, total_charged);

        // Drain remaining live bytes via `reset_live_bytes` (warm restart).
        let final_reclaimed = quota.reset_live_bytes();
        assert_eq!(final_reclaimed, st_after.live_bytes);
        assert_eq!(quota.stats().live_bytes, 0);
    });
}

#[test]
fn loom_cross_thread_remote_free_push_collect_and_quota() {
    let mut builder = loom::model::Builder::new();
    builder.preemption_bound = Some(2);
    builder.check(|| {
        let harness = Arc::new(LoomPageHarness::new());
        let quota = Arc::new(ArenaQuota::new(ArenaConfig::partition(256)));
        assert!(quota.try_charge(64));
        assert!(quota.try_charge(64));
        assert!(quota.try_charge(64));

        let b0 = SendPtr(harness.block_ptr(0));
        let b1 = SendPtr(harness.block_ptr(1));
        let b2 = harness.block_ptr(2);

        let h1 = Arc::clone(&harness);
        let q1 = Arc::clone(&quota);
        let t1 = thread::spawn(move || {
            // SAFETY: `b0` is a unique live block owned by `h1.page()` being
            // freed from a non-owning thread.
            unsafe {
                page::push_thread_free(h1.page(), b0.0);
            }
            q1.release(64);
        });

        let h2 = Arc::clone(&harness);
        let q2 = Arc::clone(&quota);
        let t2 = thread::spawn(move || {
            // SAFETY: `b1` is a unique live block owned by `h2.page()` being
            // freed from a non-owning thread.
            unsafe {
                page::push_thread_free(h2.page(), b1.0);
            }
            q2.release(64);
        });

        // Owner concurrently collects remote frees and frees its own local block.
        let mut recovered = Vec::new();
        // SAFETY: Owner thread has exclusive consumer ownership of `local_free`
        // and `used`, synchronized with remote producers via `thread_free` AcqRel.
        unsafe {
            page::collect(harness.page());
            recovered.extend(harness.drain_local_addrs());
            page::push_local(harness.page(), b2);
            quota.release(64);
        }

        t1.join().unwrap();
        t2.join().unwrap();

        // Final owner collection after all remote workers complete.
        // SAFETY: All remote producers have joined; exclusive owner drain.
        unsafe {
            page::collect(harness.page());
            recovered.extend(harness.drain_local_addrs());
            // Started with `used = CAPACITY (4)`, freed 3 blocks -> `used == 1`.
            assert_eq!((*harness.page()).used, LoomPageHarness::CAPACITY - 3);
        }

        recovered.sort_unstable();
        let mut expected = std::vec![b0.0 as usize, b1.0 as usize, b2 as usize];
        expected.sort_unstable();
        assert_eq!(recovered, expected, "lost or duplicated remote-free block");
        assert_eq!(quota.stats().live_bytes, 0);
    });
}

#[test]
fn loom_cross_thread_remote_free_pop_one_deterministic_and_quota() {
    loom::model(|| {
        let harness = Arc::new(LoomPageHarness::new());
        let quota = Arc::new(ArenaQuota::new(ArenaConfig::hard_rt(128)));
        assert!(quota.try_charge(64));
        assert!(quota.try_charge(64));

        let b0 = SendPtr(harness.block_ptr(0));
        let b1 = SendPtr(harness.block_ptr(1));

        let h1 = Arc::clone(&harness);
        let q1 = Arc::clone(&quota);
        let t1 = thread::spawn(move || {
            // SAFETY: `b0` is uniquely freed remotely onto `h1.page()`.
            unsafe {
                page::push_thread_free(h1.page(), b0.0);
            }
            q1.release(64);
        });

        let h2 = Arc::clone(&harness);
        let q2 = Arc::clone(&quota);
        let t2 = thread::spawn(move || {
            // SAFETY: `b1` is uniquely freed remotely onto `h2.page()`.
            unsafe {
                page::push_thread_free(h2.page(), b1.0);
            }
            q2.release(64);
        });

        // Owner concurrently executes the hard-RT O(1) single-pop path while
        // remote threads push onto `thread_free`.
        let mut recovered = Vec::new();
        // SAFETY: Owner is the sole consumer of `thread_free` (no concurrent
        // `collect` or second `pop_thread_free_one`), so no ABA can occur.
        let popped = unsafe { page::pop_thread_free_one(harness.page()) };
        if !popped.is_null() {
            // `pop_thread_free_one` must clear `block.next` before returning.
            // SAFETY: `popped` is an aligned `Block` exclusively owned now.
            unsafe {
                assert_eq!((*(popped as *const Block)).next, 0);
            }
            recovered.push(popped as usize);
        }

        t1.join().unwrap();
        t2.join().unwrap();

        // Drain whatever remains on `thread_free` via `collect`.
        // SAFETY: All producers joined; owner drains remaining nodes.
        unsafe {
            page::collect(harness.page());
            recovered.extend(harness.drain_local_addrs());
        }

        recovered.sort_unstable();
        let mut expected = std::vec![b0.0 as usize, b1.0 as usize];
        expected.sort_unstable();
        assert_eq!(
            recovered, expected,
            "pop_thread_free_one + collect lost or duplicated block"
        );
        assert_eq!(quota.stats().live_bytes, 0);
    });
}

#[test]
fn loom_partition_registry_concurrent_contention_global_cap() {
    loom::model(|| {
        let reg = Arc::new(PartitionRegistry::<2>::new(128));
        let p0 = reg.register(ArenaConfig::hard_rt(128)).unwrap();
        let p1 = reg.register(ArenaConfig::hard_rt(128)).unwrap();

        let r1 = Arc::clone(&reg);
        let t1 = thread::spawn(move || {
            let ok1 = r1.try_charge(p0, 64);
            let ok2 = r1.try_charge(p0, 64);
            if ok1 {
                r1.release(p0, 64);
            }
            (ok1, ok2)
        });

        let r2 = Arc::clone(&reg);
        let t2 = thread::spawn(move || {
            let ok1 = r2.try_charge(p1, 64);
            let ok2 = r2.try_charge(p1, 64);
            (ok1, ok2)
        });

        let _ = t1.join().unwrap();
        let _ = t2.join().unwrap();

        let snap = reg.all_partition_stats();
        let s0 = snap.partitions[p0.index()].stats.live_bytes;
        let s1 = snap.partitions[p1.index()].stats.live_bytes;
        assert!(s0 <= 128);
        assert!(s1 <= 128);
        assert_eq!(s0 + s1, snap.global.live_bytes);
        assert!(snap.global.live_bytes <= 128);
    });
}

#[test]
fn loom_partition_registry_concurrent_restart_partition_and_release() {
    loom::model(|| {
        let reg = Arc::new(PartitionRegistry::<2>::new(128));
        let p0 = reg.register(ArenaConfig::hard_rt(128)).unwrap();
        let p1 = reg.register(ArenaConfig::hard_rt(128)).unwrap();
        assert!(reg.try_charge(p0, 64));
        assert!(reg.try_charge(p1, 64));

        let r1 = Arc::clone(&reg);
        let t1 = thread::spawn(move || {
            r1.release(p0, 64);
        });

        let r2 = Arc::clone(&reg);
        let t2 = thread::spawn(move || {
            let _ = r2.restart_partition(p0, false);
        });

        t1.join().unwrap();
        t2.join().unwrap();

        let snap = reg.all_partition_stats();
        assert_eq!(snap.partitions[p0.index()].stats.live_bytes, 0);
        assert_eq!(snap.partitions[p1.index()].stats.live_bytes, 64);
        assert_eq!(snap.global.live_bytes, 64);
    });
}

#[test]
fn loom_partition_registry_concurrent_try_alloc_deterministic_and_restart() {
    loom::model(|| {
        let harness = Arc::new(LoomPageHarness::new());
        let reg = Arc::new(PartitionRegistry::<2>::new(128));
        let p0 = reg.register(ArenaConfig::hard_rt(128)).unwrap();
        let p1 = reg.register(ArenaConfig::hard_rt(128)).unwrap();

        let b0 = SendPtr(harness.block_ptr(0));
        // Seed `thread_free` with one block for deterministic pop.
        // SAFETY: `b0` is uniquely owned and `harness.page()` is freshly initialized.
        unsafe {
            page::push_thread_free(harness.page(), b0.0);
        }

        let r1 = Arc::clone(&reg);
        let h1 = Arc::clone(&harness);
        let t1 = thread::spawn(move || {
            if r1.try_charge(p0, 64) {
                // SAFETY: Sole consumer of `thread_free` in this test.
                let blk = unsafe { page::pop_thread_free_one(h1.page()) };
                if blk.is_null() {
                    r1.rollback_charge(p0, 64, false);
                } else {
                    // SAFETY: `blk` was just popped exclusively from `h1.page()`.
                    unsafe {
                        page::push_thread_free(h1.page(), blk);
                    }
                    r1.release(p0, 64);
                }
            }
        });

        let r2 = Arc::clone(&reg);
        let t2 = thread::spawn(move || {
            let _ = r2.try_charge(p1, 64);
            let _ = r2.restart_partition(p1, false);
        });

        t1.join().unwrap();
        t2.join().unwrap();

        let snap = reg.all_partition_stats();
        assert_eq!(snap.partitions[p0.index()].stats.live_bytes, 0);
        assert_eq!(snap.partitions[p1.index()].stats.live_bytes, 0);
        assert_eq!(snap.global.live_bytes, 0);
    });
}

#[test]
fn loom_partition_registry_generation_gated_slot_reuse() {
    loom::model(|| {
        let reg = Arc::new(PartitionRegistry::<1>::new(128));
        let p0_gen1 = reg.register(ArenaConfig::hard_rt(128)).unwrap();
        assert!(reg.try_charge(p0_gen1, 64));
        assert!(reg.unregister(p0_gen1).is_some());

        let p0_gen2 = reg.register(ArenaConfig::hard_rt(128)).unwrap();
        assert_ne!(p0_gen1.generation(), p0_gen2.generation());

        let r1 = Arc::clone(&reg);
        let t1 = thread::spawn(move || {
            assert!(!r1.try_charge(p0_gen1, 64));
            r1.release(p0_gen1, 64);
            assert!(r1.restart_partition(p0_gen1, false).is_none());
            assert!(r1.unregister(p0_gen1).is_none());
        });

        let r2 = Arc::clone(&reg);
        let t2 = thread::spawn(move || {
            assert!(r2.try_charge(p0_gen2, 64));
        });

        t1.join().unwrap();
        t2.join().unwrap();

        assert_eq!(reg.partition_stats(p0_gen2).unwrap().stats.live_bytes, 64);
        assert_eq!(reg.global_stats().live_bytes, 64);
    });
}

#[test]
fn loom_partition_registry_concurrent_unregister_and_register() {
    loom::model(|| {
        let reg = Arc::new(PartitionRegistry::<1>::new(128));
        let p0_gen1 = reg.register(ArenaConfig::hard_rt(128)).unwrap();
        assert!(reg.try_charge(p0_gen1, 64));

        let r1 = Arc::clone(&reg);
        let t1 = thread::spawn(move || {
            let prev = r1.unregister(p0_gen1).expect("unregister gen1");
            assert_eq!(prev.live_bytes, 64);
        });

        let r2 = Arc::clone(&reg);
        let t2 = thread::spawn(move || {
            if let Some(p0_gen2) = r2.register(ArenaConfig::hard_rt(128)) {
                assert_ne!(p0_gen2.generation(), p0_gen1.generation());
                assert!(r2.try_charge(p0_gen2, 64));
                Some(p0_gen2)
            } else {
                None
            }
        });

        t1.join().unwrap();
        let maybe_gen2 = t2.join().unwrap();

        let expected_live = match maybe_gen2 {
            Some(p0_gen2) => {
                let s = reg.partition_stats(p0_gen2).unwrap().stats.live_bytes;
                assert_eq!(s, 64);
                s
            }
            None => 0,
        };
        assert_eq!(reg.global_stats().live_bytes, expected_live);
    });
}

#[test]
fn loom_page_map_get_or_create_l2_racy_install() {
    use core::sync::atomic::{AtomicUsize, Ordering as StdOrdering};

    struct LoomL2Table {
        data: Box<[usize; 4]>,
    }

    let saw_raced_drop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let saw_raced_drop_in_model = std::sync::Arc::clone(&saw_raced_drop);
    loom::model(move || {
        let slot = Arc::new(loom::sync::atomic::AtomicPtr::<u8>::new(ptr::null_mut()));
        let alloc_count = Arc::new(AtomicUsize::new(0));
        let installed_count = Arc::new(AtomicUsize::new(0));
        let dropped_count = Arc::new(AtomicUsize::new(0));

        struct DropGuard {
            table: Option<LoomL2Table>,
            dropped: Arc<AtomicUsize>,
        }

        impl Drop for DropGuard {
            fn drop(&mut self) {
                if self.table.take().is_some() {
                    self.dropped.fetch_add(1, StdOrdering::Relaxed);
                }
            }
        }

        let mut handles = Vec::new();
        for tid in 0..2usize {
            let s = Arc::clone(&slot);
            let alc = Arc::clone(&alloc_count);
            let ins = Arc::clone(&installed_count);
            let drp = Arc::clone(&dropped_count);
            handles.push(thread::spawn(move || {
                let mut owned_win: Option<LoomL2Table> = None;
                let ptr = crate::page_map::install_l2_with(
                    &*s,
                    || {
                        alc.fetch_add(1, StdOrdering::Relaxed);
                        let mut table = LoomL2Table {
                            data: Box::new([tid + 1; 4]),
                        };
                        let raw = table.data.as_mut_ptr().cast::<u8>();
                        Some((
                            raw,
                            DropGuard {
                                table: Some(table),
                                dropped: Arc::clone(&drp),
                            },
                        ))
                    },
                    |mut g| {
                        ins.fetch_add(1, StdOrdering::Relaxed);
                        owned_win = g.table.take();
                    },
                );
                (ptr as usize, owned_win)
            }));
        }

        let r0 = handles.remove(0).join().unwrap();
        let r1 = handles.remove(0).join().unwrap();
        assert_ne!(r0.0, 0);
        assert_eq!(r0.0, r1.0, "racing threads must observe identical L2 table");
        let allocs = alloc_count.load(StdOrdering::Relaxed);
        let installed = installed_count.load(StdOrdering::Relaxed);
        let dropped = dropped_count.load(StdOrdering::Relaxed);
        assert_eq!(installed, 1, "exactly one L2 allocation may win");
        assert_eq!(
            allocs,
            installed + dropped,
            "every losing L2 allocation must be dropped immediately without leaking"
        );
        if dropped == 1 {
            saw_raced_drop_in_model.store(true, StdOrdering::Relaxed);
        }
    });
    assert!(
        saw_raced_drop.load(StdOrdering::Relaxed),
        "Loom must explore at least one racy double-allocation interleaving"
    );
}

#[test]
fn loom_arena_try_bump_offset_disjoint_and_bounded() {
    use crate::arena::Arena;
    loom::model(|| {
        // 192-byte arena with 64-byte slices: 2 threads racing for 64B (or 128B) chunks.
        let arena = Arc::new(Arena::new_loom_test(192));
        let a1 = Arc::clone(&arena);
        let t1 = thread::spawn(move || a1.try_bump_offset(64, 64, 64));
        let a2 = Arc::clone(&arena);
        let t2 = thread::spawn(move || a2.try_bump_offset(64, 64, 64));

        let r1 = t1.join().unwrap().expect("64B fits in 192B arena");
        let r2 = t2.join().unwrap().expect("second 64B fits in 192B arena");
        assert_eq!(r1.1, 64);
        assert_eq!(r2.1, 64);
        // Strictly disjoint [off1, off1 + 64) and [off2, off2 + 64) within [0, 192).
        assert!(r1.0 + r1.1 <= r2.0 || r2.0 + r2.1 <= r1.0);
        assert!(r1.0 + r1.1 <= 192 && r2.0 + r2.1 <= 192);
        assert_eq!(arena.bump_offset_ref(), 128);
        assert!(arena.try_bump_offset(128, 64, 64).is_none());
    });
}

#[test]
fn loom_fork_prepare_six_lock_order_deadlock_free() {
    loom::model(|| {
        // Exact 6-lock global hierarchy from `lib.rs::{fork_prepare, fork_parent, fork_child}`:
        // [0] INIT_LOCK -> [1] bin -> [2] tls -> [3] heap_meta -> [4] profile -> [5] os.
        let locks: Arc<[LoomSpinLock; 6]> = Arc::new([
            LoomSpinLock::new(),
            LoomSpinLock::new(),
            LoomSpinLock::new(),
            LoomSpinLock::new(),
            LoomSpinLock::new(),
            LoomSpinLock::new(),
        ]);

        let l_prep = Arc::clone(&locks);
        let fork_thread = thread::spawn(move || {
            for l in l_prep.iter() {
                l.lock_raw();
            }
            // Parent reverse release after fork_prepare.
            for l in l_prep.iter().rev() {
                // SAFETY: `fork_thread` acquired all 6 locks via `lock_raw()` above.
                unsafe {
                    l.force_unlock();
                }
            }
        });

        let l_norm = Arc::clone(&locks);
        let worker = thread::spawn(move || {
            // Normal runtime path acquiring a non-contiguous subset in strict top-down order.
            let _g0 = l_norm[0].lock();
            let _g3 = l_norm[3].lock();
            let _g5 = l_norm[5].lock();
        });

        fork_thread.join().unwrap();
        worker.join().unwrap();

        // All 6 locks must be unlocked and re-acquirable (and resettable by fork_child).
        for l in locks.iter() {
            let _g = l.lock();
        }
        // SAFETY: Exclusive post-join simulation of `fork_child` reset.
        unsafe {
            for l in locks.iter().rev() {
                l.force_unlock();
            }
        }
        for l in locks.iter() {
            assert!(l.try_lock().is_some());
        }
    });
}

#[test]
fn loom_double_checked_init_once_and_visibility() {
    loom::model(|| {
        // Mirrors `lib.rs::{INIT_DONE, INIT_LOCK}` double-checked init publish/acquire protocol.
        let init_done = Arc::new(loom::sync::atomic::AtomicBool::new(false));
        let init_lock = Arc::new(LoomSpinLock::new());
        let init_runs = Arc::new(loom::sync::atomic::AtomicUsize::new(0));
        let payload = Arc::new(UnsafeCell::new(0usize));

        let mut handles = Vec::new();
        for tid in 1usize..=2 {
            let done = Arc::clone(&init_done);
            let lock = Arc::clone(&init_lock);
            let runs = Arc::clone(&init_runs);
            let data = Arc::clone(&payload);
            handles.push(thread::spawn(move || {
                if !done.load(loom::sync::atomic::Ordering::Acquire) {
                    let _guard = lock.lock();
                    if !done.load(loom::sync::atomic::Ordering::Relaxed) {
                        runs.fetch_add(1, loom::sync::atomic::Ordering::Relaxed);
                        data.with_mut(|p| {
                            // SAFETY: Exclusively synchronized by `init_lock` before `init_done` Release.
                            unsafe {
                                *p = tid;
                            }
                        });
                        done.store(true, loom::sync::atomic::Ordering::Release);
                    }
                }
                let seen = data.with(|p| {
                    // SAFETY: `init_done` Acquire synchronizes-with the initializing Release store.
                    unsafe { *p }
                });
                assert!(seen == 1 || seen == 2);
                seen
            }));
        }

        let s1 = handles.pop().unwrap().join().unwrap();
        let s2 = handles.pop().unwrap().join().unwrap();
        assert_eq!(init_runs.load(loom::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(s1, s2);
    });
}

#[test]
fn loom_spinlock_acquire_release_counter_visibility() {
    loom::model(|| {
        let lock = Arc::new(LoomSpinLock::new());
        let counter = Arc::new(UnsafeCell::new(0usize));

        let l1 = Arc::clone(&lock);
        let c1 = Arc::clone(&counter);
        let t1 = thread::spawn(move || {
            let _g = l1.lock();
            c1.with_mut(|p| {
                // SAFETY: `l1` guarantees mutual exclusion for the increment.
                unsafe {
                    *p += 1;
                }
            });
        });

        let l2 = Arc::clone(&lock);
        let c2 = Arc::clone(&counter);
        let t2 = thread::spawn(move || {
            loop {
                if let Some(_g) = l2.try_lock() {
                    c2.with_mut(|p| {
                        // SAFETY: `l2.try_lock()` guarantees mutual exclusion for the increment.
                        unsafe {
                            *p += 1;
                        }
                    });
                    break;
                }
                thread::yield_now();
            }
        });

        t1.join().unwrap();
        t2.join().unwrap();

        let final_val = counter.with(|p| {
            // SAFETY: Both writer threads have joined.
            unsafe { *p }
        });
        assert_eq!(final_val, 2);
    });
}

/// Models `options::init()`'s exact 3-state `UNINIT -> INITING -> DONE` protocol
/// (`DAB-1179` / `EM-1`), proving a concurrent reader taking the `Acquire` fast
/// path can never observe uninitialized `0` for a security default option.
#[test]
fn loom_options_3state_init_never_observes_zero() {
    use crate::options::{INIT_DONE, INIT_INITING, INIT_UNINIT};
    use crate::sync::{AtomicU8, Ordering};
    use loom::sync::atomic::AtomicI64;

    loom::model(|| {
        let state = Arc::new(AtomicU8::new(INIT_UNINIT));
        let mte_opt = Arc::new(AtomicI64::new(0));
        let purge_opt = Arc::new(AtomicI64::new(0));
        let init_runs = Arc::new(loom::sync::atomic::AtomicUsize::new(0));

        let run_init = |st: &AtomicU8,
                        mte: &AtomicI64,
                        purge: &AtomicI64,
                        runs: &loom::sync::atomic::AtomicUsize| {
            if st.load(Ordering::Acquire) == INIT_DONE {
                return;
            }
            if st
                .compare_exchange(
                    INIT_UNINIT,
                    INIT_INITING,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_err()
            {
                while st.load(Ordering::Acquire) != INIT_DONE {
                    thread::yield_now();
                }
                return;
            }
            runs.fetch_add(1, Ordering::Relaxed);
            purge.store(1, Ordering::Relaxed);
            mte.store(1, Ordering::Relaxed);
            st.store(INIT_DONE, Ordering::Release);
        };

        let s1 = Arc::clone(&state);
        let m1 = Arc::clone(&mte_opt);
        let p1 = Arc::clone(&purge_opt);
        let r1 = Arc::clone(&init_runs);
        let t1 = thread::spawn(move || {
            run_init(&s1, &m1, &p1, &r1);
            (m1.load(Ordering::Relaxed), p1.load(Ordering::Relaxed))
        });

        let s2 = Arc::clone(&state);
        let m2 = Arc::clone(&mte_opt);
        let p2 = Arc::clone(&purge_opt);
        let r2 = Arc::clone(&init_runs);
        let t2 = thread::spawn(move || {
            run_init(&s2, &m2, &p2, &r2);
            (m2.load(Ordering::Relaxed), p2.load(Ordering::Relaxed))
        });

        assert_eq!(t1.join().unwrap(), (1, 1));
        assert_eq!(t2.join().unwrap(), (1, 1));
        assert_eq!(init_runs.load(Ordering::SeqCst), 1);
    });
}

/// Verifies `heap::maybe_retire`'s `Acquire` load on `Page::thread_free`
/// (`DAB-1179` / `EM-2`) synchronizes-with a remote `page::push_thread_free`
/// `Release` store so no remotely freed block is lost when `collect` runs.
#[test]
fn loom_maybe_retire_acquire_sees_remote_push_thread_free() {
    loom::model(|| {
        let harness = Arc::new(LoomPageHarness::new());
        let b0 = SendPtr(harness.block_ptr(0));

        let h_prod = Arc::clone(&harness);
        let producer = thread::spawn(move || {
            let block = b0;
            // SAFETY: `b0` is an allocated block owned by `h_prod`.
            unsafe {
                page::push_thread_free(h_prod.page(), block.0);
            }
        });

        let h_owner = Arc::clone(&harness);
        let owner = thread::spawn(move || {
            let pg = h_owner.page();
            // SAFETY: `pg` stays live for the duration of the Loom model.
            unsafe {
                if !(*pg)
                    .thread_free
                    .load(crate::sync::Ordering::Acquire)
                    .is_null()
                {
                    page::collect(pg);
                    h_owner.drain_local_addrs().len()
                } else {
                    0
                }
            }
        });

        producer.join().unwrap();
        let observed = owner.join().unwrap();

        // After both threads finish, total recovered blocks must equal exactly 1.
        // SAFETY: Both threads joined; exclusive owner access.
        let remaining = unsafe {
            page::collect(harness.page());
            harness.drain_local_addrs().len()
        };
        assert_eq!(observed + remaining, 1);
    });
}
