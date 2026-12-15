//! macOS platform: `pthread_threadid_np`, `MADV_FREE_REUSABLE` / `MADV_FREE_REUSE`.

use super::platform::{BackingMemory, Platform};
use super::tls_slot::NativeTls;
use super::unix;
use core::ffi::c_char;

/// macOS [`BackingMemory`] implementation.
pub struct MacosMemory;

unsafe impl BackingMemory for MacosMemory {
    const MIN_PAGE_SIZE: usize = 4096;
    const DEFAULT_VA_BITS: usize = 47;
    const MAP_NORESERVE_FLAG: i32 = unix::MAP_NORESERVE;
    const SUPPORTS_GUARD_PAGES: bool = true;
    const SUPPORTS_RESET: bool = true;
    const SUPPORTS_DECOMMIT: bool = true;

    #[inline]
    fn page_size() -> usize {
        unix::page_size()
    }

    #[inline]
    fn va_bits() -> usize {
        47
    }

    #[inline]
    unsafe fn alloc_anon(size: usize) -> *mut u8 {
        unix::mmap_anon(size)
    }

    #[inline]
    unsafe fn alloc_aligned(size: usize, align: usize, prot: i32, extra_flags: i32) -> *mut u8 {
        unix::mmap_aligned_prot(size, align, prot, extra_flags)
    }

    #[inline]
    unsafe fn free_pages(ptr: *mut u8, size: usize, committed: bool) {
        unix::munmap_ex(ptr, size, committed);
    }

    #[inline]
    unsafe fn protect(ptr: *mut u8, size: usize) -> bool {
        unix::protect(ptr, size)
    }

    #[inline]
    unsafe fn unprotect(ptr: *mut u8, size: usize) -> bool {
        unix::unprotect(ptr, size)
    }

    #[inline]
    unsafe fn commit(ptr: *mut u8, size: usize) -> bool {
        unix::commit(ptr, size)
    }

    #[inline]
    unsafe fn decommit(p: *mut u8, size: usize) {
        if p.is_null() || size == 0 {
            return;
        }
        // C #1097: `MADV_FREE_REUSABLE` keeps RSS accounting honest on Darwin.
        const MADV_FREE_REUSABLE: i32 = 8;
        if libc::madvise(p.cast(), size, MADV_FREE_REUSABLE) != 0 {
            libc::madvise(p.cast(), size, libc::MADV_DONTNEED);
        }
    }

    /// C `_mi_prim_reset` on Darwin: `MADV_FREE` (C keeps REUSABLE for decommit).
    #[inline]
    unsafe fn reset(p: *mut u8, size: usize) {
        if p.is_null() || size == 0 {
            return;
        }
        if libc::madvise(p.cast(), size, libc::MADV_FREE) != 0 {
            libc::madvise(p.cast(), size, libc::MADV_DONTNEED);
        }
    }

    /// Undo `decommit` (`MADV_FREE_REUSE`, C #1097).
    #[inline]
    unsafe fn reuse(p: *mut u8, size: usize) {
        if p.is_null() || size == 0 {
            return;
        }
        const MADV_FREE_REUSE: i32 = 9;
        let _ = libc::madvise(p.cast(), size, MADV_FREE_REUSE);
    }
}

/// macOS [`Platform`] implementation.
pub struct MacosPlatform;

unsafe impl Platform for MacosPlatform {
    type Memory = MacosMemory;
    type Tls = NativeTls;

    const HAS_THREADS: bool = true;
    const HAS_FORK: bool = true;
    const HAS_ENV: bool = true;
    const DEFAULT_ALLOW_THP: i64 = 0;

    fn init() {
        unix::init_page_size();
        unix::set_va_bits(MacosMemory::va_bits());
        unix::mix_from_tid(Self::thread_id());
    }

    #[inline]
    fn thread_id() -> u32 {
        unsafe {
            let mut tid: u64 = 0;
            // NULL thread => current (Darwin `pthread_threadid_np`).
            libc::pthread_threadid_np(0 as libc::pthread_t, &raw mut tid);
            tid as u32
        }
    }

    #[inline]
    fn yield_now() {
        unix::yield_now();
    }

    fn abort() -> ! {
        unix::abort()
    }

    #[inline]
    fn now_ms() -> u64 {
        unix::monotonic_ms()
    }

    #[inline]
    fn set_errno(err: i32) {
        unix::set_errno(err);
    }

    #[inline]
    fn is_elevated() -> bool {
        unix::is_elevated()
    }

    #[inline]
    unsafe fn with_env(key_nul: &[u8], f: impl FnOnce(&[u8])) {
        unix::with_env(key_nul, f);
    }

    #[inline]
    unsafe fn realpath(
        fname: *const c_char,
        resolved: *mut c_char,
        buf: &mut [c_char],
    ) -> Option<*mut c_char> {
        unix::realpath(fname, resolved, buf)
    }

    #[inline]
    fn fork_lock() {
        unix::fork_lock();
    }

    #[inline]
    unsafe fn force_unlock() {
        unix::force_unlock();
    }

    #[inline]
    fn register_atfork(
        prepare: unsafe extern "C" fn(),
        parent: unsafe extern "C" fn(),
        child: unsafe extern "C" fn(),
    ) {
        unix::register_atfork(prepare, parent, child);
    }
}
