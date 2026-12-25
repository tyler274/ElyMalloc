//! Kani verification of production [`crate::free_list::FreeListCore`].
//!
//! Instead of verifying a disconnected shadow copy, Kani instantiates the real
//! [`FreeListCore`] with [`ArrayRangeStore`] (a fixed-size sorted array
//! implementing [`RangeStore`]), proving disjointness, alignment, exact byte
//! conservation, and coalescing directly on shipping `alloc` / `free` logic.

use crate::free_list::{FreeListCore, RangeStore};

/// Fixed-capacity sorted range store for Kani (avoids `BTreeMap` heap unwinding).
#[derive(Clone, Debug)]
pub struct ArrayRangeStore<const N: usize> {
    ranges: [(u64, u64); N],
    n: usize,
}

impl<const N: usize> Default for ArrayRangeStore<N> {
    fn default() -> Self {
        Self {
            ranges: [(0, 0); N],
            n: 0,
        }
    }
}

impl<const N: usize> ArrayRangeStore<N> {
    /// True iff all stored ranges are strictly ordered, non-empty, non-adjacent, and disjoint.
    pub fn well_formed(&self, total: u64) -> bool {
        let mut sum = 0u64;
        let mut i = 0;
        while i < self.n {
            let (o, l) = self.ranges[i];
            if l == 0 {
                return false;
            }
            let Some(end) = o.checked_add(l) else {
                return false;
            };
            if end > total {
                return false;
            }
            let Some(next_sum) = sum.checked_add(l) else {
                return false;
            };
            sum = next_sum;
            if i + 1 < self.n {
                let (o1, _) = self.ranges[i + 1];
                // Must be strictly disjoint AND coalesced (no touching ranges).
                if end >= o1 {
                    return false;
                }
            }
            i += 1;
        }
        sum <= total
    }
}

impl<const N: usize> RangeStore for ArrayRangeStore<N> {
    fn clear(&mut self) {
        let mut i = 0;
        while i < self.n {
            self.ranges[i] = (0, 0);
            i += 1;
        }
        self.n = 0;
    }

    fn insert(&mut self, offset: u64, len: u64) {
        let mut i = 0;
        while i < self.n && self.ranges[i].0 < offset {
            i += 1;
        }
        if i < self.n && self.ranges[i].0 == offset {
            self.ranges[i].1 = len;
            return;
        }
        assert!(self.n < N, "ArrayRangeStore capacity exceeded");
        let mut j = self.n;
        while j > i {
            self.ranges[j] = self.ranges[j - 1];
            j -= 1;
        }
        self.ranges[i] = (offset, len);
        self.n += 1;
    }

    fn remove(&mut self, offset: u64) -> Option<u64> {
        let mut i = 0;
        while i < self.n {
            if self.ranges[i].0 == offset {
                let val = self.ranges[i].1;
                let mut j = i;
                while j + 1 < self.n {
                    self.ranges[j] = self.ranges[j + 1];
                    j += 1;
                }
                self.n -= 1;
                self.ranges[self.n] = (0, 0);
                return Some(val);
            }
            i += 1;
        }
        None
    }

    fn prev_before(&self, offset: u64) -> Option<(u64, u64)> {
        let mut prev = None;
        let mut i = 0;
        while i < self.n && self.ranges[i].0 < offset {
            prev = Some(self.ranges[i]);
            i += 1;
        }
        prev
    }

    fn next_after(&self, offset: u64) -> Option<(u64, u64)> {
        let mut i = 0;
        while i < self.n {
            if self.ranges[i].0 > offset {
                return Some(self.ranges[i]);
            }
            i += 1;
        }
        None
    }

    fn for_each(&self, mut f: impl FnMut(u64, u64) -> bool) {
        let mut i = 0;
        while i < self.n {
            let (o, l) = self.ranges[i];
            if !f(o, l) {
                break;
            }
            i += 1;
        }
    }

    fn sum_bytes(&self) -> u64 {
        let mut s = 0u64;
        let mut i = 0;
        while i < self.n {
            s += self.ranges[i].1;
            i += 1;
        }
        s
    }

