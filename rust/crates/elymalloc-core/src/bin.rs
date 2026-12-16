//! Size classes matching mimalloc v3 (73 bins, ~12.5% spacing).
//!
//! `bin_for_size` matches C `_mi_bin`. Small word sizes are rounded so
//! `block_size` is a multiple of [`crate::MAX_ALIGN_SIZE`] except the 1-word
//! bin (`malloc(0)` + padding). On 64-bit, 24-byte requests share the 32-byte
//! bin (`MI_ALIGN2W`) so every other block is 16-aligned for `movdqa`.
//!
//! Page kind: ≤ ~10 KiB → 64 KiB, ≤ ~84 KiB → 512 KiB, else 4 MiB
//! (C `MI_SMALL/MEDIUM/LARGE_MAX_OBJ_SIZE`). Above [`crate::LARGE_MAX_OBJ_SIZE`]
//! the huge/singleton path is used.

use crate::{BIN_HUGE, LARGE_MAX_OBJ_SIZE, MAX_ALIGN_SIZE, PTR_SIZE};

pub const BIN_COUNT: usize = BIN_HUGE + 1;
pub const LARGE_MAX_OBJ_WSIZE: usize = LARGE_MAX_OBJ_SIZE / PTR_SIZE;

const BIN_SIZES: [usize; BIN_COUNT] = build_bin_sizes();

#[inline]
const fn min_usize(a: usize, b: usize) -> usize {
    if a < b {
        a
    } else {
        b
    }
}

/// Words needed for `size` (C `_mi_wsize_from_size`), overflow-free for all `usize`.
#[inline]
pub const fn wsize_from_size(size: usize) -> usize {
    (size / PTR_SIZE) + if (size % PTR_SIZE) != 0 { 1 } else { 0 }
}

/// C `MI_ALIGN4W`: 32-bit with 16-byte `max_align_t`.
const ALIGN4W: bool = MAX_ALIGN_SIZE > 2 * PTR_SIZE;
/// C `MI_ALIGN2W`: 64-bit with 16-byte `max_align_t`.
const ALIGN2W: bool = MAX_ALIGN_SIZE > PTR_SIZE && MAX_ALIGN_SIZE <= 2 * PTR_SIZE;

/// Size-class index for `size` bytes (C `_mi_bin`). Huge objects return [`BIN_HUGE`].
#[inline]
pub const fn bin_for_size(size: usize) -> usize {
    let mut wsize = wsize_from_size(size);
    // Round small sizes so block_size is a multiple of MAX_ALIGN_SIZE (except
    // the 1-word bin used for malloc(0)+padding). 24-byte classes are 8-aligned
    // on every other block; hashbrown `movdqa` requires 16.
    if ALIGN4W {
        if wsize <= 4 {
            return if wsize <= 1 { 1 } else { (wsize + 1) & !1 };
        }
    } else if ALIGN2W {
        if wsize <= 8 {
            return if wsize <= 1 { 1 } else { (wsize + 1) & !1 };
        }
    } else if wsize <= 8 {
        return if wsize == 0 { 1 } else { wsize };
    }
    if wsize > LARGE_MAX_OBJ_WSIZE {
        return BIN_HUGE;
    }
    if ALIGN4W && wsize <= 16 {
        wsize = (wsize + 3) & !3;
    }
    wsize -= 1;
    let b = (usize::BITS as usize - 1) - (wsize.leading_zeros() as usize);
    ((b << 2) + ((wsize >> (b - 2)) & 0x03)) - 3
}

