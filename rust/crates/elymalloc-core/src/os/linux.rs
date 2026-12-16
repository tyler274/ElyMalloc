//! Linux platform: `SYS_gettid`, THP purge, `MAP_HUGETLB`, NUMA `mbind`, RISC-V VA probe.

use super::platform::{BackingMemory, Platform, HUGE_OS_PAGE_SIZE, LARGE_OS_PAGE_SIZE};
use super::tls_slot::NativeTls;
use super::unix;
use core::ffi::c_char;
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};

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
        hint.cast(),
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
    unix::clip_va(p.cast::<u8>(), size, true)
}

fn mmap_large_at(hint: *mut u8, size: usize, huge_1g: bool, large_only: bool) -> *mut u8 {
    if size == 0 || size & (LARGE_OS_PAGE_SIZE - 1) != 0 {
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
        && size & (HUGE_OS_PAGE_SIZE - 1) == 0
        && !HUGE_1G_UNAVAILABLE.load(Ordering::Relaxed)
    {
        p = unsafe { mmap_hugetlb(hint, size, MAP_HUGE_1GB) };
        if p.is_null() {
            HUGE_1G_UNAVAILABLE.store(true, Ordering::Relaxed);
        }
    }
    if p.is_null() {
        p = unsafe { mmap_hugetlb(hint, size, MAP_HUGE_2MB) };
    }
    if p.is_null() && !large_only {
        LARGE_TRY_SKIP.store(8, Ordering::Release);
    }
    p
}

/// Highest `/sys/devices/system/node/nodeN` + 1 (C `_mi_prim_numa_node_count`).
/// Allocation-free; allows gaps of up to 4 missing nodes.
fn detect_numa_node_count() -> usize {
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
        let ok = unsafe { libc::access(buf.as_ptr().cast::<libc::c_char>(), libc::R_OK) == 0 };
        if ok {
            last_found = node;
        } else if node - last_found > 4 {
            break;
        }
        node += 1;
    }
    last_found as usize + 1
}

#[cfg(target_arch = "riscv64")]
fn probe_riscv_va_bits() -> Option<usize> {
    unsafe {
        let fd = libc::open(
            b"/proc/cpuinfo\0".as_ptr().cast::<libc::c_char>(),
            libc::O_RDONLY,
        );
        if fd < 0 {
            return None;
        }
        let mut buf = [0u8; 4096];
        let n = libc::read(fd, buf.as_mut_ptr().cast(), buf.len());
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

/// Linux [`BackingMemory`] implementation.
pub struct LinuxMemory;

unsafe impl BackingMemory for LinuxMemory {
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

    fn va_bits() -> usize {
        #[cfg(target_arch = "riscv64")]
        {
            probe_riscv_va_bits().unwrap_or(48)
        }
        #[cfg(not(target_arch = "riscv64"))]
        {
            47
        }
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
        if !p.is_null() && size != 0 {
            libc::madvise(p.cast(), size, libc::MADV_DONTNEED);
        }
    }

    /// `MADV_FREE`, falling back to `MADV_DONTNEED` for good on `EINVAL`
    /// (C `_mi_prim_reset`).
    unsafe fn reset(p: *mut u8, size: usize) {
        if p.is_null() || size == 0 {
            return;
        }
        static ADVICE: AtomicI32 = AtomicI32::new(libc::MADV_FREE);
        let advice = ADVICE.load(Ordering::Relaxed);
        loop {
            if libc::madvise(p.cast(), size, advice) == 0 {
                return;
            }
            let err = *libc::__errno_location();
            if err == libc::EAGAIN {
                continue;
            }
            if err == libc::EINVAL && advice == libc::MADV_FREE {
                ADVICE.store(libc::MADV_DONTNEED, Ordering::Relaxed);
                libc::madvise(p.cast(), size, libc::MADV_DONTNEED);
            }
            return;
        }
    }

    #[inline]
    unsafe fn alloc_large(size: usize, huge_1g: bool, large_only: bool) -> *mut u8 {
        mmap_large_at(ptr::null_mut(), size, huge_1g, large_only)
    }

    #[inline]
    unsafe fn advise_hugepage(p: *mut u8, size: usize) -> bool {
        if p.is_null() || size == 0 {
            return false;
        }
        libc::madvise(p.cast(), size, libc::MADV_HUGEPAGE) == 0
    }

    #[inline]
    unsafe fn bind_numa_preferred(p: *mut u8, size: usize, node: i32) -> bool {
        if p.is_null() || size == 0 || node < 0 || node >= (usize::BITS as i32 - 1) {
            return false;
        }
        let mask: libc::c_ulong = 1 << node;
        libc::syscall(
            libc::SYS_mbind,
            p.cast::<libc::c_void>(),
            size as libc::c_ulong,
            MPOL_PREFERRED,
            &raw const mask,
            (usize::BITS) as libc::c_ulong,
            0 as libc::c_uint,
        ) == 0
    }

    #[inline]
    fn numa_node_count() -> usize {
        detect_numa_node_count()
    }
}

/// Linux [`Platform`] implementation.
pub struct LinuxPlatform;

unsafe impl Platform for LinuxPlatform {
    type Memory = LinuxMemory;
    type Tls = NativeTls;

    const HAS_THREADS: bool = true;
    const HAS_FORK: bool = true;
    const HAS_ENV: bool = true;
    const DEFAULT_ALLOW_THP: i64 = 2;

    fn init() {
        unix::init_page_size();
        unix::set_va_bits(LinuxMemory::va_bits());
        unix::mix_from_tid(Self::thread_id());
    }

    #[inline]
    fn thread_id() -> u32 {
        // `SYS_gettid` is the Linux ABI on every arch (glibc and musl).
        unsafe { libc::syscall(libc::SYS_gettid) as u32 }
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
