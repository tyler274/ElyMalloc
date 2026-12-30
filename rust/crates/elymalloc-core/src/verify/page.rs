//! Production `Page`, `page_map`, padding/canary, purge/revive, and in-place
//! realloc Kani proofs.
//!
//! Every harness drives real production `crate::page` and `crate::page_map`
//! functions on symbolic inputs and checks invariants against ghost bitmask /
//! byte-frame oracles (zero disconnected toy models).
//!
//! Note: full 2^192 symbolic `(key1, key2, addr)` bijectivity is proved in
//! `verify::layout::encode_decode_roundtrip`; page-level harnesses use concrete
//! non-trivial keys so CBMC resolves pointer provenance without 64-bit barrel-shifter
//! explosion on `(*block).next` dereferences.

#[cfg(test)]
mod tests {
    #[cfg(not(miri))]
    #[test]
    fn page_create_pop_padding_destroy_fixed() {
        crate::page_map::init();
        unsafe {
            let pg = crate::page::create(2048, crate::SLICE_SIZE, core::ptr::null_mut());
            assert!(!pg.is_null());
            assert_eq!((*pg).magic, crate::page::PAGE_MAGIC);
            let p = crate::page::pop_local(pg);
            assert!(!p.is_null());
            crate::page::write_padding(p, 8);
            assert_eq!(crate::page::usable_size(pg, p), 8);
            assert!(crate::page::check_free(pg, p));
            let base = (*pg).map_base;
            crate::page::destroy(pg);
            assert!(crate::page_map::get(base).is_null());
        }
    }
}

#[cfg(kani)]
mod kani_proofs {
    use crate::os;
    use crate::page::{self, Block, Page, PAGE_MAGIC};
    use crate::page_map;
    use crate::sync::AtomicPtr;
    use core::ptr;

    const KEY1: usize = 0x9E37_79B9_7F4A_7C15u64 as usize; // odd, non-trivial rotate
    const KEY2: usize = 0xA076_1D64_78BD_642Fu64 as usize;

    #[repr(C, align(4096))]
    struct AlignedArea<const AREA: usize>([u8; AREA]);

    unsafe fn zero_page_header(
        pg: *mut Page,
        area: *mut u8,
        map_size: usize,
        cap: usize,
        bs: usize,
    ) {
        (*pg).magic = PAGE_MAGIC;
        (*pg).debug_fill_preserve = 0;
        (*pg).block_size = bs;
        (*pg).capacity = cap as u32;
        (*pg).used = 0;
        (*pg).local_free = ptr::null_mut();
        (*pg).thread_free = AtomicPtr::new(ptr::null_mut());
        (*pg).next = ptr::null_mut();
        (*pg).prev = ptr::null_mut();
        (*pg).heap = AtomicPtr::new(ptr::null_mut());
        (*pg).area = area;
        (*pg).map_base = area;
        (*pg).map_size = map_size;
        (*pg).flags = core::sync::atomic::AtomicU32::new(0);
        (*pg).key1 = KEY1;
        (*pg).key2 = KEY2;
        (*pg).subproc = ptr::null_mut();
        (*pg).arena = ptr::null_mut();
        (*pg).purge_expire = 0;
    }

    unsafe fn init_page_shuffled<const AREA: usize>(
        page: &mut Page,
        area_buf: &mut AlignedArea<AREA>,
        cap: usize,
        bs: usize,
    ) -> *mut Page {
        let pg = page as *mut Page;
        let area = area_buf.0.as_mut_ptr();
        zero_page_header(pg, area, AREA, cap, bs);
        if cap == 1 {
            (*pg).local_free = area as *mut Block;
        } else {
            page::init_local_free(pg, area, bs, cap);
        }
        pg
    }

    unsafe fn init_page_linear<const AREA: usize>(
        page: &mut Page,
        area_buf: &mut AlignedArea<AREA>,
        cap: usize,
        bs: usize,
    ) -> *mut Page {
        let pg = page as *mut Page;
        let area = area_buf.0.as_mut_ptr();
        zero_page_header(pg, area, AREA, cap, bs);
        if cap == 1 {
            (*pg).local_free = area as *mut Block;
        } else {
            let mut i = cap;
            while i > 0 {
                i -= 1;
                let b = area.add(i * bs) as *mut Block;
                page::block_set_next(pg, b, (*pg).local_free);
                (*pg).local_free = b;
            }
        }
        pg
    }

