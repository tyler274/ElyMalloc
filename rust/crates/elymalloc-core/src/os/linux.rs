//! Linux-only: `gettid`, THP purge, RISC-V VA probe.

pub use super::unix::*;

use super::unix;
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};

pub fn init() {
    unix::init_page_size();
    unix::set_va_bits(va_bits());
    unix::mix_from_tid(thread_id());
}

pub unsafe fn reuse(_p: *mut u8, _size: usize) {}

#[inline]
pub fn thread_id() -> u32 {
    gettid()
}

#[inline]
pub fn gettid() -> u32 {
    // `SYS_gettid` is the Linux ABI on every arch (glibc and musl).
    unsafe { libc::syscall(libc::SYS_gettid) as u32 }
}

pub unsafe fn madvise_dontneed(p: *mut u8, size: usize) {
    if p.is_null() || size == 0 {
        return;
    }
    crate::stats::purge(size);
    libc::madvise(p as *mut libc::c_void, size, libc::MADV_DONTNEED);
}

/// `MADV_FREE`, falling back to `MADV_DONTNEED` for good on `EINVAL`
/// (C `_mi_prim_reset`).
pub unsafe fn madvise_free(p: *mut u8, size: usize) {
    if p.is_null() || size == 0 {
        return;
    }
    static ADVICE: AtomicI32 = AtomicI32::new(libc::MADV_FREE);
    let advice = ADVICE.load(Ordering::Relaxed);
    loop {
        if libc::madvise(p as *mut libc::c_void, size, advice) == 0 {
            return;
        }
        let err = *libc::__errno_location();
        if err == libc::EAGAIN {
            continue;
        }
        if err == libc::EINVAL && advice == libc::MADV_FREE {
            ADVICE.store(libc::MADV_DONTNEED, Ordering::Relaxed);
            libc::madvise(p as *mut libc::c_void, size, libc::MADV_DONTNEED);
        }
        return;
    }
}

// `<linux/mman.h>`: `MAP_HUGE_SHIFT` encodings (defined here so every libc
// flavor, glibc and musl, agrees).
const MAP_HUGE_SHIFT: i32 = 26;
const MAP_HUGE_2MB: i32 = 21 << MAP_HUGE_SHIFT;
const MAP_HUGE_1GB: i32 = 30 << MAP_HUGE_SHIFT;
const MPOL_PREFERRED: libc::c_long = 1;

/// Set once a `MAP_HUGE_1GB` mapping fails (C `mi_huge_1gib_pages_unavailable`).
static HUGE_1G_UNAVAILABLE: AtomicBool = AtomicBool::new(false);
/// After a failed opportunistic large-page map, skip the next N tries
/// (C `large_page_try_ok`), so systems without hugetlbfs do not pay a failing
/// `mmap` per arena.
static LARGE_TRY_SKIP: AtomicUsize = AtomicUsize::new(0);

unsafe fn mmap_hugetlb(hint: *mut u8, size: usize, page_flag: i32) -> *mut u8 {
    // `MAP_NORESERVE` makes hugetlb maps fail on Linux (C strips it too).
    let p = libc::mmap(
        hint as *mut libc::c_void,
        size,
        libc::PROT_READ | libc::PROT_WRITE,
        libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_HUGETLB | page_flag,
        -1,
        0,
    );
    if p == libc::MAP_FAILED {
        return ptr::null_mut();
    }
    crate::stats::mmap_map(size, true);
    unix::clip_va(p as *mut u8, size, true)
}

/// Explicit large/huge OS page mapping (C `unix_mmap` with `allow_large`).
///
/// `huge_1g` asks for 1 GiB pages (falls back to 2 MiB hugetlb pages, as C
/// does). `large_only` callers (huge-page reservation) always try; otherwise
/// a failure backs off the next 8 attempts. `size` must be a multiple of the
/// page size requested. Null on failure.
pub unsafe fn mmap_large(size: usize, huge_1g: bool, large_only: bool) -> *mut u8 {
    mmap_large_at(ptr::null_mut(), size, huge_1g, large_only)
}

