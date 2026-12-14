//! OS memory primitives behind a small safe API.
//!
//! `elymalloc-core` is `no_std` and must not call `std` (it allocates). `unsafe`
//! stays in the backend (`mmap` / `VirtualAlloc` / `memory.grow`). Callers use
//! [`Mapping`], [`thread_id`], [`protect`], and [`purge`].
//!
//! Wrappers must not allocate (no libc malloc). Alignment over-maps then
//! trims lead/trail on Unix. Guard pages use `PROT_NONE` / `PAGE_NOACCESS`.

use core::ptr::NonNull;
use core::sync::atomic::{AtomicU64, Ordering};

/// POSIX `ENOMEM` (same number on Linux, Darwin, and in our wasm errno cell).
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

pub const PROT_NONE: i32 = 0;
pub const PROT_READ: i32 = 1;
pub const PROT_WRITE: i32 = 2;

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

/// Owned anonymous mapping. `Drop` unmaps unless [`Mapping::leak`] hands the
/// region to the page map / a page.
///
/// Under `cfg(kani)` the backend is a region table over a static buffer
/// (not kernel `mmap`); production is `mmap` / `VirtualAlloc` / `memory.grow`.
/// Proved: `mmap_anon_aligned_and_size`, `mapping_leak_stays_mapped`,
/// `munmap_then_remap_reuses`, `protect_none_then_unprotect`.
pub struct Mapping {
    ptr: NonNull<u8>,
    len: usize,
    committed: bool,
    leaked: bool,
}

impl Mapping {
    /// Reserve+commit `size` bytes (rounded up by the backend).
    pub fn anon(size: usize) -> Option<Self> {
        if size == 0 {
            return None;
        }
        let p = unsafe { mmap_anon(size) };
        NonNull::new(p).map(|ptr| Self {
            ptr,
            len: size,
            committed: true,
            leaked: false,
        })
    }

    /// `size` bytes aligned to `align` (both powers of two / page multiples).
    pub fn aligned(size: usize, align: usize) -> Option<Self> {
        if size == 0 || align == 0 {
            return None;
        }
        let p = unsafe { mmap_aligned(size, align) };
        NonNull::new(p).map(|ptr| Self {
            ptr,
            len: size,
            committed: true,
            leaked: false,
        })
    }

    /// Aligned map with explicit `prot` / extra mmap flags (arena reserve).
    pub fn aligned_prot(size: usize, align: usize, prot: i32, extra_flags: i32) -> Option<Self> {
        if size == 0 || align == 0 {
            return None;
        }
        let p = unsafe { mmap_aligned_prot(size, align, prot, extra_flags) };
        NonNull::new(p).map(|ptr| Self {
            ptr,
            len: size,
            committed: (prot & (PROT_READ | PROT_WRITE)) != 0,
            leaked: false,
        })
    }

    #[inline]
    pub fn as_ptr(&self) -> *mut u8 {
        self.ptr.as_ptr()
    }

    /// Transfer ownership to the page map. The caller must later [`unmap`].
    pub fn leak(mut self) -> *mut u8 {
        self.leaked = true;
        self.ptr.as_ptr()
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        if !self.leaked {
            unsafe {
                munmap_ex(self.ptr.as_ptr(), self.len, self.committed);
            }
        }
    }
}

/// Page-align conservatively *inside* `[p, p+size)` (C `mi_os_page_align_area_conservative`).
fn align_inside(p: *mut u8, size: usize) -> Option<(*mut u8, usize)> {
    if p.is_null() || size == 0 {
        return None;
    }
    let os = page_size();
    if os == 0 {
        return None;
    }
    let start = crate::align_up(p as usize, os);
    let end = (p as usize).saturating_add(size) & !(os - 1);
    if end <= start {
        return None;
    }
    Some((start as *mut u8, end - start))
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
    if crate::options::is_enabled(crate::options::OPTION_PURGE_DECOMMITS) {
        madvise_dontneed(start, csize);
    } else {
        crate::stats::purge(csize);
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
    madvise_free(start, csize);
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
/// scheduled. `now == 0` means the backend has no clock (wasm), so purge now.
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
    } else if cfg!(target_os = "linux")
        && crate::options::get(crate::options::OPTION_ALLOW_THP) == 2
    {
        LARGE_OS_PAGE_SIZE
    } else {
        page_size()
    }
}

/// Large (2 MiB) OS page (C `MI_UNIX_LARGE_PAGE_SIZE`).
pub const LARGE_OS_PAGE_SIZE: usize = 2 * 1024 * 1024;
/// Huge (1 GiB) OS page (C `MI_HUGE_OS_PAGE_SIZE`).
pub const HUGE_OS_PAGE_SIZE: usize = 1024 * 1024 * 1024;

/// Backends without `MAP_HUGETLB` / NUMA binding.
#[cfg(not(all(target_os = "linux", not(kani))))]
mod nolarge {
    /// No explicit large-page support: always null.
    pub unsafe fn mmap_large(_size: usize, _huge_1g: bool, _large_only: bool) -> *mut u8 {
        core::ptr::null_mut()
    }

    pub unsafe fn advise_hugepage(_p: *mut u8, _size: usize) -> bool {
        false
    }

    pub unsafe fn bind_numa_preferred(_p: *mut u8, _size: usize, _node: i32) -> bool {
        false
    }

    pub fn numa_node_count() -> usize {
        1
    }
}
#[cfg(not(all(target_os = "linux", not(kani))))]
pub use nolarge::*;

#[cfg(all(target_os = "linux", not(kani)))]
mod linux;
#[cfg(all(unix, not(kani)))]
mod unix;
#[cfg(all(target_os = "linux", not(kani)))]
pub use linux::*;

#[cfg(all(target_os = "macos", not(kani)))]
mod macos;
#[cfg(all(target_os = "macos", not(kani)))]
pub use macos::*;

#[cfg(all(unix, not(kani), not(any(target_os = "linux", target_os = "macos"))))]
pub use unix::*;

#[cfg(all(windows, not(kani)))]
mod windows;
#[cfg(all(windows, not(kani)))]
pub use windows::*;

#[cfg(all(target_arch = "wasm32", not(kani)))]
mod wasm;
#[cfg(all(target_arch = "wasm32", not(kani)))]
pub use wasm::*;

#[cfg(kani)]
mod kani;
#[cfg(kani)]
pub use kani::*;

#[cfg(all(not(target_arch = "wasm32"), not(kani)))]
mod tls_slot;
#[cfg(all(not(target_arch = "wasm32"), not(kani)))]
pub use tls_slot::TlsSlot;