    /// Register separate `area` in the real `page_map` pointing at `page`.
    unsafe fn mapped_page<const AREA: usize>(
        page: &mut Page,
        area_buf: &mut AlignedArea<AREA>,
        cap: usize,
        bs: usize,
    ) -> *mut Page {
        let area = area_buf.0.as_mut_ptr();
        page_map::set_kani_base(area as usize);
        page_map::init();
        let pg = init_page_linear(page, area_buf, cap, bs);
        page_map::set_range(area, AREA, pg);
        pg
    }

    /// Map `raw` inside `[area, area + cap * bs)` to its 0-based block index without
    /// triggering 64-bit symbolic division in CBMC.
    #[inline]
    unsafe fn block_index(pg: *mut Page, raw: *const u8) -> usize {
        let diff = (raw as usize) - ((*pg).area as usize);
        let bs = (*pg).block_size;
        match bs {
            32 => diff >> 5,
            48 => diff / 48,
            64 => diff >> 6,
            _ => diff / bs,
        }
    }

    /// Walk an encoded free list and return `(length, bitmask_of_block_indices)`.
    /// Asserts acyclicity (no duplicate index) and valid in-range block starts.
    unsafe fn list_mask(pg: *mut Page, mut p: *mut Block, cap: u32) -> (u32, u8) {
        let mut n = 0u32;
        let mut mask = 0u8;
        while !p.is_null() {
            assert!(n < cap, "free-list cycle or length > capacity");
            let raw = p as *const u8;
            assert!(page::contains(pg, raw));
            assert!(page::is_block_start(pg, raw));
            let idx = block_index(pg, raw);
            let bit = 1u8 << idx;
            assert!(mask & bit == 0, "duplicate block in free list");
            mask |= bit;
            n += 1;
            p = page::block_next(pg, p);
        }
        (n, mask)
    }

    unsafe fn check_init_permutation<const CAP: usize>() {
        const BS: usize = 32;
        const AREA: usize = 128;
        let mut page: Page = core::mem::zeroed();
        let mut area = AlignedArea([0u8; AREA]);

        let pg = init_page_shuffled(&mut page, &mut area, CAP, BS);
        let full_mask: u8 = ((1u16 << CAP) - 1) as u8;
        let (n, mask) = list_mask(pg, (*pg).local_free, CAP as u32);
        assert!(n == CAP as u32);
        assert!(mask == full_mask);

        let mut seen = 0u8;
        let mut got = [0usize; CAP];
        for i in 0..CAP {
            let p = page::pop_local(pg);
            assert!(!p.is_null());
            assert!(page::contains(pg, p));
            assert!(page::is_block_start(pg, p));
            assert!((*(p as *mut Block)).next == 0);
            let addr = p as usize;
            for j in 0..i {
                assert!(addr + BS <= got[j] || got[j] + BS <= addr);
            }
            got[i] = addr;
            let idx = block_index(pg, p);
            let bit = 1u8 << idx;
            assert!(seen & bit == 0);
            seen |= bit;
        }
        assert!(seen == full_mask);
        assert!((*pg).used == CAP as u32);
        assert!(page::pop_local(pg).is_null());
    }

    /// #6: `init_local_free` produces an exact, acyclic permutation of all `cap`
    /// distinct, pairwise-disjoint blocks across linear (`< 4`) & shuffled (`>= 4`)
    /// capacities.
    #[kani::proof]
    #[kani::unwind(6)]
    fn page_init_permutation_and_disjoint() {
        unsafe {
            if kani::any() {
                check_init_permutation::<2>();
            } else {
                check_init_permutation::<4>();
            }
        }
    }

