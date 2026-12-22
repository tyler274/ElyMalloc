//! Freestanding `no_std` platform backend for `*-unknown-uefi` and `*-unknown-none`.
//!
//! Zero `std` and zero `libc` dependencies. Firmware (UEFI BootServices in
//! TYL-145) or bare-metal kernels (Elysia kernel VMM/PMM in TYL-146) register a
//! static [`FreestandingHooks`] table once at early boot via [`install_hooks`].
//! Before hooks are installed, page allocation cleanly fails with null (OOM)
//! rather than invoking nonexistent OS syscalls.

use super::mix_rng;
use super::platform::{BackingMemory, Platform, SingleThreadTls, PROT_READ, PROT_WRITE};
use core::ptr;
use core::sync::atomic::{AtomicI32, AtomicPtr, AtomicUsize, Ordering};

/// Runtime platform hooks supplied by a UEFI or bare-metal kernel host.
///
/// Installed once at early boot via [`install_hooks`]. Optional callbacks fall
/// back to safe freestanding defaults (e.g. `thread_id = 1`, `now_ms = 0`,
/// `yield_now = spin_loop`, hardware trap on `abort`).
pub struct FreestandingHooks {
    /// Runtime hardware page size in bytes (power of two >= 4096).
    pub page_size: fn() -> usize,
    /// Usable virtual-address bit width (in `32..=57`).
    pub va_bits: fn() -> usize,
    /// Allocate `size` bytes aligned to `align` with protection `prot` and `extra_flags`.
    pub alloc_pages: unsafe fn(size: usize, align: usize, prot: i32, extra_flags: i32) -> *mut u8,
    /// Release a range previously returned by `alloc_pages`.
    pub free_pages: unsafe fn(ptr: *mut u8, size: usize, committed: bool),
    /// Mark `[ptr, ptr + size)` inaccessible (hardware guard page).
    pub protect: Option<unsafe fn(ptr: *mut u8, size: usize) -> bool>,
    /// Restore read-write permissions on `[ptr, ptr + size)`.
    pub unprotect: Option<unsafe fn(ptr: *mut u8, size: usize) -> bool>,
    /// Commit reserved pages for read-write access.
    pub commit: Option<unsafe fn(ptr: *mut u8, size: usize) -> bool>,
    /// Decommit / discard physical backing pages.
    pub decommit: Option<unsafe fn(ptr: *mut u8, size: usize)>,
    /// Hint that physical pages may be recycled while keeping VA mapping.
    pub reset: Option<unsafe fn(ptr: *mut u8, size: usize)>,
    /// Non-zero identifier for the current CPU/thread (`0` is reserved).
    pub thread_id: Option<fn() -> u32>,
    /// Yield or pause execution during lock contention.
    pub yield_now: Option<fn()>,
    /// Monotonic clock in milliseconds (offset by +1, or `0` if unavailable).
    pub now_ms: Option<fn() -> u64>,
    /// Fatal allocator abort handler (must never return and must not allocate).
    pub abort: Option<fn() -> !>,
    /// Optional entropy mixed into the allocator PRNG at `init()`.
    pub entropy_seed: Option<fn() -> u64>,
}

static HOOKS: AtomicPtr<FreestandingHooks> = AtomicPtr::new(ptr::null_mut());
static VA_LIMIT: AtomicUsize = AtomicUsize::new(usize::MAX);
static ERRNO: AtomicI32 = AtomicI32::new(0);

/// Install the freestanding platform hooks once at early boot.
///
/// Returns `true` if `hooks` were installed, or `false` if hooks were already
/// registered by an earlier call.
pub fn install_hooks(hooks: &'static FreestandingHooks) -> bool {
    let raw = (&raw const *hooks).cast_mut();
    HOOKS
        .compare_exchange(ptr::null_mut(), raw, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
}

/// Return the installed freestanding hooks, if any.
#[inline]
pub fn hooks() -> Option<&'static FreestandingHooks> {
    let p = HOOKS.load(Ordering::Acquire);
    if p.is_null() {
        None
    } else {
        // SAFETY: `HOOKS` is only ever populated from `&'static FreestandingHooks`.
        Some(unsafe { &*p })
    }
}

/// Read the freestanding errno cell (diagnostics / tests).
#[inline]
pub fn last_errno() -> i32 {
    ERRNO.load(Ordering::Relaxed)
}

#[cfg(test)]
pub(crate) fn reset_hooks_for_test() {
    HOOKS.store(ptr::null_mut(), Ordering::Release);
    VA_LIMIT.store(usize::MAX, Ordering::Release);
    ERRNO.store(0, Ordering::Release);
}

fn set_va_bits(bits: usize) {
    if bits == 0 || bits >= usize::BITS as usize {
        VA_LIMIT.store(usize::MAX, Ordering::Release);
    } else {
        VA_LIMIT.store((1usize << bits) - 1, Ordering::Release);
    }
}

