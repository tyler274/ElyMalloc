//! OS and freestanding platform primitives behind zero-overhead `no_std` traits.
//!
//! `elymalloc` is `no_std` and must not call `std` (it allocates).
//! Target-specific backends (`linux`, `macos`, `unix`, `windows`, `wasm`,
//! `kani`, `freestanding`) implement [`BackingMemory`], [`PlatformTls`], and
//! [`Platform`]. Callers use [`Mapping`], [`TlsSlot`], [`thread_id`],
//! [`protect`], and [`purge`] with static monomorphized dispatch.
//!
//! Wrappers must not allocate (no libc malloc). Alignment over-maps then
//! trims lead/trail on Unix. Guard pages use `PROT_NONE` / `PAGE_NOACCESS`.

pub mod freestanding;
#[cfg(feature = "kernel")]
pub mod kernel;
pub mod platform;
#[cfg(feature = "uefi")]
pub mod uefi;

#[cfg(kani)]
mod kani;
#[cfg(all(target_os = "linux", not(kani)))]
mod linux;
#[cfg(all(target_os = "macos", not(kani)))]
mod macos;
#[cfg(all(any(unix, windows), not(kani)))]
mod tls_slot;
#[cfg(all(unix, not(kani)))]
mod unix;
#[cfg(all(target_arch = "wasm32", not(kani)))]
mod wasm;
#[cfg(all(windows, not(kani)))]
mod windows;

pub use platform::{
    BackingMemory, MappedRegion, Platform, PlatformTlsSlot, HUGE_OS_PAGE_SIZE, LARGE_OS_PAGE_SIZE,
    PROT_NONE, PROT_READ, PROT_WRITE,
};

#[cfg(kani)]
pub use kani::{get_errno, region_prot};

use core::ffi::c_char;
use core::sync::atomic::{AtomicU64, Ordering};

/// Active host [`Platform`] selected at compile time for the current target.
#[cfg(kani)]
pub type HostPlatform = kani::KaniPlatform;
#[cfg(all(not(kani), target_os = "linux"))]
pub type HostPlatform = linux::LinuxPlatform;
#[cfg(all(not(kani), target_os = "macos"))]
pub type HostPlatform = macos::MacosPlatform;
#[cfg(all(not(kani), unix, not(any(target_os = "linux", target_os = "macos"))))]
pub type HostPlatform = unix::UnixPlatform;
#[cfg(all(not(kani), windows))]
pub type HostPlatform = windows::WindowsPlatform;
#[cfg(all(not(kani), target_arch = "wasm32"))]
pub type HostPlatform = wasm::WasmPlatform;
#[cfg(all(not(kani), feature = "uefi", target_os = "uefi"))]
pub type HostPlatform = uefi::UefiPlatform;
#[cfg(all(not(kani), feature = "kernel", target_os = "none"))]
pub type HostPlatform = kernel::KernelPlatform;
#[cfg(all(
    not(kani),
    not(unix),
    not(windows),
    not(target_arch = "wasm32"),
    not(all(feature = "uefi", target_os = "uefi")),
    not(all(feature = "kernel", target_os = "none"))
))]
pub type HostPlatform = freestanding::FreestandingPlatform;

/// Active host [`BackingMemory`] provider.
pub type HostMemory = <HostPlatform as Platform>::Memory;
/// Active host [`PlatformTls`](platform::PlatformTls) slot implementation.
pub type HostTls = <HostPlatform as Platform>::Tls;
/// Owned anonymous mapping backed by [`HostMemory`].
pub type Mapping = MappedRegion<HostMemory>;
/// Process-wide TLS slot backed by [`HostTls`].
pub type TlsSlot = PlatformTlsSlot<HostTls>;

/// POSIX `ENOMEM` (same number on Linux, Darwin, Windows CRT, wasm, freestanding).
pub const ENOMEM: i32 = 12;
pub const EINVAL: i32 = 22;
/// Linux `EAGAIN` is 11; Darwin/BSD use 35. Match `<errno.h>` so C tests and
/// `mi_register_error` see the host value (C mimalloc passes `EAGAIN` from libc).
#[cfg(unix)]
pub const EAGAIN: i32 = libc::EAGAIN;
#[cfg(not(unix))]
pub const EAGAIN: i32 = 11;
pub const EFAULT: i32 = 14;
#[cfg(unix)]
pub const EOVERFLOW: i32 = libc::EOVERFLOW;
#[cfg(not(unix))]
pub const EOVERFLOW: i32 = 132;
#[cfg(unix)]
pub const ENOSYS: i32 = libc::ENOSYS;
#[cfg(not(unix))]
pub const ENOSYS: i32 = 40;

/// Backend-specific flag for uncommitted arena reservations (`MAP_NORESERVE` on Linux, `0` elsewhere).
pub const MAP_NORESERVE: i32 = HostMemory::MAP_NORESERVE_FLAG;

static RNG: AtomicU64 = AtomicU64::new(0x9E37_79B9_7F4A_7C15);