    /// #7: Ghost-page trace refinement on a real `Page`: symbolic pop(s), symbolic
    /// local/remote frees (`push_local` / `push_thread_free`, up to 2-block chains),
    /// and symbolic `collect` / `pop_or_collect` preserves the exact set partition
    /// `Live ⊔ LocalFree ⊔ ThreadFree == {0..cap}`, `used == |Live| + |ThreadFree|`,
    /// zero double-allocs, and acyclic encoded lists.
    #[kani::proof]
    #[kani::unwind(3)]
    fn page_ghost_refinement_trace() {
        const CAP: usize = 2;
        const BS: usize = 32;
        const FULL: u8 = (1u8 << CAP) - 1;

        let mut page: Page = unsafe { core::mem::zeroed() };
        let mut area_buf = AlignedArea([0u8; 64]);

        unsafe {
            let pg = init_page_shuffled(&mut page, &mut area_buf, CAP, BS);
            let area = (*pg).area as usize;
            let mut live_mask: u8 = 0;
            let mut thread_mask: u8 = 0;

            let p0 = page::pop_local(pg);
            let p1 = page::pop_local(pg);
            assert!(!p0.is_null() && !p1.is_null() && p0 != p1);
            let bit0 = 1u8 << (((p0 as usize) - area) >> 5);
            let bit1 = 1u8 << (((p1 as usize) - area) >> 5);
            live_mask |= bit0 | bit1;

            // Free p0 locally or remotely (thread_free).
            if kani::any() {
                page::push_local(pg, p0);
                live_mask &= !bit0;
            } else {
                page::push_thread_free(pg, p0);
                live_mask &= !bit0;
                thread_mask |= bit0;
            }

            // Optionally free p1 locally or remotely (exercises 2-node thread_free chain too).
            if kani::any() {
                if kani::any() {
                    page::push_local(pg, p1);
                    live_mask &= !bit1;
                } else {
                    page::push_thread_free(pg, p1);
                    live_mask &= !bit1;
                    thread_mask |= bit1;
                }
            }

            // Optionally pop_or_collect (auto-collects thread_free when local_free is empty).
            if kani::any() {
                let q = page::pop_or_collect(pg);
                if live_mask == FULL {
                    assert!(q.is_null());
                } else {
                    assert!(!q.is_null());
                    let qbit = 1u8 << (((q as usize) - area) >> 5);
                    assert!(live_mask & qbit == 0);
                    if (*pg)
                        .thread_free
                        .load(core::sync::atomic::Ordering::Relaxed)
                        .is_null()
                    {
                        thread_mask = 0;
                    }
                    live_mask |= qbit;
                }
            }

            let (ln, local_m) = list_mask(pg, (*pg).local_free, CAP as u32);
            let tf_head = (*pg)
                .thread_free
                .load(core::sync::atomic::Ordering::Relaxed);
            let (tn, thread_m) = list_mask(pg, tf_head, CAP as u32);
            assert!(thread_m == thread_mask);
            assert!(live_mask & local_m == 0);
            assert!(live_mask & thread_m == 0);
            assert!(local_m & thread_m == 0);
            assert!((live_mask | local_m | thread_m) == FULL);
            assert!((*pg).used == live_mask.count_ones() + tn);
            assert!((*pg).used + ln == CAP as u32);
        }
    }

    /// #8: Singleton/huge page (`capacity == 1`) lifecycle across local free,
    /// remote `push_thread_free` + `collect`, and reuse.
    #[kani::proof]
    #[kani::unwind(6)]
    fn page_singleton_lifecycle() {
        let mut page: Page = unsafe { core::mem::zeroed() };
        let mut area = AlignedArea([0u8; 64]);

        unsafe {
            let pg = init_page_linear(&mut page, &mut area, 1, 64);
            let p1 = page::pop_local(pg);
            assert!(p1 == (*pg).area);
            assert!((*pg).used == 1);
            assert!(page::pop_local(pg).is_null());

            if kani::any() {
                page::push_local(pg, p1);
                assert!((*pg).used == 0);
            } else {
                page::push_thread_free(pg, p1);
                assert!(page::pop_local(pg).is_null());
                page::collect(pg);
                assert!((*pg).used == 0);
            }

            let p2 = page::pop_or_collect(pg);
            assert!(p2 == (*pg).area);
            assert!((*pg).used == 1);
            assert!(page::pop_or_collect(pg).is_null());
        }
    }

