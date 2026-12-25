//! Offset free-list used by virtual blocks and `VkDeviceMemory` suballocation.
//!
//! Adjacent free ranges coalesce. Strategies match VMA: first-fit (min time),
//! best-fit (min memory), min-offset. Production uses [`BTreeRangeStore`]; Kani
//! instantiates the exact same [`FreeListCore`] with a fixed-size sorted array
//! store so CBMC verifies shipping allocation/coalescing logic without `BTreeMap`.

use std::collections::BTreeMap;

/// Sorted, disjoint `(offset, len)` range map backing [`FreeListCore`].
pub trait RangeStore: Default {
    fn clear(&mut self);
    fn insert(&mut self, offset: u64, len: u64);
    fn remove(&mut self, offset: u64) -> Option<u64>;
    /// Entry with the largest key `< offset`.
    fn prev_before(&self, offset: u64) -> Option<(u64, u64)>;
    /// Entry with the smallest key `> offset`.
    fn next_after(&self, offset: u64) -> Option<(u64, u64)>;
    /// Visit entries in ascending offset order; return `false` to stop early.
    fn for_each(&self, f: impl FnMut(u64, u64) -> bool);
    fn sum_bytes(&self) -> u64;
    fn len(&self) -> usize;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Production `BTreeMap`-backed range store.
#[derive(Clone, Debug, Default)]
pub struct BTreeRangeStore {
    by_offset: BTreeMap<u64, u64>,
}

impl RangeStore for BTreeRangeStore {
    fn clear(&mut self) {
        self.by_offset.clear();
    }

    fn insert(&mut self, offset: u64, len: u64) {
        self.by_offset.insert(offset, len);
    }

    fn remove(&mut self, offset: u64) -> Option<u64> {
        self.by_offset.remove(&offset)
    }

    fn prev_before(&self, offset: u64) -> Option<(u64, u64)> {
        self.by_offset
            .range(..offset)
            .next_back()
            .map(|(&o, &l)| (o, l))
    }

    fn next_after(&self, offset: u64) -> Option<(u64, u64)> {
        let start = offset.checked_add(1)?;
        self.by_offset.range(start..).next().map(|(&o, &l)| (o, l))
    }

    fn for_each(&self, mut f: impl FnMut(u64, u64) -> bool) {
        for (&off, &len) in &self.by_offset {
            if !f(off, len) {
                break;
            }
        }
    }

    fn sum_bytes(&self) -> u64 {
        self.by_offset
            .values()
            .copied()
            .fold(0u64, u64::saturating_add)
    }

    fn len(&self) -> usize {
        self.by_offset.len()
    }
}

/// Shared allocation & coalescing core parameterized by its range store.
#[derive(Clone, Debug)]
pub struct FreeListCore<S: RangeStore> {
    store: S,
    pub total: u64,
    pub linear: bool,
    pub bump: u64,
    pub upper: u64,
}

/// Production free-list backed by `BTreeMap`.
pub type FreeList = FreeListCore<BTreeRangeStore>;

impl<S: RangeStore> FreeListCore<S> {
    pub fn new(size: u64, linear: bool) -> Self {
        let mut store = S::default();
        if size > 0 && !linear {
            store.insert(0, size);
        }
        Self {
            store,
            total: size,
            linear,
            bump: 0,
            upper: size,
        }
    }

    pub fn store(&self) -> &S {
        &self.store
    }

    pub fn allocated_bytes(&self) -> u64 {
        if self.linear {
            self.bump
                .saturating_add(self.total.saturating_sub(self.upper))
        } else {
            self.total.saturating_sub(self.free_bytes())
        }
    }

    pub fn free_bytes(&self) -> u64 {
        self.store.sum_bytes()
    }

    pub fn unused_range_count(&self) -> u32 {
        self.store.len() as u32
    }