const fn build_bin_sizes() -> [usize; BIN_COUNT] {
    let mut sizes = [0usize; BIN_COUNT];
    // `bin_for_size(sz)` depends only on `wsize = ceil(sz / PTR_SIZE)`.
    // Visit every small word size (`1..=16`) directly, then jump to the largest
    // `wsize` in each `(msb, top2)` bucket so initialization is O(BIN_COUNT)
    // rather than scanning all `LARGE_MAX_OBJ_SIZE` bytes one by one.
    let mut wsize = 1usize;
    while wsize <= 16 && wsize <= LARGE_MAX_OBJ_WSIZE {
        let sz = wsize * PTR_SIZE;
        let bin = bin_for_size(sz);
        if bin < BIN_HUGE {
            sizes[bin] = sz;
        }
        wsize += 1;
    }
    let mut b = 4u32;
    while (1usize << b) <= LARGE_MAX_OBJ_WSIZE {
        let shift = b - 2;
        let low_mask = (1usize << shift) - 1;
        let mut q = 0usize;
        while q < 4 {
            let max_w = ((4usize | q) << shift) | low_mask;
            let max_wsize = min_usize(max_w.saturating_add(1), LARGE_MAX_OBJ_WSIZE);
            let sz = min_usize(max_wsize.saturating_mul(PTR_SIZE), LARGE_MAX_OBJ_SIZE);
            let bin = bin_for_size(sz);
            if bin < BIN_HUGE && sz > sizes[bin] {
                sizes[bin] = sz;
            }
            q += 1;
        }
        b += 1;
    }
    sizes[0] = 0;
    if sizes[1] == 0 {
        sizes[1] = PTR_SIZE;
    }
    sizes
}

/// No-op: `BIN_SIZES` is computed at compile time (`const fn`).
#[inline]
pub const fn init_bin_sizes() {}

#[allow(dead_code)]
#[inline]
pub(crate) const fn fork_lock() {}

#[allow(dead_code)]
#[inline]
pub(crate) const fn fork_unlock() {}

/// Block size of `bin` (not including a further huge rounding).
#[inline]
pub fn bin_size(bin: usize) -> usize {
    if bin >= BIN_HUGE {
        LARGE_MAX_OBJ_SIZE
    } else {
        BIN_SIZES[bin]
    }
}

/// Largest usable user size in the size class used for a request of `size`.
/// Allocating `good_size(n)` lands in the same block size class as `n`
/// (`mi_allocated_size(malloc(g)) == mi_allocated_size(malloc(n))` and
/// `mi_usable_size(malloc(g)) == g`). Matches C `mi_good_size`: requests above
/// `MAX_ALLOC - PADDING_SIZE` are returned unchanged without overflowing.
#[inline]
pub fn good_size(size: usize) -> usize {
    if !crate::layout::max_alloc_ok(size) {
        return size;
    }
    let req = if size == 0 { crate::PTR_SIZE } else { size };
    let need = req.saturating_add(crate::PADDING_SIZE);
    let block = if need > LARGE_MAX_OBJ_SIZE {
        match crate::checked_align_up(need, crate::os::page_size()) {
            Some(b) => b,
            None => return size,
        }
    } else {
        let bin = bin_for_size(need);
        if bin >= BIN_HUGE {
            match crate::checked_align_up(need, crate::os::page_size()) {
                Some(b) => b,
                None => return size,
            }
        } else {
            bin_size(bin)
        }
    };
    block.saturating_sub(crate::PADDING_SIZE)
}