    /// #9: Any corrupted `Block.next` that decodes outside valid block starts
    /// MUST abort via `os::efault()` (no silent wild pointer dereference).
    #[kani::proof]
    #[kani::should_panic]
    #[kani::unwind(6)]
    fn page_corrupt_next_always_aborts() {
        let mut page: Page = unsafe { core::mem::zeroed() };
        let mut area = AlignedArea([0u8; 64]);

        unsafe {
            let pg = init_page_linear(&mut page, &mut area, 2, 32);
            let p = page::pop_local(pg);
            page::push_local(pg, p);
            let b = p as *mut Block;
            let pg_addr = pg.addr();
            let area = (*pg).area.addr();
            let mut decoded_bad: usize = kani::any();
            if decoded_bad == pg_addr || decoded_bad == area || decoded_bad == area + 32 {
                decoded_bad = area.wrapping_add(16);
            }
            let corrupt = page::encode_addr((*pg).key1, (*pg).key2, decoded_bad);
            (*b).next = corrupt;
            let _ = page::block_next(pg, b);
        }
    }

    /// #10: Real `write_padding` / `usable_size` / `allocated_size` / `check_free`
    /// through real `page_map`: exact usable size, user payload preservation,
    /// first free succeeds, second free is rejected with `EAGAIN` (`CANARY_FREED`).
    #[kani::proof]
    #[kani::unwind(6)]
    fn padding_canary_usable_and_double_free() {
        const BS: usize = 32;
        const BSIZE: usize = BS - crate::PADDING_SIZE;
        let user_size: usize = 20 + usize::from((kani::any::<u8>() & 7).min((BSIZE - 20) as u8));
        let fill_first: u8 = kani::any();
        let fill_last: u8 = kani::any();

        let mut page: Page = unsafe { core::mem::zeroed() };
        let mut area = AlignedArea([0u8; 64]);

        unsafe {
            let pg = mapped_page(&mut page, &mut area, 2, BS);
            let p = (*pg).area;
            (*pg).used = 1;
            (*pg).local_free = p.add(BS) as *mut Block;
            page::write_padding(p, user_size);

            *p = fill_first;
            *p.add(user_size - 1) = fill_last;
            assert!(page::usable_size(pg, p) == user_size);
            assert!(page::allocated_size(pg, p) == BS);
            assert!(*p == fill_first);
            assert!(*p.add(user_size - 1) == fill_last);

            assert!(page::check_free(pg, p));
            assert!(!page::check_free(pg, p));
            assert!(os::get_errno() == os::EAGAIN);
        }
    }

    /// #11: Any single-byte write past `user_size` into checked slack (`DEBUG_PADDING`)
    /// or into the 4-byte canary MUST be detected by `check_free` (`false` + `EFAULT`/`EAGAIN`).
    #[kani::proof]
    #[kani::unwind(6)]
    fn padding_overflow_detection() {
        const BS: usize = 32;
        const BSIZE: usize = BS - crate::PADDING_SIZE;
        let user_size: usize = 20 + usize::from((kani::any::<u8>() & 7).min((BSIZE - 21) as u8));
        let raw_delta: u8 = kani::any();
        let xor_delta: u8 = if raw_delta == 0 { 1 } else { raw_delta };

        let mut page: Page = unsafe { core::mem::zeroed() };
        let mut area = AlignedArea([0u8; 64]);

        unsafe {
            let pg = mapped_page(&mut page, &mut area, 2, BS);
            let p = (*pg).area;
            (*pg).used = 1;
            (*pg).local_free = p.add(BS) as *mut Block;
            page::write_padding(p, user_size);

            if kani::any() {
                let checked = (BSIZE - user_size).min(crate::MAX_ALIGN_SIZE);
                let off: usize = usize::from((kani::any::<u8>() & 31).min((checked - 1) as u8));
                let target = p.add(user_size + off);
                *target ^= xor_delta;
            } else {
                let off: usize = usize::from(kani::any::<u8>() & 3);
                let target = p.add(BSIZE + off);
                *target ^= xor_delta;
            }

            assert!(!page::check_free(pg, p));
            let err = os::get_errno();
            assert!(err == os::EFAULT || err == os::EAGAIN);
        }
    }

