//! Two-level page map: each 64 KiB slice of the address space points at a `Page`.
//!
//! C can use a *flat* map (`_mi_page_map[addr >> 16]`) or a 2-level tree; this
//! rewrite always uses two levels so a 48-bit VA does not need a 4 GiB table.
//!
//! - L1: `addr >> (16+13)` → pointer to an L2 table (lazily `mmap`'d).
//! - L2: next 13 bits → `*mut Page` for that slice.
//!
//! A multi-slice page (medium/large/huge) stores the *same* `Page*` in every
//! covered slot (C: offset byte `1 < ofs <= 127` in the flat map). `free`
//! looks up the user pointer's slice; null means not ours.
//!
//! Empty L1 so `free(NULL)` and pre-init frees are safe (C issue #1341).

use crate::layout;
use crate::os;
use crate::page::Page;
#[cfg(not(kani))]
use crate::SLICE_SHIFT;
use core::ptr;
use core::sync::atomic::{AtomicPtr, Ordering};

/// Production widths are [`layout::PAGE_MAP_L2_BITS`] / `L1_BITS`. Kani uses a
/// tiny static 4x8 table keyed from `KANI_BASE` (or `os::page_map_key`).
#[cfg(kani)]
const L2_BITS: usize = 3;
#[cfg(not(kani))]
const L2_BITS: usize = layout::PAGE_MAP_L2_BITS;
#[cfg(kani)]
const L1_BITS: usize = 2;
#[cfg(not(kani))]
const L1_BITS: usize = layout::PAGE_MAP_L1_BITS;
#[cfg(kani)]
const MAP_SLICE_SHIFT: usize = 12; // 4 KiB slices in Kani's typed table
#[cfg(not(kani))]
const MAP_SLICE_SHIFT: usize = SLICE_SHIFT;
const L2_SIZE: usize = 1 << L2_BITS;
const L1_SIZE: usize = 1 << L1_BITS;

static L1: AtomicPtr<AtomicPtr<u8>> = AtomicPtr::new(ptr::null_mut());

#[cfg(kani)]
static KANI_BASE: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
#[cfg(kani)]
static KANI_L1: [AtomicPtr<u8>; L1_SIZE] = [const { AtomicPtr::new(ptr::null_mut()) }; L1_SIZE];
#[cfg(kani)]
static KANI_L2: [[AtomicPtr<Page>; L2_SIZE]; L1_SIZE] =
    [const { [const { AtomicPtr::new(ptr::null_mut()) }; L2_SIZE] }; L1_SIZE];

#[cfg(kani)]
pub fn set_kani_base(base: usize) {
    KANI_BASE.store(base, Ordering::Release);
}

/// Internal atomic pointer trait so [`install_l2_with`] runs identically on
/// `core::sync::atomic::AtomicPtr<u8>` in production and `loom::sync::atomic::AtomicPtr<u8>`
/// under `--cfg loom`.
pub(crate) trait AtomicRawPtr {
    fn load_ptr(&self, order: Ordering) -> *mut u8;
    fn compare_exchange_ptr(
        &self,
        current: *mut u8,
        new: *mut u8,
        success: Ordering,
        failure: Ordering,
    ) -> Result<*mut u8, *mut u8>;
}

impl AtomicRawPtr for AtomicPtr<u8> {
    #[inline]
    fn load_ptr(&self, order: Ordering) -> *mut u8 {
        self.load(order)
    }

    #[inline]
    fn compare_exchange_ptr(
        &self,
        current: *mut u8,
        new: *mut u8,
        success: Ordering,
        failure: Ordering,
    ) -> Result<*mut u8, *mut u8> {
        self.compare_exchange(current, new, success, failure)
    }
}

#[cfg(all(test, loom))]
impl AtomicRawPtr for loom::sync::atomic::AtomicPtr<u8> {
    #[inline]
    fn load_ptr(&self, order: Ordering) -> *mut u8 {
        self.load(order)
    }

    #[inline]
    fn compare_exchange_ptr(
        &self,
        current: *mut u8,
        new: *mut u8,
        success: Ordering,
        failure: Ordering,
    ) -> Result<*mut u8, *mut u8> {
        self.compare_exchange(current, new, success, failure)
    }
}

/// Lock-free lazy L2 installation shared between production [`get_or_create_l2`]
/// and Loom SMP model checking. `alloc()` returns `(raw_ptr, commit_on_win, drop_on_lose)`.
#[inline]
pub(crate) fn install_l2_with<A: AtomicRawPtr, T>(
    slot: &A,
    alloc: impl FnOnce() -> Option<(*mut u8, T)>,
    on_win: impl FnOnce(T),
) -> *mut u8 {
    let existing = slot.load_ptr(Ordering::Acquire);
    if !existing.is_null() {
        return existing;
    }
    let Some((raw, handle)) = alloc() else {
        return ptr::null_mut();
    };
    match slot.compare_exchange_ptr(ptr::null_mut(), raw, Ordering::Release, Ordering::Acquire) {
        Ok(_) => {
            on_win(handle);
            raw
        }
        Err(cur) => {
            drop(handle);
            cur
        }
    }
}

#[inline]
fn key_offset(addr: usize) -> usize {
    #[cfg(kani)]
    {
        let base = KANI_BASE.load(Ordering::Acquire);
        if base != 0 {
            addr.wrapping_sub(base)
        } else {
            os::page_map_key(addr)
        }
    }
    #[cfg(not(kani))]
    {
        os::page_map_key(addr)
    }
}

#[inline]
fn split(addr: usize) -> (usize, usize) {
    layout::page_map_split(key_offset(addr), MAP_SLICE_SHIFT, L2_BITS)
}

fn l1_table() -> *mut AtomicPtr<u8> {
    L1.load(Ordering::Acquire)
}