/// Cheap xorshift for ASLR-style jitter (not a cryptographic RNG).
#[allow(dead_code)]
pub fn random_u64() -> u64 {
    let mut x = RNG.load(Ordering::Relaxed);
    if x == 0 {
        x = 0x9E37_79B9_7F4A_7C15;
    }
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    RNG.store(x, Ordering::Relaxed);
    x
}

pub(crate) fn mix_rng(mix: u64) {
    RNG.fetch_xor(mix, Ordering::Relaxed);
}

#[inline]
pub fn init() {
    HostPlatform::init();
    #[cfg(not(kani))]
    mix_rng(crate::hw::hardware_entropy_u64());
}

#[inline]
pub fn page_size() -> usize {
    HostMemory::page_size()
}

#[inline]
#[allow(dead_code)]
pub fn va_bits() -> usize {
    HostMemory::va_bits()
}

#[inline]
pub fn page_map_key(addr: usize) -> usize {
    HostMemory::page_map_key(addr)
}

#[inline]
pub fn irq_save() -> usize {
    #[cfg(all(test, feature = "kernel", not(target_os = "none")))]
    if kernel::irq_hook_active_for_test() {
        return kernel::KernelPlatform::irq_save();
    }
    HostPlatform::irq_save()
}

#[inline]
pub unsafe fn irq_restore(flags: usize) {
    #[cfg(all(test, feature = "kernel", not(target_os = "none")))]
    if kernel::irq_hook_active_for_test() {
        kernel::KernelPlatform::irq_restore(flags);
        return;
    }
    HostPlatform::irq_restore(flags);
}

#[inline]
pub fn thread_id() -> u32 {
    HostPlatform::thread_id()
}

#[inline]
pub fn gettid() -> u32 {
    HostPlatform::thread_id()
}

#[inline]
pub fn yield_now() {
    HostPlatform::yield_now();
}

#[inline]
pub fn abort() -> ! {
    HostPlatform::abort()
}

#[inline]
pub fn now_ms() -> u64 {
    HostPlatform::now_ms()
}

#[inline]
pub fn set_errno(err: i32) {
    HostPlatform::set_errno(err);
}

#[inline]
pub fn is_elevated() -> bool {
    HostPlatform::is_elevated()
}

#[inline]
pub unsafe fn with_env(key_nul: &[u8], f: impl FnOnce(&[u8])) {
    HostPlatform::with_env(key_nul, f);
}

#[inline]
pub unsafe fn realpath(
    fname: *const c_char,
    resolved: *mut c_char,
    buf: &mut [c_char],
) -> Option<*mut c_char> {
    HostPlatform::realpath(fname, resolved, buf)
}

#[inline]
#[allow(dead_code)]
pub fn fork_lock() {
    HostPlatform::fork_lock();
}

#[inline]
#[allow(dead_code)]
pub unsafe fn force_unlock() {
    HostPlatform::force_unlock();
}

#[inline]
pub fn register_atfork(
    prepare: unsafe extern "C" fn(),
    parent: unsafe extern "C" fn(),
    child: unsafe extern "C" fn(),
) {
    HostPlatform::register_atfork(prepare, parent, child);
}

#[inline]
#[allow(dead_code)]
pub unsafe fn mmap_anon(size: usize) -> *mut u8 {
    HostMemory::alloc_anon(size)
}

#[inline]
#[allow(dead_code)]
pub unsafe fn mmap_aligned(size: usize, align: usize) -> *mut u8 {
    HostMemory::alloc_aligned(size, align, PROT_READ | PROT_WRITE, 0)
}

#[inline]
#[allow(dead_code)]
pub unsafe fn mmap_aligned_prot(size: usize, align: usize, prot: i32, extra_flags: i32) -> *mut u8 {
    HostMemory::alloc_aligned(size, align, prot, extra_flags)
}

#[inline]
pub unsafe fn munmap(p: *mut u8, size: usize) {
    HostMemory::free_pages(p, size, true);
}

#[inline]
#[allow(dead_code)]
pub unsafe fn munmap_ex(p: *mut u8, size: usize, committed: bool) {
    HostMemory::free_pages(p, size, committed);
}

#[inline]
pub unsafe fn protect(p: *mut u8, size: usize) -> bool {
    HostMemory::protect(p, size)
}

#[inline]
pub unsafe fn unprotect(p: *mut u8, size: usize) -> bool {
    HostMemory::unprotect(p, size)
}

#[inline]
pub unsafe fn commit(p: *mut u8, size: usize) -> bool {
    HostMemory::commit(p, size)
}

#[inline]
pub unsafe fn reuse(p: *mut u8, size: usize) {
    HostMemory::reuse(p, size);
}

#[inline]
pub unsafe fn mmap_large(size: usize, huge_1g: bool, large_only: bool) -> *mut u8 {
    HostMemory::alloc_large(size, huge_1g, large_only)
}

#[inline]
pub unsafe fn advise_hugepage(p: *mut u8, size: usize) -> bool {
    HostMemory::advise_hugepage(p, size)
}