    /// #12: Frame non-interference: allocating, writing, padding, and freeing block `p2`
    /// on the same `Page` never mutates any user byte or padding/canary of live block `p1`.
    #[kani::proof]
    #[kani::unwind(4)]
    fn padding_frame_non_interference() {
        const BS: usize = 32;
        const BSIZE: usize = BS - crate::PADDING_SIZE; // 24
        let u1: usize = 22 + usize::from((kani::any::<u8>() & 3).min((BSIZE - 22) as u8));
        let u2: usize = 22 + usize::from((kani::any::<u8>() & 3).min((BSIZE - 22) as u8));
        let b1: u8 = kani::any();
        let b2: u8 = kani::any();
        let probe: usize = usize::from((kani::any::<u8>() & 31).min((u1 - 1) as u8));

        let mut page: Page = unsafe { core::mem::zeroed() };
        let mut area = AlignedArea([0u8; 64]);

        unsafe {
            let pg = mapped_page(&mut page, &mut area, 2, BS);
            let p1 = (*pg).area;
            let p2 = p1.add(BS);
            (*pg).used = 2;
            (*pg).local_free = ptr::null_mut();
            assert!(!p1.is_null() && !p2.is_null() && p1 != p2);

            page::write_padding(p1, u1);
            *p1 = b1;
            *p1.add(probe) = b1;
            *p1.add(u1 - 1) = b1;

            page::write_padding(p2, u2);
            *p2 = b2;
            *p2.add(u2 - 1) = b2;
            assert!(page::check_free(pg, p2));
            page::push_local(pg, p2);

            assert!(page::usable_size(pg, p1) == u1);
            assert!(*p1 == b1);
            assert!(*p1.add(probe) == b1);
            assert!(*p1.add(u1 - 1) == b1);
            assert!(page::check_free(pg, p1));
        }
    }

    /// #13: Real `try_realloc_in_place` and `realloc_is_in_place` contracts:
    /// exact `usable_size` update, prefix preservation, and non-mutation on failure.
    #[kani::proof]
    #[kani::unwind(4)]
    fn realloc_in_place_contracts() {
        const BS: usize = 32;
        const BSIZE: usize = BS - crate::PADDING_SIZE; // 24
        let old_sz: usize = 22 + usize::from((kani::any::<u8>() & 3).min((BSIZE - 22) as u8));
        let new_sz: usize = 21 + usize::from((kani::any::<u8>() & 7).min((BSIZE + 1 - 21) as u8));
        let val: u8 = kani::any();
        let keep = old_sz.min(new_sz);
        let probe: usize = usize::from((kani::any::<u8>() & 31).min((keep - 1) as u8));

        let mut page: Page = unsafe { core::mem::zeroed() };
        let mut area = AlignedArea([0u8; 64]);

        unsafe {
            let pg = mapped_page(&mut page, &mut area, 2, BS);
            let p = (*pg).area;
            (*pg).used = 1;
            (*pg).local_free = p.add(BS) as *mut Block;
            page::write_padding(p, old_sz);
            *p = val;
            *p.add(probe) = val;
            *p.add(keep - 1) = val;

            let can_keep = page::realloc_is_in_place(pg, old_sz, new_sz);
            if new_sz > BSIZE {
                assert!(!can_keep);
            }

            let ok = page::try_realloc_in_place(p, new_sz);
            assert!(ok == (new_sz <= BSIZE));
            assert!(*p == val);
            assert!(*p.add(probe) == val);
            assert!(*p.add(keep - 1) == val);

            if ok {
                assert!(page::usable_size(pg, p) == new_sz);
            } else {
                assert!(page::usable_size(pg, p) == old_sz);
            }
            assert!(page::check_free(pg, p));
        }
    }