pub unsafe fn mmap_large_at(
    hint: *mut u8,
    size: usize,
    huge_1g: bool,
    large_only: bool,
) -> *mut u8 {
    if size == 0 || size % super::LARGE_OS_PAGE_SIZE != 0 {
        return ptr::null_mut();
    }
    if !large_only {
        let skip = LARGE_TRY_SKIP.load(Ordering::Acquire);
        if skip > 0 {
            let _ = LARGE_TRY_SKIP.compare_exchange(
                skip,
                skip - 1,
                Ordering::AcqRel,
                Ordering::Relaxed,
            );
            return ptr::null_mut();
        }
    }
    let mut p = ptr::null_mut();
    if huge_1g
        && size % super::HUGE_OS_PAGE_SIZE == 0
        && !HUGE_1G_UNAVAILABLE.load(Ordering::Relaxed)
    {
        p = mmap_hugetlb(hint, size, MAP_HUGE_1GB);
        if p.is_null() {
            HUGE_1G_UNAVAILABLE.store(true, Ordering::Relaxed);
        }
    }
    if p.is_null() {
        p = mmap_hugetlb(hint, size, MAP_HUGE_2MB);
    }
    if p.is_null() && !large_only {
        LARGE_TRY_SKIP.store(8, Ordering::Release);
    }
    p
}

/// `madvise(MADV_HUGEPAGE)` for transparent huge pages (C `unix_mmap` THP path).
pub unsafe fn advise_hugepage(p: *mut u8, size: usize) -> bool {
    if p.is_null() || size == 0 {
        return false;
    }
    libc::madvise(p as *mut libc::c_void, size, libc::MADV_HUGEPAGE) == 0
}

/// `mbind(MPOL_PREFERRED)` to `node` (C `_mi_prim_alloc_huge_os_pages`).
/// Nodes outside a 63-bit mask are ignored.
pub unsafe fn bind_numa_preferred(p: *mut u8, size: usize, node: i32) -> bool {
    if p.is_null() || size == 0 || node < 0 || node >= (usize::BITS as i32 - 1) {
        return false;
    }
    let mask: libc::c_ulong = 1 << node;
    libc::syscall(
        libc::SYS_mbind,
        p as *mut libc::c_void,
        size as libc::c_ulong,
        MPOL_PREFERRED,
        &mask as *const libc::c_ulong,
        (usize::BITS) as libc::c_ulong,
        0 as libc::c_uint,
    ) == 0
}

/// Highest `/sys/devices/system/node/nodeN` + 1 (C `_mi_prim_numa_node_count`).
/// Allocation-free; allows gaps of up to 4 missing nodes.
pub fn numa_node_count() -> usize {
    let prefix = b"/sys/devices/system/node/node";
    let mut buf = [0u8; 48];
    buf[..prefix.len()].copy_from_slice(prefix);
    let mut last_found = 0u32;
    let mut node = 1u32;
    while node < 256 {
        let mut digits = [0u8; 3];
        let mut n = node;
        let mut d = 0;
        while n > 0 {
            digits[d] = b'0' + (n % 10) as u8;
            n /= 10;
            d += 1;
        }
        let mut i = prefix.len();
        while d > 0 {
            d -= 1;
            buf[i] = digits[d];
            i += 1;
        }
        buf[i] = 0;
        let ok = unsafe { libc::access(buf.as_ptr() as *const libc::c_char, libc::R_OK) == 0 };
        if ok {
            last_found = node;
        } else if node - last_found > 4 {
            break;
        }
        node += 1;
    }
    last_found as usize + 1
}

/// Monotonic milliseconds for delayed purge (never 0 once the clock works).
pub fn now_ms() -> u64 {
    unix::monotonic_ms()
}

/// Usable virtual-address bits (C `unix_detect_virtual_address_bits`).
pub fn va_bits() -> usize {
    #[cfg(target_arch = "riscv64")]
    {
        probe_riscv_va_bits().unwrap_or(48)
    }
    #[cfg(not(target_arch = "riscv64"))]
    {
        47
    }
}

#[cfg(target_arch = "riscv64")]
fn probe_riscv_va_bits() -> Option<usize> {
    unsafe {
        let fd = libc::open(
            b"/proc/cpuinfo\0".as_ptr() as *const libc::c_char,
            libc::O_RDONLY,
        );
        if fd < 0 {
            return None;
        }
        let mut buf = [0u8; 4096];
        let n = libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len());
        libc::close(fd);
        if n <= 0 {
            return None;
        }
        let s = core::str::from_utf8(&buf[..n as usize]).ok()?;
        if s.contains("sv57") {
            return Some(57);
        }
        if s.contains("sv48") {
            return Some(48);
        }
        if s.contains("sv39") {
            return Some(39);
        }
        None
    }
}
