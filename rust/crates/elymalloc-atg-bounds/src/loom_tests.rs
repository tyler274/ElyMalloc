//! Exhaustive Loom DPOR concurrency models for `elymalloc-atg-bounds` (`DAB-1292`).
//!
//! Covers pure-safe lock-free reservation, byte-conservation, guard-fault latch,
//! and absorbing poison-quarantine invariants without touching `elymalloc-core`.

use loom::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use loom::sync::Arc;
use loom::thread;

const POISON_BIT: u64 = 1u64 << 63;

#[test]
fn loom_packed_budget_conservation_under_concurrent_alloc() {
    loom::model(|| {
        // High 32 bits = monotonic op generation, low 32 bits = live bytes (cap 64).
        let state = Arc::new(AtomicU64::new(0));
        let cap: u64 = 64;

        let try_reserve = move |s: &AtomicU64, bytes: u64| -> bool {
            let mut cur = s.load(Ordering::Acquire);
            loop {
                let gen = cur >> 32;
                let live = cur & 0xFFFF_FFFF;
                let Some(next_live) = live.checked_add(bytes) else {
                    return false;
                };
                if next_live > cap {
                    return false;
                }
                let next = (gen.wrapping_add(1) << 32) | next_live;
                match s.compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire) {
                    Ok(_) => return true,
                    Err(obs) => cur = obs,
                }
            }
        };

        let s1 = Arc::clone(&state);
        let s2 = Arc::clone(&state);
        let t1 = thread::spawn(move || try_reserve(&s1, 40));
        let t2 = thread::spawn(move || try_reserve(&s2, 40));

        let ok1 = t1.join().unwrap();
        let ok2 = t2.join().unwrap();
        assert_eq!(u32::from(ok1) + u32::from(ok2), 1);

        let final_state = state.load(Ordering::Acquire);
        assert_eq!(final_state & 0xFFFF_FFFF, 40);
        assert_eq!(final_state >> 32, 1);
    });
}

#[test]
fn loom_guard_page_fault_latch_single_winner() {
    loom::model(|| {
        let latched = Arc::new(AtomicBool::new(false));
        let l1 = Arc::clone(&latched);
        let l2 = Arc::clone(&latched);

        let t1 = thread::spawn(move || {
            l1.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        });
        let t2 = thread::spawn(move || {
            l2.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        });

        let w1 = t1.join().unwrap();
        let w2 = t2.join().unwrap();
        assert_ne!(w1, w2);
        assert!(latched.load(Ordering::Acquire));
    });
}

#[test]
fn loom_aligned_bump_reservation_disjoint_and_aligned() {
    loom::model(|| {
        let bump = Arc::new(AtomicU64::new(0));
        let total: u64 = 64;
        let alloc_aligned = move |b: &AtomicU64, size: u64, align: u64| -> Option<u64> {
            let mut cur = b.load(Ordering::Acquire);
            loop {
                let start = cur.checked_add(align - 1).map(|v| v & !(align - 1))?;
                let end = start.checked_add(size)?;
                if end > total {
                    return None;
                }
                match b.compare_exchange_weak(cur, end, Ordering::AcqRel, Ordering::Acquire) {
                    Ok(_) => return Some(start),
                    Err(obs) => cur = obs,
                }
            }
        };

        let b1 = Arc::clone(&bump);
        let b2 = Arc::clone(&bump);
        let t1 = thread::spawn(move || alloc_aligned(&b1, 20, 16));
        let t2 = thread::spawn(move || alloc_aligned(&b2, 20, 16));

        let r1 = t1.join().unwrap();
        let r2 = t2.join().unwrap();
        if let (Some(o1), Some(o2)) = (r1, r2) {
            assert_eq!(o1 % 16, 0);
            assert_eq!(o2 % 16, 0);
            assert!(o1 + 20 <= o2 || o2 + 20 <= o1);
            assert!(o1 + 20 <= total && o2 + 20 <= total);
        }
    });
}

#[test]
fn loom_cabi_poison_quarantine_bit_is_absorbing() {
    loom::model(|| {
        let word = Arc::new(AtomicU64::new(1));
        let w1 = Arc::clone(&word);
        let w2 = Arc::clone(&word);

        let t1 = thread::spawn(move || {
            let mut cur = w1.load(Ordering::Acquire);
            loop {
                if (cur & POISON_BIT) != 0 {
                    return false;
                }
                let next = cur.wrapping_add(1);
                match w1.compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire) {
                    Ok(_) => return true,
                    Err(obs) => cur = obs,
                }
            }
        });
        let t2 = thread::spawn(move || {
            w2.fetch_or(POISON_BIT, Ordering::AcqRel);
        });

        let _ = t1.join().unwrap();
        t2.join().unwrap();
        assert_ne!(word.load(Ordering::Acquire) & POISON_BIT, 0);
    });
}