    /// #14: Real `page_map::{init, set_range, get, clear_range}` across multiple
    /// slices: every byte in a multi-slice page resolves to its `Page*`,
    /// disjoint pages do not alias, and `clear_range` clears only the target page.
    #[kani::proof]
    #[kani::unwind(4)]
    fn page_map_multi_slice_soundness() {
        const KANI_SLICE: usize = 4096; // matches page_map::MAP_SLICE_SHIFT == 12 under cfg(kani)
        let p1_slices: usize = if kani::any() { 1 } else { 2 };
        let p1_bytes = p1_slices * KANI_SLICE;
        let p2_bytes = KANI_SLICE;
        let off1: usize = (kani::any::<u16>() as usize & ((2 * KANI_SLICE) - 1)).min(p1_bytes - 1);
        let off2: usize = kani::any::<u16>() as usize & (KANI_SLICE - 1);

        unsafe {
            const BASE: usize = 0x1_0000;
            page_map::set_kani_base(BASE);
            page_map::init();
            // P1 spans slices 0..=1 (or 0); P2 spans slice 3 (different slice, same L2) or slice 8 (L1=1).
            let p1_base = BASE as *mut u8;
            let p2_slice: usize = if kani::any() { 3 } else { 8 };
            let p2_base = (BASE + p2_slice * KANI_SLICE) as *mut u8;
            let mut pg1 = core::mem::zeroed::<Page>();
            let mut pg2 = core::mem::zeroed::<Page>();
            let pg1_ptr: *mut Page = &mut pg1;
            let pg2_ptr: *mut Page = &mut pg2;

            assert!(page_map::get(ptr::null()).is_null());
            page_map::set_range(p1_base, p1_bytes, pg1_ptr);
            page_map::set_range(p2_base, p2_bytes, pg2_ptr);

            assert!(page_map::get(p1_base.wrapping_add(off1)) == pg1_ptr);
            assert!(page_map::get(p2_base.wrapping_add(off2)) == pg2_ptr);

            page_map::clear_range(p1_base, p1_bytes);
            assert!(page_map::get(p1_base.wrapping_add(off1)).is_null());
            assert!(page_map::get(p2_base.wrapping_add(off2)) == pg2_ptr);
        }
    }

    unsafe fn check_purge_revive<const CAP: usize>(pre_alloc: bool, use_collect_entry: bool) {
        const BS: usize = 32;
        let full: u8 = (1u8 << CAP) - 1;
        let mut page: Page = core::mem::zeroed();
        let mut area_buf = AlignedArea([0u8; 128]);
        let pg = &mut page as *mut Page;
        let area = area_buf.0.as_mut_ptr();
        zero_page_header(pg, area, CAP * BS, CAP, BS);

        if pre_alloc {
            page::init_local_free(pg, area, BS, CAP);
            let tmp = page::pop_local(pg);
            assert!(!tmp.is_null());
            assert!(page::contains(pg, tmp));
            page::push_local(pg, tmp);
            assert!((*pg).used == 0);
        }

        page::after_purge(pg);
        assert!((*pg).is_purged());
        assert!((*pg).local_free.is_null());

        // First pop revives the purged page, clears FLAG_PURGED, and returns 1 block.
        let p0 = if use_collect_entry {
            page::pop_or_collect(pg)
        } else {
            page::pop_local(pg)
        };
        assert!(!(*pg).is_purged());
        assert!(!p0.is_null());
        assert!(page::contains(pg, p0));
        assert!(page::is_block_start(pg, p0));
        assert!((*pg).used == 1);

        let idx0 = ((p0 as usize) - (area as usize)) / BS;
        assert!(idx0 < CAP);
        let bit0 = 1u8 << idx0;
        // Remaining CAP - 1 blocks on local_free must be acyclic, distinct, and disjoint from p0.
        let (rem_n, rem_mask) = list_mask(pg, (*pg).local_free, CAP as u32);
        assert!(rem_n == (CAP - 1) as u32);
        assert!(rem_mask & bit0 == 0);
        assert!((rem_mask | bit0) == full);

        // Re-freeing p0 and re-purging returns the page cleanly to purged state.
        page::push_local(pg, p0);
        assert!((*pg).used == 0);
        page::after_purge(pg);
        assert!((*pg).is_purged());
        assert!((*pg).local_free.is_null());
    }

    /// #15: Symbolic `after_purge` -> `pop_local`/`pop_or_collect` -> `revive_purged`
    /// across singleton (`cap=1`), linear (`cap=2`), and shuffled (`cap=4`) pages
    /// with symbolic entry path (`pop_local` vs `pop_or_collect`) and optional pre-purge
    /// alloc/free activity.
    #[kani::proof]
    #[kani::unwind(6)]
    fn page_purge_and_revive_soundness() {
        let pre_alloc: bool = kani::any();
        let use_collect_entry: bool = kani::any();
        unsafe {
            match kani::any::<u8>() % 3 {
                0 => check_purge_revive::<1>(pre_alloc, use_collect_entry),
                1 => check_purge_revive::<2>(pre_alloc, use_collect_entry),
                _ => check_purge_revive::<4>(pre_alloc, use_collect_entry),
            }
        }
    }
}
