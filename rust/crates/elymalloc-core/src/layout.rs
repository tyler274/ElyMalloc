//! Pointer-free layout, bin-adjacent, and address math.
//!
//! Unsafe page / page-map / arena code loads fields then calls these helpers
//! so Kani can prove the integer core without OS pointers. Invariants:
//!
//! - [`block_align`] is ≥ 16 and a power of two.
//! - [`meta_prefix`] places `Page` after a lead guard; the first block is
//!   aligned to `block_align`.
//! - [`in_range`] / [`is_block_start`] / [`block_start`] are the integer
//!   bodies of [`crate::page::contains`] / `is_block_start` / `block_start_of`.

use crate::align_up;
use crate::{MAX_ALLOC, PADDING_SIZE};

/// Largest power of two that divides `block_size`, at least 16
/// (`MI_PAGE_MIN_START_BLOCK_ALIGN`).
#[inline]
pub const fn block_align(block_size: usize) -> usize {
    if block_size == 0 {
        return 16;
    }
    let po2 = block_size.isolate_lowest_one();
    if po2 < 16 {
        16
    } else {
        po2
    }
}

/// `[lead guard][Page][mid guard][blocks…]` offsets.
///
/// `os_page` and `page_hdr` are passed in so the math does not call the OS.
/// Returns `(lead, meta, area_off)`.
#[inline]
pub fn meta_prefix(os_page: usize, page_hdr: usize, block_align: usize) -> (usize, usize, usize) {
    let os = os_page.max(1);
    let lead = os;
    let meta = align_up(page_hdr, os);
    let mid = os;
    let area0 = lead.saturating_add(meta).saturating_add(mid);
    (lead, meta, align_up(area0, block_align.max(1)))
}

/// How many equal `block_size` objects fit after `area_off` and before `end_guard`.
#[inline]
pub fn capacity(map_size: usize, area_off: usize, end_guard: usize, block_size: usize) -> usize {
    if block_size == 0 {
        return 0;
    }
    map_size.saturating_sub(area_off).saturating_sub(end_guard) / block_size
}

/// `addr` is in `[start, start+len)` without wrapping `start+len`.
#[inline]
pub const fn in_range(start: usize, len: usize, addr: usize) -> bool {
    addr >= start && addr.wrapping_sub(start) < len
}

/// True if `addr` is in the block area and a multiple of `bs` from `area`.
#[inline]
pub fn is_block_start(area: usize, len: usize, bs: usize, addr: usize) -> bool {
    if bs == 0 || !in_range(area, len, addr) {
        return false;
    }
    let diff = addr.wrapping_sub(area);
    if bs.is_power_of_two() {
        (diff & (bs - 1)) == 0
    } else {
        diff.is_multiple_of(bs)
    }
}

/// Align `addr` down to a block start in `[area, area+len)`, or `None`.
#[inline]
pub fn block_start(area: usize, len: usize, bs: usize, addr: usize) -> Option<usize> {
    if bs == 0 || !in_range(area, len, addr) {
        return None;
    }
    let diff = addr.wrapping_sub(area);
    let adjust = if bs.is_power_of_two() {
        diff & (bs - 1)
    } else {
        diff % bs
    };
    Some(addr.wrapping_sub(adjust))
}

/// Two-level page-map indices (C `addr >> slice_shift`, then L2 / L1 split).
#[inline]
pub const fn page_map_split(addr: usize, slice_shift: usize, l2_bits: usize) -> (usize, usize) {
    let slice = addr >> slice_shift;
    let l2_mask = if l2_bits >= usize::BITS as usize {
        usize::MAX
    } else {
        (1usize << l2_bits).wrapping_sub(1)
    };
    let l2 = slice & l2_mask;
    let l1 = if l2_bits >= usize::BITS as usize {
        0
    } else {
        slice >> l2_bits
    };
    (l1, l2)
}

/// Production page-map L2 width ([`crate::page_map`] `L2_BITS` when not Kani).
pub const PAGE_MAP_L2_BITS: usize = 13;
/// Production L1 width (`L1_BITS` when not Kani).
pub const PAGE_MAP_L1_BITS: usize = 18;

/// Next bump position, or `None` if `align` is bad, alignment overflows, or the arena is exhausted.
#[inline]
pub const fn arena_bump_next(
    pos: usize,
    size: usize,
    align: usize,
    arena_size: usize,
) -> Option<(usize, usize)> {
    let Some(aligned) = crate::checked_align_up(pos, align) else {
        return None;
    };
    let Some(new_pos) = aligned.checked_add(size) else {
        return None;
    };
    if new_pos > arena_size {
        return None;
    }
    Some((aligned, new_pos))
}