    pub fn alloc(&mut self, size: u64, align: u64, flags: u32) -> Option<u64> {
        if size == 0 {
            return None;
        }
        let align = align.max(1);
        if !align.is_power_of_two() {
            return None;
        }
        if self.linear {
            return self.alloc_linear(size, align, flags);
        }
        let strategy = flags & 0x70000;
        let min_offset = strategy == 0x40000;
        let best_fit = strategy == 0x10000 || strategy == 0;
        let mut first: Option<(u64, u64)> = None;
        let mut best: Option<(u64, u64, u64)> = None; // (metric, offset, aligned)
        self.store.for_each(|off, len| {
            let Some(aligned) = checked_align_up(off, align) else {
                return true;
            };
            let pad = aligned - off;
            let Some(need) = pad.checked_add(size) else {
                return true;
            };
            if need > len {
                return true;
            }
            if !best_fit && !min_offset {
                first = Some((off, aligned));
                return false;
            }
            let waste = len - need;
            let pick = if min_offset { aligned } else { waste };
            match best {
                None => best = Some((pick, off, aligned)),
                Some((w, _, _)) if min_offset && aligned < w => {
                    best = Some((aligned, off, aligned))
                }
                Some((w, _, _)) if best_fit && pick < w => best = Some((waste, off, aligned)),
                _ => {}
            }
            true
        });
        if let Some((off, aligned)) = first {
            return Some(self.take(off, aligned, size));
        }
        best.map(|(_, off, aligned)| self.take(off, aligned, size))
    }

    fn alloc_linear(&mut self, size: u64, align: u64, flags: u32) -> Option<u64> {
        if flags & 0x40 != 0 {
            // upper stack: align the returned start address down to `align`
            let raw_start = self.upper.checked_sub(size)?;
            let start = align_down(raw_start, align);
            if start < self.bump {
                return None;
            }
            self.upper = start;
            return Some(start);
        }
        let start = checked_align_up(self.bump, align)?;
        let end = start.checked_add(size)?;
        if end > self.upper {
            return None;
        }
        self.bump = end;
        Some(start)
    }

    fn take(&mut self, free_off: u64, aligned: u64, size: u64) -> u64 {
        let len = self.store.remove(free_off).unwrap();
        let lead = aligned.saturating_sub(free_off);
        let free_end = free_off.saturating_add(len);
        let trail_off = aligned.saturating_add(size);
        let trail = free_end.saturating_sub(trail_off);
        if lead > 0 {
            self.store.insert(free_off, lead);
        }
        if trail > 0 {
            self.store.insert(trail_off, trail);
        }
        aligned
    }

    pub fn free(&mut self, offset: u64, size: u64) {
        if self.linear || size == 0 {
            return;
        }
        let Some(end) = offset.checked_add(size) else {
            return;
        };
        if end > self.total {
            return;
        }
        // Reject exact-offset duplicate frees before coalescing.
        if let Some(existing_len) = self.store.remove(offset) {
            self.store.insert(offset, existing_len);
            return;
        }
        let prev = self.store.prev_before(offset);
        if let Some((poff, plen)) = prev {
            match poff.checked_add(plen) {
                Some(pend) if pend > offset => return, // overlapping double-free
                None => return,
                _ => {}
            }
        }
        let next = self.store.next_after(offset);
        if let Some((noff, _nlen)) = next {
            if end > noff {
                return; // overlapping double-free
            }
        }

        let mut start = offset;
        let mut len = size;
        if let Some((poff, plen)) = prev {
            if poff.checked_add(plen) == Some(offset) {
                let Some(merged) = len.checked_add(plen) else {
                    return;
                };
                self.store.remove(poff);
                start = poff;
                len = merged;
            }
        }
        if let Some((noff, nlen)) = next {
            if start.checked_add(len) == Some(noff) {
                let Some(merged) = len.checked_add(nlen) else {
                    // Restore any removed predecessor before bailing out.
                    if start != offset {
                        if let Some((_, plen)) = prev {
                            self.store.insert(start, plen);
                        }
                    }
                    return;
                };
                self.store.remove(noff);
                len = merged;
            }
        }
        self.store.insert(start, len);
    }

    pub fn clear(&mut self) {
        self.store.clear();
        if !self.linear && self.total > 0 {
            self.store.insert(0, self.total);
        }
        self.bump = 0;
        self.upper = self.total;
    }