unsafe fn clip_va(p: *mut u8, size: usize, committed: bool) -> *mut u8 {
    if p.is_null() {
        return p;
    }
    let limit = VA_LIMIT.load(Ordering::Acquire);
    let addr = p.addr();
    let last = addr.saturating_add(size.saturating_sub(1));
    if addr > limit || last > limit {
        FreestandingMemory::free_pages(p, size, committed);
        return ptr::null_mut();
    }
    p
}

/// Zero-sized [`BackingMemory`] delegating to registered [`FreestandingHooks`].
pub struct FreestandingMemory;

unsafe impl BackingMemory for FreestandingMemory {
    const MIN_PAGE_SIZE: usize = 4096;
    const DEFAULT_VA_BITS: usize = 48;
    const MAP_NORESERVE_FLAG: i32 = 0;
    const SUPPORTS_GUARD_PAGES: bool = false;
    const SUPPORTS_RESET: bool = false;
    const SUPPORTS_DECOMMIT: bool = false;

    #[inline]
    fn page_size() -> usize {
        hooks()
            .map(|h| (h.page_size)().max(Self::MIN_PAGE_SIZE))
            .unwrap_or(Self::MIN_PAGE_SIZE)
    }

    #[inline]
    fn va_bits() -> usize {
        hooks()
            .map(|h| (h.va_bits)().clamp(32, 57))
            .unwrap_or(Self::DEFAULT_VA_BITS)
    }

    unsafe fn alloc_anon(size: usize) -> *mut u8 {
        Self::alloc_aligned(size, Self::page_size(), PROT_READ | PROT_WRITE, 0)
    }

    unsafe fn alloc_aligned(size: usize, align: usize, prot: i32, extra_flags: i32) -> *mut u8 {
        if size == 0 || align == 0 || !align.is_power_of_two() {
            return ptr::null_mut();
        }
        let Some(h) = hooks() else {
            return ptr::null_mut();
        };
        let ps = Self::page_size();
        let size = crate::align_up(size, ps);
        let align = align.max(ps);
        let p = (h.alloc_pages)(size, align, prot, extra_flags);
        if p.is_null() {
            return ptr::null_mut();
        }
        let committed = (prot & (PROT_READ | PROT_WRITE)) != 0;
        crate::stats::mmap_map(size, committed);
        clip_va(p, size, committed)
    }

    unsafe fn free_pages(p: *mut u8, size: usize, committed: bool) {
        if p.is_null() || size == 0 {
            return;
        }
        crate::stats::mmap_unmap(size, committed);
        if let Some(h) = hooks() {
            (h.free_pages)(p, size, committed);
        }
    }

    unsafe fn protect(p: *mut u8, size: usize) -> bool {
        if p.is_null() || size == 0 {
            return true;
        }
        match hooks().and_then(|h| h.protect) {
            Some(f) => f(p, size),
            None => true,
        }
    }

    unsafe fn unprotect(p: *mut u8, size: usize) -> bool {
        if p.is_null() || size == 0 {
            return true;
        }
        match hooks().and_then(|h| h.unprotect) {
            Some(f) => f(p, size),
            None => true,
        }
    }

    unsafe fn commit(p: *mut u8, size: usize) -> bool {
        if p.is_null() || size == 0 {
            return true;
        }
        match hooks().and_then(|h| h.commit) {
            Some(f) => f(p, size),
            None => Self::unprotect(p, size),
        }
    }

    unsafe fn decommit(p: *mut u8, size: usize) {
        if p.is_null() || size == 0 {
            return;
        }
        if let Some(f) = hooks().and_then(|h| h.decommit) {
            f(p, size);
        }
    }

    unsafe fn reset(p: *mut u8, size: usize) {
        if p.is_null() || size == 0 {
            return;
        }
        if let Some(f) = hooks().and_then(|h| h.reset) {
            f(p, size);
        }
    }
}

/// Zero-sized [`Platform`] for freestanding `*-unknown-uefi` and `*-unknown-none` targets.
pub struct FreestandingPlatform;

unsafe impl Platform for FreestandingPlatform {
    type Memory = FreestandingMemory;
    type Tls = SingleThreadTls;

    const HAS_THREADS: bool = false;
    const HAS_FORK: bool = false;
    const HAS_ENV: bool = false;
    const DEFAULT_ALLOW_THP: i64 = 0;

    fn init() {
        set_va_bits(FreestandingMemory::va_bits());
        let seed = hooks()
            .and_then(|h| h.entropy_seed)
            .map(|f| f())
            .unwrap_or(0);
        mix_rng(
            (Self::thread_id() as u64)
                .wrapping_mul(0xA076_1D64_78BD_642F)
                .wrapping_add(FreestandingMemory::page_size() as u64)
                ^ seed,
        );
    }

    #[inline]
    fn thread_id() -> u32 {
        hooks()
            .and_then(|h| h.thread_id)
            .map(|f| f().max(1))
            .unwrap_or(1)
    }

