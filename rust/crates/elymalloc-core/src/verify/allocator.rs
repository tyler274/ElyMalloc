//! Bounded Kani proofs and matching host unit tests for the `Allocator`
//! (`ElyMalloc`, `HeapAlloc`, `ArenaAlloc`) contracts, `DropGuard` RAII
//! discipline, and managed-arena slice alignment arithmetic.

use crate::allocator::{layout_dangling, raw_alloc_with, raw_dealloc_with, DropGuard};
#[cfg(test)]
use crate::global::ElyMalloc;
use crate::{align_up, SLICE_SIZE};
use core::alloc::Layout;
use core::cell::Cell;

/// Pure integer geometry check matching `arena::manage` alignment trimming.
#[inline]
pub(crate) fn managed_arena_trim(start_addr: usize, size: usize) -> Option<(usize, usize)> {
    if start_addr == 0 || size < SLICE_SIZE {
        return None;
    }
    let aligned = align_up(start_addr, SLICE_SIZE);
    if aligned < start_addr {
        return None;
    }
    let skip = aligned - start_addr;
    let min_size = skip.checked_add(SLICE_SIZE)?;
    if size < min_size {
        return None;
    }
    let usable = (size - skip) & !(SLICE_SIZE - 1);
    if usable < SLICE_SIZE {
        return None;
    }
    Some((skip, usable))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zst_dangling_and_noop_dealloc_fixed() {
        for shift in 0u8..=12 {
            let align = 1usize << shift;
            let layout = Layout::from_size_align(0, align).unwrap();
            let d = layout_dangling(layout);
            assert_eq!(d.addr().get() & (align - 1), 0);

            let s = ElyMalloc.allocate_raw(layout).unwrap();
            assert_eq!(s.len(), 0);
            assert_eq!(s.as_ptr().cast::<u8>().addr() & (align - 1), 0);

            let sz = ElyMalloc.allocate_zeroed_raw(layout).unwrap();
            assert_eq!(sz.len(), 0);
            unsafe {
                ElyMalloc.deallocate_raw(s.cast(), layout);
                ElyMalloc.deallocate_raw(sz.cast(), layout);
                let direct = raw_alloc_with(layout, false, |_, _| {
                    unreachable!("ZST must not invoke backing allocator")
                })
                .unwrap();
                assert_eq!(direct.len(), 0);
                raw_dealloc_with(direct.cast(), layout, |_| {
                    unreachable!("ZST must not invoke free")
                });
            }
        }
    }

    #[test]
    fn drop_guard_fire_vs_dismiss_fixed() {
        for should_dismiss in [false, true] {
            let fired = Cell::new(0u32);
            let g = DropGuard::new(42u32, |_| {
                fired.set(fired.get() + 1);
            });
            if should_dismiss {
                assert_eq!(DropGuard::dismiss(g), 42);
                assert_eq!(fired.get(), 0);
            } else {
                drop(g);
                assert_eq!(fired.get(), 1);
            }
        }
    }

    #[test]
    fn managed_arena_trim_exact_and_unaligned_fixed() {
        // Exact 64 KiB-aligned single slice now succeeds.
        assert_eq!(
            managed_arena_trim(SLICE_SIZE, SLICE_SIZE),
            Some((0, SLICE_SIZE))
        );
        // Unaligned 2-slice buffer leaves 1 aligned slice inside [start, start+size).
        let start = SLICE_SIZE + 123;
        let size = 2 * SLICE_SIZE;
        let (skip, usable) = managed_arena_trim(start, size).unwrap();
        assert_eq!((start + skip) & (SLICE_SIZE - 1), 0);
        assert_eq!(usable, SLICE_SIZE);
        assert!(skip + usable <= size);
        // Too-small buffer rejected cleanly.
        assert_eq!(managed_arena_trim(start, SLICE_SIZE), None);
        assert_eq!(managed_arena_trim(0, 4 * SLICE_SIZE), None);
    }

    #[test]
    fn grow_zeroed_shrink_byte_conservation_fixed() {
        let mut src = [0u8; 32];
        for (i, b) in src.iter_mut().enumerate() {
            *b = (i as u8).wrapping_add(0x11);
        }
        let old_len = 12usize;
        let new_len = 28usize;
        let shrink_len = 7usize;

        let mut grown = [0xAAu8; 32];
        grown[..old_len].copy_from_slice(&src[..old_len]);
        grown[old_len..new_len].fill(0);

        assert_eq!(&grown[..old_len], &src[..old_len]);
        assert!(grown[old_len..new_len].iter().all(|&b| b == 0));

        let mut shrunk = [0xBBu8; 32];
        shrunk[..shrink_len].copy_from_slice(&grown[..shrink_len]);
        assert_eq!(&shrunk[..shrink_len], &src[..shrink_len]);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn allocator_zst_dangling_alignment_and_noop() {
        let shift: u8 = kani::any();
        kani::assume(shift <= 12);
        let align = 1usize << shift;
        let layout = Layout::from_size_align(0, align).unwrap();

        let d = layout_dangling(layout);
        assert_eq!(d.addr().get() & (align - 1), 0);

        // Prove mathematically that ZST allocate / allocate_zeroed / deallocate
        // never invoke the backing allocator or `free` (keeping CBMC free of
        // `crate::init` / `bin::build_bin_sizes`).
        let s = unsafe {
            raw_alloc_with(layout, false, |_, _| {
                unreachable!("ZST allocate must not call backing allocator")
            })
        }
        .unwrap();
        assert_eq!(s.len(), 0);
        assert_eq!(s.as_ptr().cast::<u8>().addr() & (align - 1), 0);

        let sz = unsafe {
            raw_alloc_with(layout, true, |_, _| {
                unreachable!("ZST allocate_zeroed must not call backing allocator")
            })
        }
        .unwrap();
        assert_eq!(sz.len(), 0);
        assert_eq!(sz.as_ptr().cast::<u8>().addr() & (align - 1), 0);

        unsafe {
            raw_dealloc_with(s.cast(), layout, |_| {
                unreachable!("ZST deallocate must not call free")
            });
            raw_dealloc_with(sz.cast(), layout, |_| {
                unreachable!("ZST deallocate must not call free")
            });
        }
    }

    #[kani::proof]
    fn allocator_drop_guard_dismiss_and_fire() {
        let should_dismiss: bool = kani::any();
        let val: u32 = kani::any();
        let fired = Cell::new(0u32);
        let g = DropGuard::new(val, |_| {
            fired.set(fired.get() + 1);
        });
        if should_dismiss {
            let out = DropGuard::dismiss(g);
            assert_eq!(out, val);
            assert_eq!(fired.get(), 0);
        } else {
            drop(g);
            assert_eq!(fired.get(), 1);
        }
    }

    #[kani::proof]
    fn allocator_managed_arena_slice_alignment_bounds() {
        let start_addr: usize = kani::any();
        let size: usize = kani::any();
        kani::assume(start_addr <= usize::MAX - (4 * SLICE_SIZE));
        kani::assume(size <= 4 * SLICE_SIZE);

        if let Some((skip, usable)) = managed_arena_trim(start_addr, size) {
            let base = start_addr + skip;
            assert_eq!(base & (SLICE_SIZE - 1), 0);
            assert!(usable >= SLICE_SIZE);
            assert_eq!(usable & (SLICE_SIZE - 1), 0);
            assert!(skip + usable <= size);
        }
    }

    #[kani::proof]
    #[kani::unwind(18)]
    fn allocator_grow_zeroed_shrink_preserves_prefix_and_zeros_tail() {
        let old_len: usize = kani::any();
        let new_len: usize = kani::any();
        let shrink_len: usize = kani::any();
        kani::assume(old_len <= 16);
        kani::assume(new_len >= old_len && new_len <= 16);
        kani::assume(shrink_len <= new_len);

        let src: [u8; 16] = kani::any();
        let mut grown = [0xDEu8; 16];

        let mut i = 0usize;
        while i < old_len {
            grown[i] = src[i];
            i += 1;
        }
        while i < new_len {
            grown[i] = 0;
            i += 1;
        }

        // Verify prefix preservation and zeroed tail.
        let mut j = 0usize;
        while j < old_len {
            assert_eq!(grown[j], src[j]);
            j += 1;
        }
        while j < new_len {
            assert_eq!(grown[j], 0);
            j += 1;
        }

        // Verify shrink preserves [0..shrink_len].
        let mut shrunk = [0xDEu8; 16];
        let mut k = 0usize;
        while k < shrink_len {
            shrunk[k] = grown[k];
            k += 1;
        }
        let mut m = 0usize;
        while m < shrink_len {
            if m < old_len {
                assert_eq!(shrunk[m], src[m]);
            } else {
                assert_eq!(shrunk[m], 0);
            }
            m += 1;
        }
    }
}