    pub fn is_empty_of_allocs(&self) -> bool {
        if self.linear {
            self.bump == 0 && self.upper == self.total
        } else {
            self.free_bytes() == self.total
        }
    }
}

pub fn checked_align_up(x: u64, align: u64) -> Option<u64> {
    let a = align.max(1);
    if !a.is_power_of_two() {
        return None;
    }
    x.checked_add(a - 1).map(|y| y & !(a - 1))
}

pub fn align_up(x: u64, align: u64) -> u64 {
    debug_assert!(align.is_power_of_two() || align == 1);
    checked_align_up(x, align).unwrap_or(u64::MAX)
}

/// Validates that a guarded region `[offset - guard, offset + size + guard)`
/// fits inside `[0, total]` without `u64` underflow or wraparound.
pub fn checked_guard_range(offset: u64, size: u64, guard: u64, total: u64) -> Option<(u64, u64)> {
    if size == 0 {
        return None;
    }
    let start = offset.checked_sub(guard)?;
    let end = offset.checked_add(size)?.checked_add(guard)?;
    if end > total {
        return None;
    }
    Some((start, end))
}

pub fn align_down(x: u64, align: u64) -> u64 {
    let a = align.max(1);
    x & !(a - 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coalesce_and_reuse() {
        let mut f = FreeList::new(1000, false);
        let a = f.alloc(100, 16, 0x20000).unwrap();
        let b = f.alloc(200, 16, 0x20000).unwrap();
        assert!(b >= a + 100);
        f.free(a, 100);
        let c = f.alloc(100, 16, 0x20000).unwrap();
        assert_eq!(c, a);
        f.free(b, 200);
        f.free(c, 100);
        assert_eq!(f.free_bytes(), 1000);
        assert_eq!(f.unused_range_count(), 1);
    }

    #[test]
    fn linear_bump_lower_and_upper_aligned() {
        let mut f = FreeList::new(1000, true);
        let a = f.alloc(100, 8, 0).unwrap();
        let b = f.alloc(100, 8, 0).unwrap();
        assert!(b > a);
        // Upper stack with size not multiple of align must still be aligned!
        let u = f.alloc(13, 16, 0x40).unwrap();
        assert_eq!(u % 16, 0);
        assert!(u + 13 <= 1000);
        assert!(u >= b + 100);
        assert!(f.alloc(1000, 1, 0).is_none());
    }

    #[test]
    fn free_rejects_oob_wrap_and_double_free_and_guard_range() {
        let mut f = FreeList::new(256, false);
        let a = f.alloc(64, 16, 0x20000).unwrap();
        // Out-of-bounds and wraparound frees must be ignored without corrupting conservation.
        f.free(200, 100);
        f.free(u64::MAX - 4, 16);
        assert_eq!(f.free_bytes(), 192);
        assert_eq!(f.allocated_bytes(), 64);

        // First valid free succeeds; duplicate/overlapping frees are rejected.
        f.free(a, 64);
        assert_eq!(f.free_bytes(), 256);
        f.free(a, 64);
        f.free(a + 8, 16);
        f.free(a + 128, 32);
        assert_eq!(f.free_bytes(), 256);
        assert_eq!(f.unused_range_count(), 1);

        // align_up saturates instead of wrapping/panicking on u64::MAX.
        assert_eq!(align_up(u64::MAX, 16), u64::MAX);
        assert_eq!(checked_align_up(u64::MAX, 16), None);
        assert_eq!(checked_align_up(1, 3), None);

        // Guard-page bounds reject underflow, overflow, and out-of-range regions.
        assert_eq!(checked_guard_range(64, 64, 16, 256), Some((48, 144)));
        assert_eq!(checked_guard_range(8, 64, 16, 256), None);
        assert_eq!(checked_guard_range(200, 64, 16, 256), None);
        assert_eq!(checked_guard_range(u64::MAX - 8, 16, 16, u64::MAX), None);
        assert_eq!(checked_guard_range(64, 0, 16, 256), None);
    }
}