    #[inline]
    fn yield_now() {
        if let Some(f) = hooks().and_then(|h| h.yield_now) {
            f();
        } else {
            core::hint::spin_loop();
        }
    }

    fn abort() -> ! {
        if let Some(f) = hooks().and_then(|h| h.abort) {
            f();
        }
        hardware_trap()
    }

    #[inline]
    fn now_ms() -> u64 {
        hooks().and_then(|h| h.now_ms).map(|f| f()).unwrap_or(0)
    }

    #[inline]
    fn set_errno(err: i32) {
        ERRNO.store(err, Ordering::Relaxed);
    }
}

fn hardware_trap() -> ! {
    #[cfg(target_arch = "x86_64")]
    // SAFETY: `ud2` is the architectural x86_64 trap instruction for fatal aborts.
    unsafe {
        core::arch::asm!("ud2", options(noreturn, nomem, nostack));
    }
    #[cfg(target_arch = "aarch64")]
    // SAFETY: `brk #1` is the architectural AArch64 trap instruction for fatal aborts.
    unsafe {
        core::arch::asm!("brk #1", options(noreturn, nomem, nostack));
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    loop {
        core::hint::spin_loop();
    }
}

#[cfg(test)]
mod tests {
    use super::super::platform::{StaticPagePool, PROT_NONE};
    use super::*;

    static FS_POOL: StaticPagePool<16, 4096> = StaticPagePool::new();

    fn mock_page_size() -> usize {
        4096
    }

    fn mock_va_bits() -> usize {
        48
    }

    unsafe fn mock_alloc(size: usize, align: usize, prot: i32, _extra: i32) -> *mut u8 {
        FS_POOL.alloc_aligned(size, align, prot)
    }

    unsafe fn mock_free(ptr: *mut u8, size: usize, _committed: bool) {
        FS_POOL.free_pages(ptr, size);
    }

    unsafe fn mock_protect(ptr: *mut u8, size: usize) -> bool {
        FS_POOL.set_prot(ptr, size, PROT_NONE)
    }

    unsafe fn mock_unprotect(ptr: *mut u8, size: usize) -> bool {
        FS_POOL.set_prot(ptr, size, PROT_READ | PROT_WRITE)
    }

    fn mock_tid() -> u32 {
        7
    }

    fn mock_now_ms() -> u64 {
        1234
    }

    fn mock_entropy() -> u64 {
        0xCAFE_BABE_1234_5678
    }

    static MOCK_HOOKS: FreestandingHooks = FreestandingHooks {
        page_size: mock_page_size,
        va_bits: mock_va_bits,
        alloc_pages: mock_alloc,
        free_pages: mock_free,
        protect: Some(mock_protect),
        unprotect: Some(mock_unprotect),
        commit: None,
        decommit: None,
        reset: None,
        thread_id: Some(mock_tid),
        yield_now: None,
        now_ms: Some(mock_now_ms),
        abort: None,
        entropy_seed: Some(mock_entropy),
    };

    #[test]
    fn freestanding_hooks_lifecycle_and_dispatch() {
        reset_hooks_for_test();

        // Without hooks, defaults are safe and alloc returns null.
        assert!(hooks().is_none());
        assert_eq!(FreestandingMemory::page_size(), 4096);
        assert_eq!(FreestandingMemory::va_bits(), 48);
        assert_eq!(FreestandingPlatform::thread_id(), 1);
        assert_eq!(FreestandingPlatform::now_ms(), 0);
        unsafe {
            assert!(FreestandingMemory::alloc_anon(4096).is_null());
        }

        // First install succeeds; second install is rejected.
        assert!(install_hooks(&MOCK_HOOKS));
        assert!(!install_hooks(&MOCK_HOOKS));
        assert!(hooks().is_some());

        FreestandingPlatform::init();
        assert_eq!(FreestandingPlatform::thread_id(), 7);
        assert_eq!(FreestandingPlatform::now_ms(), 1234);

        FreestandingPlatform::set_errno(crate::os::ENOMEM);
        assert_eq!(last_errno(), crate::os::ENOMEM);

        unsafe {
            let p = FreestandingMemory::alloc_aligned(8192, 8192, PROT_READ | PROT_WRITE, 0);
            assert!(!p.is_null());
            assert_eq!(p.addr() % 8192, 0);
            assert_eq!(FS_POOL.page_prot(p), Some(PROT_READ | PROT_WRITE));

            assert!(FreestandingMemory::protect(p, 4096));
            assert_eq!(FS_POOL.page_prot(p), Some(PROT_NONE));
            assert!(FreestandingMemory::commit(p, 4096));
            assert_eq!(FS_POOL.page_prot(p), Some(PROT_READ | PROT_WRITE));

            FreestandingMemory::free_pages(p, 8192, true);
            assert_eq!(FS_POOL.page_prot(p), None);
        }

        reset_hooks_for_test();
    }
}