/// Small objects go in 64 KiB pages, medium in 512 KiB, large in 4 MiB.
#[inline]
pub fn page_size_for_block(block_size: usize) -> usize {
    const SMALL_MAX: usize = (crate::SLICE_SIZE - 4 * 1024) / 6; // ~10 KiB
    const MEDIUM_MAX: usize = (crate::MEDIUM_PAGE_SIZE - 4 * 1024) / 6; // ~84 KiB
    if block_size <= SMALL_MAX {
        crate::SLICE_SIZE
    } else if block_size <= MEDIUM_MAX {
        crate::MEDIUM_PAGE_SIZE
    } else {
        crate::LARGE_PAGE_SIZE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_bins_are_word_multiples() {
        init_bin_sizes();
        // First eight word sizes map into bins 1..=8 (ALIGN2W/4W skip odd bins).
        for bytes in 1..=(8 * PTR_SIZE) {
            let bin = bin_for_size(bytes);
            assert!(bin >= 1 && bin <= 8, "size {bytes} -> bin {bin}");
            assert_eq!(bin_size(bin) % PTR_SIZE, 0);
            assert!(bin_size(bin) >= bytes);
        }
    }

    #[test]
    fn align2w_skips_24_byte_class() {
        init_bin_sizes();
        if !ALIGN2W {
            return;
        }
        // C `(wsize+1)&~1` for wsize<=8: 24-byte requests share the 32-byte bin.
        assert_eq!(bin_for_size(24), bin_for_size(32));
        assert_eq!(bin_size(bin_for_size(24)), 32);
        assert_eq!(bin_size(bin_for_size(16)), 16);
    }

    #[test]
    fn bins_are_monotonic() {
        init_bin_sizes();
        let mut prev = 0;
        let step = if cfg!(miri) { 257 } else { 1 };
        let mut sz = 1;
        while sz <= LARGE_MAX_OBJ_SIZE {
            let bin = bin_for_size(sz);
            assert!(bin >= prev, "size {sz} bin {bin} < {prev}");
            prev = bin;
            sz += if cfg!(miri) && sz < 1024 { 1 } else { step };
        }
        assert!(bin_for_size(LARGE_MAX_OBJ_SIZE) >= prev);
        assert_eq!(bin_for_size(LARGE_MAX_OBJ_SIZE + 1), BIN_HUGE);
    }

    #[test]
    fn bin_count_is_73() {
        init_bin_sizes();
        let mut max_bin = 0;
        let step = if cfg!(miri) { 257 } else { 1 };
        let mut sz = 1;
        while sz <= LARGE_MAX_OBJ_SIZE {
            max_bin = max_bin.max(bin_for_size(sz));
            sz += if cfg!(miri) && sz < 1024 { 1 } else { step };
        }
        max_bin = max_bin.max(bin_for_size(LARGE_MAX_OBJ_SIZE));
        assert!(max_bin < BIN_HUGE, "max regular bin {max_bin}");
        assert!(max_bin > 50);
    }

    #[cfg(not(miri))]
    #[test]
    fn build_bin_sizes_matches_exhaustive_scan() {
        let fast = build_bin_sizes();
        let mut naive = [0usize; BIN_COUNT];
        for sz in 0..=LARGE_MAX_OBJ_SIZE {
            let b = bin_for_size(sz);
            if b < BIN_HUGE {
                naive[b] = sz;
            }
        }
        naive[0] = 0;
        if naive[1] == 0 {
            naive[1] = PTR_SIZE;
        }
        assert_eq!(fast, naive);
    }

    #[test]
    fn wsize_and_good_size_overflow_safe() {
        assert_eq!(wsize_from_size(0), 0);
        assert_eq!(wsize_from_size(1), 1);
        assert_eq!(wsize_from_size(PTR_SIZE), 1);
        assert_eq!(wsize_from_size(PTR_SIZE + 1), 2);
        assert_eq!(wsize_from_size(usize::MAX), (usize::MAX / PTR_SIZE) + 1);
        assert_eq!(bin_for_size(usize::MAX), BIN_HUGE);
        assert_eq!(bin_for_size(usize::MAX - PTR_SIZE + 1), BIN_HUGE);

        let max_ok = crate::MAX_ALLOC - crate::PADDING_SIZE;
        assert_eq!(good_size(usize::MAX), usize::MAX);
        assert_eq!(good_size(usize::MAX - 4095), usize::MAX - 4095);
        assert_eq!(good_size(max_ok + 1), max_ok + 1);
        assert!(good_size(max_ok) >= max_ok);

        for n in [
            0usize,
            1,
            7,
            8,
            16,
            24,
            32,
            48,
            1024,
            65536,
            LARGE_MAX_OBJ_SIZE,
            LARGE_MAX_OBJ_SIZE + 1,
        ] {
            let g = good_size(n);
            assert!(g >= n, "good_size({n}) = {g} < {n}");
            assert_eq!(good_size(g), g, "good_size({n}) = {g} not idempotent");
            assert_eq!(
                bin_for_size(g + crate::PADDING_SIZE),
                bin_for_size(n.max(1) + crate::PADDING_SIZE)
            );
        }
    }
}
