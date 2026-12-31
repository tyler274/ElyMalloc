//! `core::alloc::GlobalAlloc` for `#[global_allocator]` (including wasm32).
//!
//! Alignment > 16 uses [`crate::malloc_aligned`]; dealloc ignores layout and
//! looks the pointer up in the page map (same as `free`).

use crate::alloc as mi;
use core::alloc::{GlobalAlloc, Layout};
use core::ptr;

/// Process-wide ElyMalloc. Safe to use as `#[global_allocator]` on
/// `wasm32-unknown-unknown` and `wasm32-wasip1` with no C toolchain, and as a
/// `core::alloc::Allocator` handle (with `--features allocator-api` on Rust
/// 1.100+).
#[derive(Clone, Copy, Debug, Default)]
pub struct ElyMalloc;

unsafe impl GlobalAlloc for ElyMalloc {
    /// # Safety
    /// `layout` must be a valid [`Layout`]. The returned block is uninitialized.
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _irq = crate::spin::IrqGuard::new();
        mi::malloc_aligned(layout.size(), layout.align())
    }

    /// # Safety
    /// Same as [`GlobalAlloc::alloc`]; the block is zeroed on success.
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let p = self.alloc(layout);
        if !p.is_null() && layout.size() != 0 {
            // Zero outside the allocator's IrqGuard so large allocations do
            // not stall timer or hardware interrupts across `write_bytes`.
            ptr::write_bytes(p, 0, layout.size());
        }
        p
    }

    /// # Safety
    /// `ptr` must denote a live allocation from this allocator and `layout`
    /// must match the layout used for that allocation.
    unsafe fn dealloc(&self, ptr: *mut u8, _layout: Layout) {
        let _irq = crate::spin::IrqGuard::new();
        mi::free(ptr);
    }

    /// # Safety
    /// `ptr`/`layout` match a live allocation; `new_size` is the new request.
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let _irq = crate::spin::IrqGuard::new();
        if layout.align() <= 16 {
            return mi::realloc(ptr, new_size);
        }
        let q = mi::malloc_aligned(new_size, layout.align());
        if q.is_null() {
            return ptr::null_mut();
        }
        let n = core::cmp::min(layout.size(), new_size);
        if n != 0 && !ptr.is_null() {
            ptr::copy_nonoverlapping(ptr, q, n);
        }
        mi::free(ptr);
        q
    }
}

#[cfg(all(test, not(miri)))]
mod tests {
    extern crate std;
    use super::*;
    use std::vec::Vec;

    #[test]
    fn alloc_respects_layout_align() {
        let a = ElyMalloc;
        for align in [1usize, 8, 16, 32, 64, 256, 4096] {
            for size in [1usize, 48, 96, 4096] {
                let Ok(layout) = Layout::from_size_align(size, align) else {
                    continue;
                };
                unsafe {
                    let p = a.alloc(layout);
                    assert!(!p.is_null());
                    assert_eq!(p as usize % align, 0, "size={size} align={align}");
                    core::ptr::write_bytes(p, 0x3C, size);
                    a.dealloc(p, layout);
                }
            }
        }
    }

    #[test]
    fn alloc_zeroed_is_zero() {
        let a = ElyMalloc;
        let layout = Layout::from_size_align(1024, 32).unwrap();
        unsafe {
            let p = a.alloc_zeroed(layout);
            assert!(!p.is_null());
            for i in 0..1024 {
                assert_eq!(*p.add(i), 0);
            }
            a.dealloc(p, layout);
        }
    }

    #[test]
    fn realloc_preserves_prefix_and_align() {
        let a = ElyMalloc;
        let layout = Layout::from_size_align(48, 64).unwrap();
        unsafe {
            let p = a.alloc(layout);
            assert!(!p.is_null());
            core::ptr::write_bytes(p, 0x11, 48);
            let q = a.realloc(p, layout, 2048);
            assert!(!q.is_null());
            assert_eq!(q as usize % 64, 0);
            assert_eq!(*q, 0x11);
            a.dealloc(q, Layout::from_size_align(2048, 64).unwrap());
        }
    }

    #[test]
    fn realloc_shrinks() {
        let a = ElyMalloc;
        let layout = Layout::from_size_align(4096, 8).unwrap();
        unsafe {
            let p = a.alloc(layout);
            core::ptr::write_bytes(p, 0x22, 64);
            let q = a.realloc(p, layout, 32);
            assert!(!q.is_null());
            assert_eq!(*q, 0x22);
            a.dealloc(q, Layout::from_size_align(32, 8).unwrap());
        }
    }

    #[test]
    fn many_global_allocs() {
        let a = ElyMalloc;
        let mut v: Vec<(*mut u8, Layout)> = Vec::new();
        unsafe {
            for i in 0..256 {
                let layout = Layout::from_size_align((i % 64) + 1, 16).unwrap();
                let p = a.alloc(layout);
                assert!(!p.is_null());
                v.push((p, layout));
            }
            for (p, layout) in v {
                a.dealloc(p, layout);
            }
        }
    }
}
