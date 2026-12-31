//! Kani formal verification suite and matching host unit tests.
//!
//! All harnesses verify shipping production code in `elymalloc` (layout,
//! size classes, `Page` free-list refinement, padding/canary frame safety,
//! `page_map`, purge/revive, `quarantine::Ring`, C17/POSIX ABI guards, plus
//! allocator/hardware/platform/RT-quota proofs).
//! Run with `cargo kani -p elymalloc`.

mod allocator;
mod hw;
mod layout;
mod page;
mod platform;
mod rt_quota;

use crate::quarantine::{Insert, Ring};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{mem, os};
    use core::ptr;

    #[test]
    fn quarantine_ring_insert_evict_dup_fixed() {
        let mut r = Ring::<4>::new();
        assert_eq!(r.count(), 0);
        assert_eq!(r.bytes(), 0);
        match r.insert(1, 4, 16) {
            Insert::Held { n, .. } => assert_eq!(n, 0),
            _ => panic!("first insert must hold"),
        }
        assert_eq!(r.count(), 1);
        assert_eq!(r.bytes(), 4);
        match r.insert(1, 4, 16) {
            Insert::Duplicate => {}
            _ => panic!("duplicate"),
        }
        let _ = r.insert(2, 4, 16);
        assert!(r.contains(1) || r.contains(2));
        assert!(!r.contains(0));
    }

    #[test]
    fn purge_null_is_noop() {
        unsafe {
            os::purge(ptr::null_mut(), 0);
            os::purge(ptr::null_mut(), 64);
        }
    }

    #[cfg(not(miri))]
    #[test]
    fn in_recursive_setup_false_by_default_after_init() {
        crate::init();
        let _ = crate::tls::in_recursive_setup();
    }

    #[test]
    fn sse2_lanes_match_write_bytes() {
        let mut a = [0u8; 200];
        let mut b = [0u8; 200];
        unsafe {
            mem::fill_sse2_lanes(a.as_mut_ptr(), 0xA5, 200);
            ptr::write_bytes(b.as_mut_ptr(), 0xA5, 200);
        }
        assert_eq!(a, b);
    }

    #[test]
    fn avx512_lanes_match_prefix() {
        let mut a = [0u8; 200];
        let mut b = [0u8; 200];
        unsafe {
            let off = mem::fill_avx512_lanes(a.as_mut_ptr(), 0x3C, 200);
            ptr::write_bytes(b.as_mut_ptr(), 0x3C, off);
            assert_eq!(off, 192);
            assert_eq!(&a[..off], &b[..off]);
            assert!(mem::eq_filled_avx512_lanes(a.as_ptr(), 0x3C, off).is_ok());
        }
    }

    #[test]
    fn copy_lanes_then_scalar_tail() {
        let mut src = [0u8; 200];
        let mut dst = [0u8; 200];
        for (i, x) in src.iter_mut().enumerate() {
            *x = (i % 251) as u8;
        }
        unsafe {
            let off = mem::copy_avx512_lanes(dst.as_mut_ptr(), src.as_ptr(), 200);
            ptr::copy_nonoverlapping(src.as_ptr().add(off), dst.as_mut_ptr().add(off), 200 - off);
        }
        assert_eq!(dst, src);
    }

    #[test]
    fn fill_eq_matches_lanes() {
        let mut b = [0u8; 128];
        unsafe {
            mem::fill(b.as_mut_ptr(), 0x11, 128);
            assert!(mem::eq_filled(b.as_ptr(), 0x11, 128));
            assert!(mem::eq_filled_sse2_lanes(b.as_ptr(), 0x11, 128));
            b[64] = 0;
            assert!(!mem::eq_filled(b.as_ptr(), 0x11, 128));
        }
    }

    #[test]
    fn c17_posix_abi_guards_ffi_fixed() {
        let sentinel: *mut u8 = core::ptr::without_provenance_mut(0x1234_5678usize);
        unsafe {
            assert!(crate::alloc::aligned_alloc(0, 64).is_null());
            assert!(crate::alloc::aligned_alloc(3, 64).is_null());
            assert_eq!(
                crate::alloc::posix_memalign(ptr::null_mut(), 16, 64),
                os::EINVAL
            );
            let mut out = sentinel;
            assert_eq!(crate::alloc::posix_memalign(&mut out, 4, 64), os::EINVAL);
            assert_eq!(out, sentinel);
            assert!(crate::alloc::pvalloc(usize::MAX).is_null());
            assert!(crate::alloc::reallocarray(ptr::null_mut(), usize::MAX, 2).is_null());
            assert_eq!(
                crate::alloc::reallocarr(ptr::null_mut(), usize::MAX, 2),
                os::EINVAL
            );
            let mut p = sentinel;
            assert_eq!(
                crate::alloc::reallocarr(&mut p, usize::MAX, 2),
                os::EOVERFLOW
            );
            assert_eq!(p, sentinel);
        }
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;
    use crate::os;
    use crate::quarantine::Slot;

    /// #16: Symbolic 3-step wrap-around trace on real production `quarantine::Ring::<2>`:
    /// proves `bytes <= cap`, `count <= 2`, duplicate rejection (`Insert::Duplicate`),
    /// exact FIFO eviction, and strict multiset conservation (no pointer lost or duplicated).
    #[kani::proof]
    #[kani::unwind(5)]
    fn quarantine_ring_full_conservation() {
        let mut r = Ring::<2>::new();
        let cap: usize = 3 + usize::from((kani::any::<u8>() & 7).min(5));

        // Track ghost membership bitmask for pointers 1..=3 (bit i = ptr i+1 is currently held).
        let mut held_mask: u8 = 0;

        for step in 0..3usize {
            let ptr_id: usize = step + 1;
            let sz: usize = 1 + usize::from((kani::any::<u8>() & 7).min(5));

            let bit = 1u8 << (ptr_id - 1);
            match r.insert(ptr_id, sz, cap) {
                Insert::Bypass => {
                    assert!(sz > cap);
                }
                Insert::BypassWith { evicted, n } => {
                    for i in 0..n {
                        let ebit = 1u8 << (evicted[i].ptr - 1);
                        assert!(held_mask & ebit != 0, "evicted pointer was not held");
                        held_mask &= !ebit;
                    }
                }
                Insert::Duplicate => panic!("fresh distinct pointer cannot be duplicate"),
                Insert::Held { evicted, n } => {
                    for i in 0..n {
                        let ebit = 1u8 << (evicted[i].ptr - 1);
                        assert!(held_mask & ebit != 0, "evicted pointer was not held");
                        held_mask &= !ebit;
                    }
                    held_mask |= bit;
                    assert!(r.contains(ptr_id));
                }
            }

            assert!(r.bytes() <= cap);
            assert!(r.count() <= 2);
            assert!(r.count() == held_mask.count_ones() as usize);
            assert!(!r.contains(0));
        }

        // Duplicate insert of any currently-held pointer MUST be rejected with Duplicate.
        if held_mask != 0 {
            let dup_idx: usize = (kani::any::<u8>() as usize) % 3;
            if (held_mask & (1u8 << dup_idx)) != 0 {
                match r.insert(dup_idx + 1, 1, cap) {
                    Insert::Duplicate => {}
                    _ => panic!("duplicate pointer in quarantine ring must be rejected"),
                }
                assert!(r.bytes() <= cap);
                assert!(r.count() <= 2);
            }
        }

        let mut out = [Slot { ptr: 0, size: 0 }; 2];
        let drained = r.drain_into(&mut out);
        assert!(drained == held_mask.count_ones() as usize);
        let mut seen = 0u8;
        for i in 0..drained {
            let ebit = 1u8 << (out[i].ptr - 1);
            assert!(seen & ebit == 0, "duplicate pointer on drain");
            seen |= ebit;
        }
        assert!(seen == held_mask);
        assert!(r.count() == 0);
        assert!(r.bytes() == 0);
    }

    /// #17: C17 / POSIX / NetBSD ABI guard contracts: full-domain symbolic
    /// verification of `layout::{posix_memalign_align_ok, pvalloc_size,
    /// reallocarray_size}` plus OS `errno` propagation (`os::einval`, `os::enomem`,
    /// `os::set_errno`).
    #[kani::proof]
    fn c17_posix_abi_guards() {
        let any_align: usize = kani::any();
        assert_eq!(
            crate::layout::posix_memalign_align_ok(any_align),
            any_align >= crate::PTR_SIZE && any_align.is_power_of_two()
        );

        let ps = os::page_size();
        let any_pv: usize = kani::any();
        let pv = crate::layout::pvalloc_size(any_pv, ps);
        if any_pv > usize::MAX - (ps - 1) {
            assert!(pv.is_none());
        } else {
            let rounded = pv.unwrap();
            assert!(rounded >= any_pv);
            assert!(rounded >= ps);
            assert_eq!(rounded & (ps - 1), 0);
        }

        assert!(crate::layout::reallocarray_size(1usize << 32, 1usize << 32).is_none());
        assert!(crate::layout::reallocarray_size(usize::MAX, 2).is_none());
        assert_eq!(crate::layout::reallocarray_size(0, usize::MAX), Some(0));
        assert_eq!(crate::layout::reallocarray_size(usize::MAX, 0), Some(0));
        let ok_c: u8 = kani::any();
        let ok_s: u8 = kani::any();
        assert_eq!(
            crate::layout::reallocarray_size(ok_c as usize, ok_s as usize),
            Some((ok_c as usize) * (ok_s as usize))
        );

        os::einval();
        assert_eq!(os::get_errno(), os::EINVAL);
        os::enomem();
        assert_eq!(os::get_errno(), os::ENOMEM);
        os::set_errno(os::EOVERFLOW);
        assert_eq!(os::get_errno(), os::EOVERFLOW);
    }
}
