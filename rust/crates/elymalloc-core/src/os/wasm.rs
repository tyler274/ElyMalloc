//! WebAssembly platform via `memory.grow`.
//!
//! No C toolchain, libc, or emscripten. Linear memory cannot shrink, so
//! `free_pages` only updates stats. Alignment padding is stranded (same as
//! rusty_alloc / C mimalloc's WASI `sbrk` path).

use super::mix_rng;
use super::platform::{BackingMemory, Platform, SingleThreadTls, PROT_READ, PROT_WRITE};
use crate::align_up;
use crate::spin::SpinLock;
use core::ptr;
use core::sync::atomic::{AtomicI32, Ordering};

/// Wasm linear-memory page (not the 4 KiB Linux page).
pub const WASM_PAGE: usize = 65536;

static GROW_LOCK: SpinLock = SpinLock::new();
static ERRNO: AtomicI32 = AtomicI32::new(0);

fn memory_end() -> usize {
    core::arch::wasm32::memory_size::<0>() * WASM_PAGE
}

unsafe fn grow_from_end(bytes: usize) -> *mut u8 {
    if bytes == 0 {
        return ptr::null_mut();
    }
    let pages = (bytes + WASM_PAGE - 1) / WASM_PAGE;
    let prev = core::arch::wasm32::memory_grow::<0>(pages);
    if prev == usize::MAX {
        return ptr::null_mut();
    }
    ptr::with_exposed_provenance_mut(prev * WASM_PAGE)
}

/// WebAssembly [`BackingMemory`] implementation.
pub struct WasmMemory;

unsafe impl BackingMemory for WasmMemory {
    const MIN_PAGE_SIZE: usize = WASM_PAGE;
    const DEFAULT_VA_BITS: usize = 32;
    const MAP_NORESERVE_FLAG: i32 = 0;
    const SUPPORTS_GUARD_PAGES: bool = false;
    const SUPPORTS_RESET: bool = false;
    const SUPPORTS_DECOMMIT: bool = false;

    #[inline]
    fn page_size() -> usize {
        WASM_PAGE
    }

    #[inline]
    fn va_bits() -> usize {
        32
    }

    unsafe fn alloc_anon(size: usize) -> *mut u8 {
        if size == 0 {
            return ptr::null_mut();
        }
        let _g = GROW_LOCK.lock();
        let p = grow_from_end(align_up(size, WASM_PAGE));
        if p.is_null() {
            return ptr::null_mut();
        }
        crate::stats::mmap_map(size, true);
        p
    }

    unsafe fn alloc_aligned(size: usize, align: usize, prot: i32, _extra_flags: i32) -> *mut u8 {
        if size == 0 || align == 0 || !align.is_power_of_two() {
            return ptr::null_mut();
        }
        let align = align.max(WASM_PAGE);
        let size = align_up(size, WASM_PAGE);
        let _g = GROW_LOCK.lock();
        let cur = memory_end();
        let pad = align_up(cur, align) - cur;
        let total = pad.saturating_add(size);
        if total < size {
            return ptr::null_mut();
        }
        let p = grow_from_end(total);
        if p.is_null() {
            return ptr::null_mut();
        }
        debug_assert_eq!(p.addr(), cur);
        let committed = (prot & (PROT_READ | PROT_WRITE)) != 0;
        crate::stats::mmap_map(size, committed);
        p.add(pad)
    }

    unsafe fn free_pages(p: *mut u8, size: usize, committed: bool) {
        // Linear memory cannot shrink; keep the range in the heap's free lists.
        if !p.is_null() && size != 0 {
            crate::stats::mmap_unmap(size, committed);
        }
    }
}

/// WebAssembly [`Platform`] implementation.
pub struct WasmPlatform;

unsafe impl Platform for WasmPlatform {
    type Memory = WasmMemory;
    type Tls = SingleThreadTls;

    const HAS_THREADS: bool = false;
    const HAS_FORK: bool = false;
    const HAS_ENV: bool = false;
    const DEFAULT_ALLOW_THP: i64 = 0;

    fn init() {
        mix_rng(
            (Self::thread_id() as u64)
                .wrapping_mul(0xA076_1D64_78BD_642F)
                .wrapping_add(WASM_PAGE as u64),
        );
    }

    #[inline]
    fn thread_id() -> u32 {
        1
    }

    #[inline]
    fn abort() -> ! {
        core::arch::wasm32::unreachable()
    }

    #[inline]
    fn set_errno(err: i32) {
        ERRNO.store(err, Ordering::Relaxed);
    }
}