/// Reserve the L1 table. Idempotent; later inits lose the race and unmap their copy.
pub fn init() {
    if !l1_table().is_null() {
        return;
    }
    #[cfg(kani)]
    {
        let raw = KANI_L1.as_ptr() as *mut AtomicPtr<u8>;
        let _ = L1.compare_exchange(ptr::null_mut(), raw, Ordering::Release, Ordering::Acquire);
    }
    #[cfg(not(kani))]
    {
        let bytes = L1_SIZE * core::mem::size_of::<*mut u8>();
        let Some(map) = os::Mapping::anon(bytes) else {
            os::abort();
        };
        let raw = map.as_ptr();
        match L1.compare_exchange(
            ptr::null_mut(),
            raw as *mut AtomicPtr<u8>,
            Ordering::Release,
            Ordering::Acquire,
        ) {
            Ok(_) => {
                let _ = map.leak();
            }
            Err(_) => {}
        }
    }
}

unsafe fn l2_slot(l1_idx: usize) -> *mut AtomicPtr<u8> {
    let table = l1_table();
    if table.is_null() || l1_idx >= L1_SIZE {
        return ptr::null_mut();
    }
    table.add(l1_idx)
}

unsafe fn get_or_create_l2(l1_idx: usize) -> *mut AtomicPtr<Page> {
    let slot = l2_slot(l1_idx);
    if slot.is_null() {
        return ptr::null_mut();
    }
    #[cfg(kani)]
    {
        install_l2_with(
            &*slot,
            || Some((KANI_L2[l1_idx].as_ptr() as *mut u8, ())),
            |()| {},
        ) as *mut AtomicPtr<Page>
    }
    #[cfg(not(kani))]
    {
        let bytes = L2_SIZE * core::mem::size_of::<*mut Page>();
        install_l2_with(
            &*slot,
            || os::Mapping::anon(bytes).map(|m| (m.as_ptr(), m)),
            |m| {
                let _ = m.leak();
            },
        ) as *mut AtomicPtr<Page>
    }
}

/// Register every slice in `[base, base+bytes)` as belonging to `page`.
pub unsafe fn set_range(base: *mut u8, bytes: usize, page: *mut Page) {
    if base.is_null() || bytes == 0 || page.is_null() {
        return;
    }
    let slice_sz = 1usize << MAP_SLICE_SHIFT;
    #[cfg(kani)]
    {
        let rel = key_offset(base as usize);
        let end_rel = rel.saturating_add(bytes);
        let mut off = rel & !(slice_sz - 1);
        let max_iters = ((bytes + slice_sz - 1) >> MAP_SLICE_SHIFT) + 1;
        let mut iters = 0usize;
        while off < end_rel {
            if iters >= max_iters {
                break;
            }
            iters += 1;
            let (l1, l2) = layout::page_map_split(off, MAP_SLICE_SHIFT, L2_BITS);
            let table = get_or_create_l2(l1);
            if !table.is_null() {
                (*table.add(l2)).store(page, Ordering::Release);
            }
            off += slice_sz;
        }
        return;
    }
    #[cfg(not(kani))]
    {
        let start = base as usize;
        let end = start.saturating_add(bytes);
        let mut addr = start & !(slice_sz - 1);
        while addr < end {
            let (l1, l2) = split(addr);
            let table = get_or_create_l2(l1);
            if !table.is_null() {
                (*table.add(l2)).store(page, Ordering::Release);
            }
            addr += slice_sz;
        }
    }
}

/// Clear those slices (page is being unmapped).
pub unsafe fn clear_range(base: *mut u8, bytes: usize) {
    if base.is_null() || bytes == 0 {
        return;
    }
    let slice_sz = 1usize << MAP_SLICE_SHIFT;
    #[cfg(kani)]
    {
        let rel = key_offset(base as usize);
        let end_rel = rel.saturating_add(bytes);
        let mut off = rel & !(slice_sz - 1);
        let max_iters = ((bytes + slice_sz - 1) >> MAP_SLICE_SHIFT) + 1;
        let mut iters = 0usize;
        while off < end_rel {
            if iters >= max_iters {
                break;
            }
            iters += 1;
            let (l1, l2) = layout::page_map_split(off, MAP_SLICE_SHIFT, L2_BITS);
            let slot = l2_slot(l1);
            if !slot.is_null() {
                let table = (*slot).load(Ordering::Acquire) as *mut AtomicPtr<Page>;
                if !table.is_null() {
                    (*table.add(l2)).store(ptr::null_mut(), Ordering::Release);
                }
            }
            off += slice_sz;
        }
        return;
    }
    #[cfg(not(kani))]
    {
        let start = base as usize;
        let end = start.saturating_add(bytes);
        let mut addr = start & !(slice_sz - 1);
        while addr < end {
            let (l1, l2) = split(addr);
            let slot = l2_slot(l1);
            if !slot.is_null() {
                let table = (*slot).load(Ordering::Acquire) as *mut AtomicPtr<Page>;
                if !table.is_null() {
                    (*table.add(l2)).store(ptr::null_mut(), Ordering::Release);
                }
            }
            addr += slice_sz;
        }
    }
}

/// Owning page of `ptr`, or null if the slice is unused / map not committed.
#[inline]
pub unsafe fn get(ptr: *const u8) -> *mut Page {
    if ptr.is_null() {
        return ptr::null_mut();
    }
    let (l1, l2) = split(ptr as usize);
    let slot = l2_slot(l1);
    if slot.is_null() {
        return ptr::null_mut();
    }
    let table = (*slot).load(Ordering::Acquire) as *mut AtomicPtr<Page>;
    if table.is_null() {
        return ptr::null_mut();
    }
    (*table.add(l2)).load(Ordering::Acquire)
}