#[inline]
pub unsafe fn bind_numa_preferred(p: *mut u8, size: usize, node: i32) -> bool {
    HostMemory::bind_numa_preferred(p, size, node)
}

#[inline]
pub fn numa_node_count() -> usize {
    HostMemory::numa_node_count()
}

pub fn enomem() {
    set_errno(ENOMEM);
    crate::hooks::error(ENOMEM);
}

pub fn einval() {
    set_errno(EINVAL);
    crate::hooks::error(EINVAL);
}

pub fn eagain() {
    set_errno(EAGAIN);
    crate::hooks::error(EAGAIN);
}

/// Report `EFAULT` without aborting (padding overflow / double-free).
pub fn efault_report() {
    set_errno(EFAULT);
    crate::hooks::error(EFAULT);
}

pub fn efault() -> ! {
    efault_report();
    abort();
}

/// Page-align conservatively *inside* `[p, p+size)` (C `mi_os_page_align_area_conservative`).
/// Preserves strict provenance of `p` via [`pointer::with_addr`].
fn align_inside(p: *mut u8, size: usize) -> Option<(*mut u8, usize)> {
    if p.is_null() || size == 0 {
        return None;
    }
    let os = page_size();
    if os == 0 {
        return None;
    }
    let addr = p.addr();
    let start = crate::align_up(addr, os);
    let end = addr.saturating_add(size) & !(os - 1);
    if end <= start {
        return None;
    }
    Some((p.with_addr(start), end - start))
}

/// C `_mi_os_purge`: decommit (`purge_decommits=1`, `MADV_DONTNEED`) or reset
/// (`purge_decommits=0`, `MADV_FREE` / `MEM_RESET`). Returns false without
/// touching memory when purging is disabled (`purge_delay < 0`) or the range
/// has no whole OS page. Null / 0 is a no-op.
///
/// Page-aligns conservatively *inside* the range so we never reset off the
/// mapping (C `_mi_os_reset` / v3.5.2 huge-page reset clamp).
pub unsafe fn purge(p: *mut u8, size: usize) -> bool {
    if crate::options::get(crate::options::OPTION_PURGE_DELAY) < 0 {
        return false;
    }
    let Some((start, csize)) = align_inside(p, size) else {
        return false;
    };
    crate::stats::purge(csize);
    if crate::options::is_enabled(crate::options::OPTION_PURGE_DECOMMITS) {
        HostMemory::decommit(start, csize);
    } else {
        reset(start, csize);
    }
    true
}

/// C `_mi_os_reset`: hint that the range is unused but keep it committed.
pub unsafe fn reset(p: *mut u8, size: usize) -> bool {
    let Some((start, csize)) = align_inside(p, size) else {
        return false;
    };
    crate::stats::reset_add(csize);
    HostMemory::reset(start, csize);
    true
}

/// C `mi_arena_purge_delay`: `purge_delay * arena_purge_mult` in ms.
/// `< 0` never purges, `0` purges immediately.
pub fn purge_delay_ms() -> i64 {
    let delay = crate::options::get(crate::options::OPTION_PURGE_DELAY);
    let mult = crate::options::get(crate::options::OPTION_ARENA_PURGE_MULT);
    if delay < 0 || mult < 0 {
        return -1;
    }
    if delay == 0 || mult == 0 {
        return 0;
    }
    delay.checked_mul(mult).unwrap_or(delay)
}

/// What to do with an empty page at collect time (see [`purge_step`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PurgeStep {
    /// Purging disabled (`purge_delay < 0`).
    Never,
    /// Purge now and clear the deadline.
    Now,
    /// First sighting: arm the deadline at this monotonic ms.
    Schedule(u64),
    /// Deadline armed but not reached.
    Wait,
}

/// Delayed-purge decision (C arena `purge_expire`). `expire == 0` means not
/// scheduled. `now == 0` means the backend has no clock (wasm/freestanding), so purge now.
pub fn purge_step(expire: u64, now: u64, delay_ms: i64, force: bool) -> PurgeStep {
    if delay_ms < 0 {
        PurgeStep::Never
    } else if force || delay_ms == 0 || now == 0 {
        PurgeStep::Now
    } else if expire == 0 {
        PurgeStep::Schedule(now.saturating_add(delay_ms as u64).max(1))
    } else if now >= expire {
        PurgeStep::Now
    } else {
        PurgeStep::Wait
    }
}

/// C `_mi_os_minimal_purge_size`. `allow_thp==2` (FULL) uses 2 MiB so
/// `MADV_DONTNEED` does not split transparent huge pages (Linux only).
pub fn min_purge_size() -> usize {
    let explicit = crate::options::get_size(crate::options::OPTION_MINIMAL_PURGE_SIZE);
    if explicit != 0 {
        crate::align_up(explicit, page_size())
    } else if HostPlatform::DEFAULT_ALLOW_THP == 2
        && crate::options::get(crate::options::OPTION_ALLOW_THP) == 2
    {
        LARGE_OS_PAGE_SIZE
    } else {
        page_size()
    }
}
