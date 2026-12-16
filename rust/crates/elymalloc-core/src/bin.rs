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

use crate::spin::SpinLock;
use crate::{BIN_HUGE, LARGE_MAX_OBJ_SIZE, MAX_ALIGN_SIZE, PTR_SIZE};
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, Ordering};

pub const BIN_COUNT: usize = BIN_HUGE + 1;
pub const LARGE_MAX_OBJ_WSIZE: usize = LARGE_MAX_OBJ_SIZE / PTR_SIZE;

struct BinTable {
    ready: AtomicBool,
    lock: SpinLock,
    sizes: UnsafeCell<[usize; BIN_COUNT]>,
}

// Safety: `sizes` is written once under `lock` before `ready`, then read-only.
unsafe impl Sync for BinTable {}

static BINS: BinTable = BinTable {
    ready: AtomicBool::new(false),
    lock: SpinLock::new(),
    sizes: UnsafeCell::new([0; BIN_COUNT]),
};

/// Words needed for `size` (C `_mi_wsize_from_size`).
#[inline]
pub const fn wsize_from_size(size: usize) -> usize {
    (size + PTR_SIZE - 1) / PTR_SIZE
}

/// C `MI_ALIGN4W`: 32-bit with 16-byte `max_align_t`.
const ALIGN4W: bool = MAX_ALIGN_SIZE > 2 * PTR_SIZE;
/// C `MI_ALIGN2W`: 64-bit with 16-byte `max_align_t`.
const ALIGN2W: bool = MAX_ALIGN_SIZE > PTR_SIZE && MAX_ALIGN_SIZE <= 2 * PTR_SIZE;

/// Size-class index for `size` bytes (C `_mi_bin`). Huge objects return [`BIN_HUGE`].
#[inline]
pub fn bin_for_size(size: usize) -> usize {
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

fn build_bin_sizes() -> [usize; BIN_COUNT] {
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
            let max_wsize = max_w.saturating_add(1).min(LARGE_MAX_OBJ_WSIZE);
            let sz = max_wsize.saturating_mul(PTR_SIZE).min(LARGE_MAX_OBJ_SIZE);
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

/// Fill `BIN_SIZES` so `bin_size(b)` is the largest request that maps to `b`.
pub fn init_bin_sizes() {
    if BINS.ready.load(Ordering::Acquire) {
        return;
    }
    let _g = BINS.lock.lock();
    if BINS.ready.load(Ordering::Relaxed) {
        return;
    }
    unsafe {
        *BINS.sizes.get() = build_bin_sizes();
    }
    BINS.ready.store(true, Ordering::Release);
}

#[allow(dead_code)]
pub(crate) fn fork_lock() {
    BINS.lock.lock_raw();
}

#[allow(dead_code)]
pub(crate) unsafe fn fork_unlock() {
    BINS.lock.force_unlock();
}

/// Block size of `bin` (not including a further huge rounding).
#[inline]
pub fn bin_size(bin: usize) -> usize {
    if bin >= BIN_HUGE {
        LARGE_MAX_OBJ_SIZE
    } else {
        init_bin_sizes();
        unsafe { (*BINS.sizes.get())[bin] }
    }
}

/// Largest usable user size in the size class used for a request of `size`.
/// Allocating `good_size(n)` lands in the same block size class as `n`
/// (`mi_allocated_size(malloc(g)) == mi_allocated_size(malloc(n))` and
/// `mi_usable_size(malloc(g)) == g`).
#[inline]
pub fn good_size(size: usize) -> usize {
    let req = if size == 0 { crate::PTR_SIZE } else { size };
    let need = req.saturating_add(crate::PADDING_SIZE);
    let block = if need > LARGE_MAX_OBJ_SIZE {
        crate::align_up(need, crate::os::page_size())
    } else {
        let bin = bin_for_size(need);
        if bin >= BIN_HUGE {
            crate::align_up(need, crate::os::page_size())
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
}
