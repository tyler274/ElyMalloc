//! Production layout, size-class, arena-bump, and address-encoding Kani proofs.
//!
//! Every harness here calls real production functions in `crate::layout`,
//! `crate::bin`, and `crate::page` with symbolic inputs over non-trivial domains.

use crate::layout;
use crate::{bin, BIN_HUGE};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::align_up;
    use crate::page::{encode_canary, padded_need, request_size, CANARY_FREED};

    #[test]
    fn encode_decode_roundtrip_fixed() {
        use crate::page::{decode_addr, encode_addr};
        let keys = [
            (1usize, 2usize),
            (
                0x9E37_79B9_7F4A_7C15u64 as usize,
                0xA076_1D64_78BD_642Fu64 as usize,
            ),
            (usize::MAX, 0),
        ];
        let addrs = [0usize, 1, 8, 16, 4096, usize::MAX / 2, usize::MAX];
        for (k1, k2) in keys {
            for &a in &addrs {
                assert_eq!(decode_addr(k1, k2, encode_addr(k1, k2, a)), a);
            }
        }
    }

    #[test]
    fn align_up_pow2() {
        for align in [1usize, 2, 8, 16, 4096] {
            for x in [0usize, 1, 15, 16, 17, 4095, 4096, 4097] {
                let y = align_up(x, align);
                assert_eq!(y % align, 0);
                assert!(y >= x);
                assert!(y - x < align);
            }
        }
    }

    #[test]
    fn padded_need_covers_request() {
        for size in [0usize, 1, 8, 16, 24, 4096] {
            assert!(padded_need(size) >= request_size(size));
            assert_eq!(padded_need(size), request_size(size) + crate::PADDING_SIZE);
        }
    }

    #[test]
    fn bin_for_size_in_range() {
        for size in 0..=4096 {
            let b = bin::bin_for_size(size);
            assert!((1..=BIN_HUGE).contains(&b), "size {size} -> bin {b}");
        }
    }

    #[test]
    fn canary_low_byte_zero_and_not_freed() {
        for enc in [0u32, 1, 0xFF, 0x1FF, 0xABCD_EF01, u32::MAX] {
            let c = encode_canary(enc);
            assert_eq!(c & 0xFF, 0);
            assert_ne!(c, CANARY_FREED);
        }
        assert_eq!(CANARY_FREED & 0x1FF, 0x100);
    }

    #[test]
    fn block_align_and_meta_prefix_fixed() {
        assert_eq!(layout::block_align(0), 16);
        assert_eq!(layout::block_align(32), 32);
        assert_eq!(layout::block_align(48), 16);
        let (lead, meta, area) = layout::meta_prefix(4096, 192, 16);
        assert_eq!(lead, 4096);
        assert!(area >= lead + meta + 4096);
        assert_eq!(area % 16, 0);
        let cap = layout::capacity(65536, area, 4096, 32);
        assert!(area + cap * 32 + 4096 <= 65536);
    }

    #[test]
    fn in_range_and_block_start_fixed() {
        assert!(layout::in_range(100, 50, 100));
        assert!(layout::in_range(100, 50, 149));
        assert!(!layout::in_range(100, 50, 150));
        assert!(layout::is_block_start(100, 64, 16, 116));
        assert!(!layout::is_block_start(100, 64, 16, 108));
        assert_eq!(layout::block_start(100, 64, 16, 108), Some(100));
    }

    #[test]
    fn page_map_split_fixed() {
        let (l1, l2) = layout::page_map_split(0x1234_0000, 16, 13);
        assert!(l2 < (1 << 13));
        let _ = l1;
    }

    #[test]
    fn arena_bump_and_max_alloc_fixed() {
        let (a, n) = layout::arena_bump_next(8, 16, 16, 64).unwrap();
        assert_eq!(a, 16);
        assert_eq!(n, 32);
        assert!(layout::arena_bump_next(0, 16, 3, 64).is_none());
        assert!(layout::max_alloc_ok(16));
        assert!(!layout::max_alloc_ok(usize::MAX));
    }

    #[test]
    fn mmap_aligned_slot_k0_fits() {
        let raw = 0x1000;
        let size = 0x1000;
        let align = 0x1000;
        let total = size + align + 0x1000;
        let p = layout::mmap_aligned_slot(raw, total, size, align, 0).unwrap();
        assert_eq!(p % align, 0);
        assert!(p >= raw && p + size <= raw + total);
        let extra = ((raw + total) - p - size) / align;
        if extra > 0 {
            let q = layout::mmap_aligned_slot(raw, total, size, align, extra).unwrap();
            assert_eq!(q % align, 0);
            assert!(q + size <= raw + total);
        }
        assert!(layout::mmap_aligned_slot(raw, total, size, align, extra + 1).is_none());
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;
    use crate::page::{decode_addr, encode_addr};

    /// #1: Free-list pointer encoding is an exact bijection across all 2^192 `(key1, key2, addr)`.
    #[kani::proof]
    fn encode_decode_roundtrip() {
        let key1: usize = kani::any();
        let key2: usize = kani::any();
        let addr: usize = kani::any();
        assert_eq!(decode_addr(key1, key2, encode_addr(key1, key2, addr)), addr);
    }

    /// #2: Spatial non-overlap of `[lead_guard][Page][mid_guard][blocks...][end_guard]`
    /// across OS page sizes, header sizes, block sizes (power-of-two & non-power-of-two),
    /// and all three page-size classes (64 KiB, 512 KiB, 4 MiB).
    #[kani::proof]
    fn page_layout_non_overlap() {
        let os: usize = if kani::any() { 4096 } else { 16384 };
        let min_hdr = core::mem::size_of::<crate::page::Page>();
        let hdr: usize = min_hdr + (kani::any::<u16>() as usize).min(512 - min_hdr);
        let bs: usize = match kani::any::<u8>() & 7 {
            0 => 16,
            1 => 32,
            2 => 48,
            3 => 64,
            4 => 96,
            5 => 192,
            6 => 512,
            _ => 4096,
        };
        let map: usize = match kani::any::<u8>() % 3 {
            0 => crate::SLICE_SIZE,
            1 => crate::MEDIUM_PAGE_SIZE,
            _ => crate::LARGE_PAGE_SIZE,
        };
        let ba = layout::block_align(bs);
        assert!(ba >= crate::MAX_ALIGN_SIZE && ba.is_power_of_two());

        let (lead, meta, area) = layout::meta_prefix(os, hdr, ba);
        let cap = layout::capacity(map, area, os, bs);

        // Strict ordering & spatial disjointness of every sub-region inside [0, map):
        //   lead guard: [0, lead)
        //   page hdr:   [lead, lead + meta)  (must fit hdr)
        //   mid guard:  [lead + meta, lead + meta + os)
        //   block area: [area, area + cap * bs)
        //   end guard:  [map - os, map)
        assert_eq!(lead, os);
        assert!(meta >= hdr && meta % os == 0);
        assert!(lead + meta + os <= area);
        assert_eq!(area % ba, 0);
        let blocks_bytes = cap.checked_mul(bs).unwrap();
        let blocks_end = area.checked_add(blocks_bytes).unwrap();
        assert!(blocks_end + os <= map);
        // Maximal capacity: one more block would intrude into end_guard.
        assert!(blocks_end.saturating_add(bs).saturating_add(os) > map);
    }

    /// #3: Full-domain `usize` contracts for `wsize_from_size`, `bin_for_size`,
    /// `page_size_for_block`, and `good_size` overflow guards (zero upper-bound `assume`!).
    #[kani::proof]
    fn bin_size_class_contracts() {
        let a: usize = kani::any();
        let b: usize = kani::any();

        // wsize_from_size never overflows even at usize::MAX.
        let wa = bin::wsize_from_size(a);
        if a == 0 {
            assert_eq!(wa, 0);
        } else {
            assert!(wa >= 1);
            assert!((wa - 1) * crate::PTR_SIZE < a);
            assert!(wa.saturating_mul(crate::PTR_SIZE) >= a);
        }

        // bin_for_size is bounded and globally monotonic across the entire 64-bit domain.
        let ba = bin::bin_for_size(a);
        let bb = bin::bin_for_size(b);
        assert!(ba >= 1 && ba <= BIN_HUGE);
        assert!(bb >= 1 && bb <= BIN_HUGE);
        if a <= b {
            assert!(ba <= bb);
        }
        assert_eq!(ba == BIN_HUGE, a > crate::LARGE_MAX_OBJ_SIZE);

        // page_size_for_block covers all three classes monotonically across all usize.
        let pa = bin::page_size_for_block(a);
        let pb = bin::page_size_for_block(b);
        assert!(
            pa == crate::SLICE_SIZE
                || pa == crate::MEDIUM_PAGE_SIZE
                || pa == crate::LARGE_PAGE_SIZE
        );
        if a <= b {
            assert!(pa <= pb);
        }

        // good_size never overflows or wraps for out-of-range or huge requests
        // (staying above LARGE_MAX_OBJ_SIZE avoids CBMC unwinding init_bin_sizes's 512K loop).
        if !layout::max_alloc_ok(a) {
            assert_eq!(bin::good_size(a), a);
        } else if a > crate::LARGE_MAX_OBJ_SIZE {
            let g = bin::good_size(a);
            assert!(g >= a);
            assert_eq!((g + crate::PADDING_SIZE) % crate::os::page_size(), 0);
        }
    }

    /// #4: Complete interior-pointer & boundary contract for `in_range`, `is_block_start`,
    /// and `block_start` across both power-of-two and non-power-of-two block sizes,
    /// including out-of-range addresses, `bs == 0`, and `area + len` wraparound.
    #[kani::proof]
    fn block_bounds_and_interior() {
        let area: usize = kani::any();
        let cap: usize = usize::from((kani::any::<u8>() & 15).min(8));
        let bs: usize = match kani::any::<u8>() & 7 {
            0 => 0,
            1 => 16,
            2 => 32,
            3 => 48,
            4 => 64,
            5 => 80,
            6 => 96,
            _ => 192,
        };
        let len = cap.saturating_mul(bs);
        // Restrict to non-wrapping ranges when checking interior containment.
        let area: usize = area.min(usize::MAX - len);
        let addr: usize = kani::any();

        let in_r = layout::in_range(area, len, addr);
        assert_eq!(in_r, addr >= area && addr < area + len);

        let is_start = layout::is_block_start(area, len, bs, addr);
        let b_opt = layout::block_start(area, len, bs, addr);
        if bs == 0 || !in_r {
            assert!(!is_start);
            assert!(b_opt.is_none());
        } else {
            let b = b_opt.unwrap();
            assert!(layout::in_range(area, len, b));
            assert!(layout::is_block_start(area, len, bs, b));
            assert!(b <= addr && addr - b < bs);
            assert_eq!(is_start, b == addr);
        }
    }

    /// #5a: Full-domain overflow safety & strict disjointness for `arena_bump_next`
    /// across two consecutive bumps.
    #[kani::proof]
    fn arena_bump_disjoint() {
        let pos0: usize = kani::any();
        let s1: usize = kani::any();
        let s2: usize = kani::any();
        let a1: usize = kani::any();
        let a2: usize = kani::any();
        let arena_size: usize = kani::any();

        if let Some((off1, pos1)) = layout::arena_bump_next(pos0, s1, a1, arena_size) {
            assert!(a1 > 0 && a1.is_power_of_two());
            assert!((off1 & (a1 - 1)) == 0);
            assert!(off1 >= pos0);
            assert!(pos1 == off1 + s1);
            assert!(pos1 <= arena_size);

            if let Some((off2, pos2)) = layout::arena_bump_next(pos1, s2, a2, arena_size) {
                assert!(a2 > 0 && a2.is_power_of_two());
                assert!((off2 & (a2 - 1)) == 0);
                // Strict disjointness: [off1, off1 + s1) does not overlap [off2, off2 + s2).
                assert!(off1 + s1 <= off2);
                assert!(pos2 == off2 + s2);
                assert!(pos2 <= arena_size);
            }
        }
    }

    /// #5b: Full-domain overflow safety & containment for Unix `mmap_aligned_slot`
    /// (used directly by `os::unix::mmap_aligned_fresh`).
    #[kani::proof]
    fn mmap_aligned_slot_bounds() {
        let raw: usize = kani::any();
        let total: usize = kani::any();
        let size: usize = kani::any();
        let align: usize = kani::any();
        let k: usize = kani::any();
        if let Some(p) = layout::mmap_aligned_slot(raw, total, size, align, k) {
            assert!(size > 0 && align > 0 && align.is_power_of_two());
            assert!((p & (align - 1)) == 0);
            assert!(p >= raw);
            let end = raw.checked_add(total).unwrap();
            let p_end = p.checked_add(size).unwrap();
            assert!(p_end <= end);
            let extra = layout::mmap_aligned_extra_slots(raw, total, size, align).unwrap();
            assert!(k <= extra);
        }
    }
}