    fn len(&self) -> usize {
        self.n
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::free_list::FreeList;

    #[test]
    fn array_and_btree_stores_match_on_strategies() {
        for flags in [0x20000u32, 0x10000, 0x40000] {
            let mut bt = FreeList::new(256, false);
            let mut ar = FreeListCore::<ArrayRangeStore<16>>::new(256, false);
            let a1 = bt.alloc(24, 16, flags);
            let a2 = ar.alloc(24, 16, flags);
            assert_eq!(a1, a2);
            let b1 = bt.alloc(40, 8, flags);
            let b2 = ar.alloc(40, 8, flags);
            assert_eq!(b1, b2);
            let c1 = bt.alloc(32, 32, flags);
            let c2 = ar.alloc(32, 32, flags);
            assert_eq!(c1, c2);
            bt.free(b1.unwrap(), 40);
            ar.free(b2.unwrap(), 40);
            assert!(ar.store().well_formed(256));
            assert_eq!(bt.free_bytes(), ar.free_bytes());
            assert_eq!(bt.unused_range_count(), ar.unused_range_count());
            bt.free(a1.unwrap(), 24);
            ar.free(a2.unwrap(), 24);
            bt.free(c1.unwrap(), 32);
            ar.free(c2.unwrap(), 32);
            assert!(ar.store().well_formed(256));
            assert_eq!(ar.free_bytes(), 256);
            assert_eq!(ar.unused_range_count(), 1);
            assert_eq!(bt.unused_range_count(), 1);
        }
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    /// Symbolic 2-allocation + free trace directly on production `FreeListCore::alloc`
    /// (first-fit) and `FreeListCore::free` with symbolic alignments & free order:
    /// proves strict disjointness, alignment, exact byte conservation, and full coalescing.
    #[kani::proof]
    #[kani::unwind(5)]
    fn vma_free_list_first_fit_kernel() {
        let total: u64 = 48;
        let mut f = FreeListCore::<ArrayRangeStore<3>>::new(total, false);

        let a1: u64 = match kani::any::<u8>() & 3 {
            0 => 1,
            1 => 8,
            _ => 16,
        };
        let s1: u64 = kani::any();
        kani::assume(s1 >= 1 && s1 <= 16);
        let o1 = f.alloc(s1, a1, 0x20000).unwrap();
        assert!(o1 % a1 == 0);
        assert!(o1 + s1 <= total);
        assert!(f.store().well_formed(total));
        assert!(f.free_bytes() + s1 == total);

        let a2: u64 = match kani::any::<u8>() & 3 {
            0 => 1,
            1 => 8,
            _ => 16,
        };
        let s2: u64 = kani::any();
        kani::assume(s2 >= 1 && s2 <= 16);
        if let Some(o2) = f.alloc(s2, a2, 0x20000) {
            assert!(o2 % a2 == 0);
            assert!(o2 + s2 <= total);
            assert!(o1 + s1 <= o2 || o2 + s2 <= o1);
            assert!(f.store().well_formed(total));
            assert!(f.allocated_bytes() == s1 + s2);
            assert!(f.free_bytes() + s1 + s2 == total);

            if kani::any() {
                f.free(o1, s1);
                assert!(f.store().well_formed(total));
                assert!(f.free_bytes() + s2 == total);
                f.free(o2, s2);
            } else {
                f.free(o2, s2);
                assert!(f.store().well_formed(total));
                assert!(f.free_bytes() + s1 == total);
                f.free(o1, s1);
            }
        } else {
            f.free(o1, s1);
        }

        assert!(f.store().well_formed(total));
        assert!(f.is_empty_of_allocs());
        assert!(f.free_bytes() == total);
        assert!(f.unused_range_count() == 1);
    }

    /// Best-fit & min-offset strategies directly on production `FreeListCore::alloc` + `free`.
    #[kani::proof]
    #[kani::unwind(6)]
    fn vma_free_list_best_min_kernel() {
        let total: u64 = 48;
        let strategy: u32 = if kani::any() { 0x10000 } else { 0x40000 };
        let mut f = FreeListCore::<ArrayRangeStore<4>>::new(total, false);
        let a1: u64 = if kani::any() { 1 } else { 8 };
        let s1: u64 = kani::any();
        kani::assume(s1 >= 1 && s1 <= 16);
        let o1 = f.alloc(s1, a1, strategy).unwrap();
        let a2: u64 = if kani::any() { 1 } else { 8 };
        let s2: u64 = kani::any();
        kani::assume(s2 >= 1 && s2 <= 16);
        let o2 = f.alloc(s2, a2, strategy).unwrap();
        assert_eq!(o1 % a1, 0);
        assert_eq!(o2 % a2, 0);
        assert!(o1 + s1 <= o2 || o2 + s2 <= o1);
        assert!(f.store().well_formed(total));
        assert_eq!(f.free_bytes() + s1 + s2, total);
        f.free(o1, s1);
        f.free(o2, s2);
        assert!(f.store().well_formed(total));
        assert_eq!(f.free_bytes(), total);
        assert_eq!(f.unused_range_count(), 1);
    }

    /// Symbolic lower + upper stack allocations on production `FreeListCore` (`linear = true`):
    /// proves alignment of both lower and upper allocations and strict non-overlap.
    #[kani::proof]
    #[kani::unwind(6)]
    fn vma_free_list_linear_kernel() {
        let total: u64 = kani::any();
        kani::assume(total >= 32 && total <= 128);
        let mut f = FreeListCore::<ArrayRangeStore<2>>::new(total, true);
        let mut live: [(bool, u64, u64); 3] = [(false, 0, 0); 3];
        for i in 0..3 {
            let align: u64 = match kani::any::<u8>() & 3 {
                0 => 1,
                1 => 8,
                2 => 16,
                _ => 32,
            };
            let size: u64 = kani::any();
            kani::assume(size >= 1 && size <= 32);
            let flags: u32 = if kani::any() { 0x40 } else { 0 };
            if let Some(off) = f.alloc(size, align, flags) {
                assert_eq!(off % align, 0);
                assert!(off + size <= total);
                for j in 0..i {
                    if live[j].0 {
                        let (lo, ls) = (live[j].1, live[j].2);
                        assert!(off + size <= lo || lo + ls <= off);
                    }
                }
                live[i] = (true, off, size);
                assert!(f.bump <= f.upper);
            }
        }
    }

    #[kani::proof]
    fn vma_checked_align_up_and_guard_range_overflow_free() {
        use crate::free_list::{checked_align_up, checked_guard_range};

        let x: u64 = kani::any();
        let align: u64 = kani::any();
        if let Some(aligned) = checked_align_up(x, align) {
            let eff = align.max(1);
            assert!(eff.is_power_of_two());
            assert!(aligned >= x);
            assert_eq!(aligned % eff, 0);
        }

        let off: u64 = kani::any();
        let sz: u64 = kani::any();
        let guard: u64 = kani::any();
        let total: u64 = kani::any();
        if let Some((start, end)) = checked_guard_range(off, sz, guard, total) {
            assert!(sz > 0);
            assert!(start <= off);
            assert!(end >= off + sz);
            assert!(end <= total);
        }
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn vma_free_rejects_oob_and_double_free() {
        let mut f = FreeListCore::<ArrayRangeStore<3>>::new(64, false);
        let off = f.alloc(16, 16, 0x20000).unwrap();
        let bad_off: u64 = kani::any();
        let bad_sz: u64 = kani::any();
        if bad_sz > 0 && bad_off.checked_add(bad_sz).map_or(true, |e| e > 64) {
            f.free(bad_off, bad_sz);
            assert!(f.store().well_formed(64));
            assert_eq!(f.free_bytes(), 48);
        }
        f.free(off, 16);
        assert_eq!(f.free_bytes(), 64);
        f.free(off, 16);
        assert!(f.store().well_formed(64));
        assert_eq!(f.free_bytes(), 64);
    }
}