/// Requests larger than this are `ENOMEM` (padding trailer must fit too).
#[inline]
pub const fn max_alloc_ok(size: usize) -> bool {
    size <= MAX_ALLOC.saturating_sub(PADDING_SIZE)
}

/// Maximum extra `align`-sized ASLR slots inside `[raw, raw + total)` after
/// placing one `size`-byte aligned region. Returns `None` on invalid inputs or overflow.
#[inline]
pub const fn mmap_aligned_extra_slots(
    raw: usize,
    total: usize,
    size: usize,
    align: usize,
) -> Option<usize> {
    if size == 0 || align == 0 || !align.is_power_of_two() || total < size {
        return None;
    }
    let Some(aligned) = crate::checked_align_up(raw, align) else {
        return None;
    };
    let Some(end) = raw.checked_add(total) else {
        return None;
    };
    if aligned > end || end - aligned < size {
        return None;
    }
    let room = (end - aligned) - size;
    Some(room >> align.trailing_zeros())
}

/// Aligned slot `k` (`0 <= k <= extra_slots`) inside `[raw, raw + total)`.
#[inline]
pub const fn mmap_aligned_slot(
    raw: usize,
    total: usize,
    size: usize,
    align: usize,
    k: usize,
) -> Option<usize> {
    if size == 0 || align == 0 || !align.is_power_of_two() || total < size {
        return None;
    }
    let Some(aligned) = crate::checked_align_up(raw, align) else {
        return None;
    };
    let Some(end) = raw.checked_add(total) else {
        return None;
    };
    if aligned > end || end - aligned < size {
        return None;
    }
    let shift_bits = align.trailing_zeros();
    let extra_slots = ((end - aligned) - size) >> shift_bits;
    if k > extra_slots {
        return None;
    }
    let shift = if shift_bits == 0 {
        k
    } else if (k >> (usize::BITS - shift_bits)) != 0 {
        return None;
    } else {
        k << shift_bits
    };
    aligned.checked_add(shift)
}

/// Validate `posix_memalign` alignment: power of two and at least `PTR_SIZE`.
#[inline]
pub const fn posix_memalign_align_ok(align: usize) -> bool {
    align >= crate::PTR_SIZE && align.is_power_of_two()
}

/// Checked `count * size` for `calloc` / `reallocarray` / `reallocarr`.
#[inline]
pub const fn reallocarray_size(count: usize, size: usize) -> Option<usize> {
    count.checked_mul(size)
}

/// Compute `pvalloc(size)` rounded up to `os_page` (minimum 1 `os_page`).
#[inline]
pub const fn pvalloc_size(size: usize, os_page: usize) -> Option<usize> {
    let min = if size == 0 { os_page } else { size };
    let mask = os_page.saturating_sub(1);
    let Some(rounded) = min.checked_add(mask) else {
        return None;
    };
    Some(rounded & !mask)
}

/// Compute `(lead_trim, trail_trim)` for an ASLR-jittered aligned `mmap`
/// slot inside `[addr, addr + total)`.
#[cfg_attr(not(unix), allow(dead_code))]
#[inline]
pub const fn aslr_aligned_slice(
    addr: usize,
    total: usize,
    size: usize,
    align: usize,
    rand: usize,
) -> (usize, usize) {
    let extra_slots = match mmap_aligned_extra_slots(addr, total, size, align) {
        Some(n) => n,
        None => return (0, 0),
    };
    let k = if extra_slots > 0 {
        rand % (extra_slots + 1)
    } else {
        0
    };
    let chosen = match mmap_aligned_slot(addr, total, size, align, k) {
        Some(p) => p,
        None => return (0, 0),
    };
    let lead = chosen - addr;
    let trail = total - lead - size;
    (lead, trail)
}

/// Compute `(skip_bytes, usable_bytes)` for adopting a caller-owned buffer
/// `[addr, addr + size)` into a slice-aligned arena.
#[inline]
pub const fn manage_aligned_span(
    addr: usize,
    size: usize,
    slice_size: usize,
) -> Option<(usize, usize)> {
    if size < slice_size {
        return None;
    }
    let mask = slice_size - 1;
    let Some(sum) = addr.checked_add(mask) else {
        return None;
    };
    let aligned = sum & !mask;
    let skip = aligned - addr;
    let Some(min_size) = skip.checked_add(slice_size) else {
        return None;
    };
    if size < min_size {
        return None;
    }
    let usable = (size - skip) & !mask;
    if usable < slice_size {
        return None;
    }
    Some((skip, usable))
}

/// True if `[addr, addr + size)` lies within `[0, limit]`.
#[cfg_attr(not(unix), allow(dead_code))]
#[inline]
pub const fn va_in_limit(addr: usize, size: usize, limit: usize) -> bool {
    let last = addr.saturating_add(size.saturating_sub(1));
    addr <= limit && last <= limit
}
