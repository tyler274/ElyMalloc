//! Unix `mmap` / `mprotect` / 4 MiB segments. Shared by Linux, macOS, and BSDs.

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
use super::platform::{BackingMemory, Platform};
use super::platform::{SyncCell, PROT_NONE, PROT_READ, PROT_WRITE};
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
use super::tls_slot::NativeTls;
use super::{mix_rng, random_u64};
use crate::align_up;
use crate::spin::SpinLock;
use crate::{MEDIUM_PAGE_SIZE, SLICE_SIZE};
use core::ffi::c_char;
use core::ptr;
use core::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};

/// Highest inclusive user VA (`(1 << va_bits) - 1`). `usize::MAX` means no clip.
static VA_LIMIT: AtomicUsize = AtomicUsize::new(usize::MAX);

/// Record the usable VA width so later `mmap` results above it are rejected.
pub(super) fn set_va_bits(bits: usize) {
    if bits == 0 || bits >= usize::BITS as usize {
        VA_LIMIT.store(usize::MAX, Ordering::Release);
    } else {
        VA_LIMIT.store((1usize << bits) - 1, Ordering::Release);
    }
}

pub(super) fn clip_va(p: *mut u8, size: usize, committed: bool) -> *mut u8 {
    if p.is_null() {
        return p;
    }
    let limit = VA_LIMIT.load(Ordering::Acquire);
    if !crate::layout::va_in_limit(p.addr(), size, limit) {
        crate::stats::mmap_unmap(size, committed);
        unsafe {
            libc::munmap(p.cast(), size);
        }
        return ptr::null_mut();
    }
    p
}

#[cfg(target_os = "linux")]
pub const MAP_NORESERVE: i32 = libc::MAP_NORESERVE;
#[cfg(not(target_os = "linux"))]
pub const MAP_NORESERVE: i32 = 0;

static OS_PAGE_SIZE: AtomicUsize = AtomicUsize::new(0);

pub(super) fn init_page_size() {
    let n = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if n > 0 {
        OS_PAGE_SIZE.store(n as usize, Ordering::Release);
    } else {
        OS_PAGE_SIZE.store(4096, Ordering::Release);
    }
}

#[inline]
pub(super) fn page_size() -> usize {
    let n = OS_PAGE_SIZE.load(Ordering::Acquire);
    if n == 0 {
        init_page_size();
        OS_PAGE_SIZE.load(Ordering::Acquire).max(4096)
    } else {
        n
    }
}

pub(super) fn abort() -> ! {
    #[cfg(test)]
    {
        extern crate std;
        let bt = std::backtrace::Backtrace::force_capture();
        std::eprintln!("mimalloc abort:\n{bt}");
    }
    unsafe {
        libc::_exit(1);
    }
}

pub(super) fn yield_now() {
    unsafe {
        libc::sched_yield();
    }
}

/// Anonymous mapping; null on failure (does not set errno itself).
pub(super) unsafe fn mmap_anon(size: usize) -> *mut u8 {
    mmap_anon_prot(size, PROT_READ | PROT_WRITE, 0)
}

unsafe fn mmap_anon_prot(size: usize, prot: i32, extra_flags: i32) -> *mut u8 {
    if size == 0 {
        return ptr::null_mut();
    }
    let p = libc::mmap(
        ptr::null_mut(),
        size,
        prot,
        libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | extra_flags,
        -1,
        0,
    );
    if p == libc::MAP_FAILED {
        ptr::null_mut()
    } else {
        let committed = (prot & (PROT_READ | PROT_WRITE)) != 0;
        crate::stats::mmap_map(size, committed);
        clip_va(p.cast::<u8>(), size, committed)
    }
}

pub(super) unsafe fn munmap_ex(p: *mut u8, size: usize, committed: bool) {
    if p.is_null() || size == 0 {
        return;
    }
    if recycle_slice(p, size) {
        return;
    }
    if in_segment(p) {
        return;
    }
    crate::stats::mmap_unmap(size, committed);
    libc::munmap(p.cast(), size);
}

pub(super) unsafe fn mmap_aligned_prot(
    size: usize,
    align: usize,
    prot: i32,
    extra_flags: i32,
) -> *mut u8 {
    if size == 0 || align == 0 || !align.is_power_of_two() {
        return ptr::null_mut();
    }
    let os = page_size();
    let size = align_up(size, os);
    let align = align.max(os);
    if extra_flags == 0 && prot == (PROT_READ | PROT_WRITE) {
        if let Some(p) = segment_try_alloc(size, align) {
            return p;
        }
    }
    mmap_aligned_fresh(size, align, prot, extra_flags)
}

pub(super) fn mmap_aligned_fresh(
    size: usize,
    align: usize,
    prot: i32,
    extra_flags: i32,
) -> *mut u8 {
    let os = page_size();
    let total = size.saturating_add(align).saturating_add(os);
    if total < size {
        return ptr::null_mut();
    }
    let committed = (prot & (PROT_READ | PROT_WRITE)) != 0;
    let raw = unsafe { mmap_anon_prot(total, prot, extra_flags) };
    if raw.is_null() {
        return ptr::null_mut();
    }
    let (lead, trail) =
        crate::layout::aslr_aligned_slice(raw.addr(), total, size, align, random_u64() as usize);
    if lead >= os {
        crate::stats::mmap_unmap(lead, committed);
        unsafe {
            libc::munmap(raw.cast(), lead);
        }
    }
    let aligned_ptr = unsafe { raw.add(lead) };
    if trail >= os {
        crate::stats::mmap_unmap(trail, committed);
        unsafe {
            libc::munmap(aligned_ptr.add(size).cast(), trail);
        }
    }
    aligned_ptr
}

pub(super) fn fork_lock() {
    SEG_LOCK.lock_raw();
}

pub(super) unsafe fn force_unlock() {
    SEG_LOCK.force_unlock();
}

pub(super) fn set_errno(err: i32) {
    unsafe {
        *errno_location() = err;
    }
}

#[inline]
fn errno_location() -> *mut i32 {
    #[cfg(target_os = "linux")]
    unsafe {
        libc::__errno_location()
    }
    #[cfg(not(target_os = "linux"))]
    unsafe {
        libc::__error()
    }
}

pub(super) unsafe fn protect(p: *mut u8, size: usize) -> bool {
    if p.is_null() || size == 0 {
        return true;
    }
    libc::mprotect(p.cast(), size, PROT_NONE) == 0
}

pub(super) unsafe fn unprotect(p: *mut u8, size: usize) -> bool {
    if p.is_null() || size == 0 {
        return true;
    }
    libc::mprotect(p.cast(), size, PROT_READ | PROT_WRITE) == 0
}

pub(super) unsafe fn commit(p: *mut u8, size: usize) -> bool {
    unprotect(p, size)
}

pub(super) fn is_elevated() -> bool {
    #[cfg(miri)]
    {
        false
    }
    #[cfg(not(miri))]
    unsafe {
        libc::geteuid() != libc::getuid() || libc::getegid() != libc::getgid()
    }
}

pub(super) unsafe fn with_env(key_nul: &[u8], f: impl FnOnce(&[u8])) {
    let v = libc::getenv(key_nul.as_ptr().cast::<libc::c_char>());
    if v.is_null() {
        return;
    }
    let len = libc::strlen(v);
    f(core::slice::from_raw_parts(v.cast::<u8>(), len));
}

pub(super) unsafe fn realpath(
    fname: *const c_char,
    resolved: *mut c_char,
    buf: &mut [c_char],
) -> Option<*mut c_char> {
    if !resolved.is_null() {
        return Some(libc::realpath(fname, resolved));
    }
    let r = libc::realpath(fname, buf.as_mut_ptr());
    Some(r)
}

pub(super) fn register_atfork(
    prepare: unsafe extern "C" fn(),
    parent: unsafe extern "C" fn(),
    child: unsafe extern "C" fn(),
) {
    unsafe {
        libc::pthread_atfork(Some(prepare), Some(parent), Some(child));
    }
}

const SEGMENT_SIZE: usize = crate::LARGE_PAGE_SIZE;

#[repr(C)]
struct Seg {
    base: *mut u8,
    size: usize,
    bump: AtomicUsize,
    next: *mut Seg,
}

impl Seg {
    #[inline]
    fn try_bump_offset(&self, size: usize, align: usize) -> Option<usize> {
        loop {
            let pos = self.bump.load(Ordering::Relaxed);
            let aligned = align_up(pos, align.max(SLICE_SIZE));
            let new_pos = aligned.checked_add(size)?;
            if new_pos > self.size {
                return None;
            }
            if self
                .bump
                .compare_exchange_weak(pos, new_pos, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
            {
                return Some(aligned);
            }
        }
    }
}

struct MetaBump {
    cur: *mut u8,
    end: *mut u8,
}

static SEG_LOCK: SpinLock = SpinLock::new();
static SEGMENTS: AtomicPtr<Seg> = AtomicPtr::new(ptr::null_mut());
static CURRENT: AtomicPtr<Seg> = AtomicPtr::new(ptr::null_mut());
static FREE64: AtomicPtr<u8> = AtomicPtr::new(ptr::null_mut());
static FREE512: AtomicPtr<u8> = AtomicPtr::new(ptr::null_mut());
static META: SyncCell<MetaBump> = SyncCell::new(MetaBump {
    cur: ptr::null_mut(),
    end: ptr::null_mut(),
});

unsafe fn alloc_seg_meta() -> *mut Seg {
    let need = core::mem::size_of::<Seg>();
    let meta = META.get();
    if (*meta).cur.is_null() || (*meta).cur.add(need) > (*meta).end {
        let chunk = mmap_anon_prot(4096, PROT_READ | PROT_WRITE, 0);
        if chunk.is_null() {
            return ptr::null_mut();
        }
        (*meta).cur = chunk;
        (*meta).end = chunk.add(4096);
    }
    let s = (*meta).cur.cast::<Seg>();
    (*meta).cur = (*meta).cur.add(need);
    ptr::write_bytes(s.cast::<u8>(), 0, need);
    s
}

unsafe fn push_free(head: &AtomicPtr<u8>, p: *mut u8) {
    loop {
        let old = head.load(Ordering::Acquire);
        ptr::write(p.cast::<*mut u8>(), old);
        if head
            .compare_exchange_weak(old, p, Ordering::Release, Ordering::Relaxed)
            .is_ok()
        {
            return;
        }
    }
}

unsafe fn pop_free(head: &AtomicPtr<u8>) -> *mut u8 {
    loop {
        let p = head.load(Ordering::Acquire);
        if p.is_null() {
            return ptr::null_mut();
        }
        let next = ptr::read(p.cast::<*mut u8>());
        if head
            .compare_exchange_weak(p, next, Ordering::Release, Ordering::Relaxed)
            .is_ok()
        {
            return p;
        }
    }
}

fn free_head_for(size: usize) -> Option<&'static AtomicPtr<u8>> {
    if size == SLICE_SIZE {
        Some(&FREE64)
    } else if size == MEDIUM_PAGE_SIZE {
        Some(&FREE512)
    } else {
        None
    }
}

unsafe fn recycle_slice(p: *mut u8, size: usize) -> bool {
    if !in_segment(p) {
        return false;
    }
    let Some(head) = free_head_for(size) else {
        return true;
    };
    let _g = SEG_LOCK.lock();
    push_free(head, p);
    true
}

fn in_segment(p: *mut u8) -> bool {
    if p.is_null() {
        return false;
    }
    let addr = p.addr();
    let mut s = SEGMENTS.load(Ordering::Acquire);
    while !s.is_null() {
        unsafe {
            let base = (*s).base.addr();
            let end = base.wrapping_add((*s).size);
            if addr >= base && addr < end {
                return true;
            }
            s = (*s).next;
        }
    }
    false
}

unsafe fn new_segment() -> *mut Seg {
    let s = alloc_seg_meta();
    if s.is_null() {
        return ptr::null_mut();
    }
    let raw = mmap_aligned_fresh(SEGMENT_SIZE, SLICE_SIZE, PROT_READ | PROT_WRITE, 0);
    if raw.is_null() {
        return ptr::null_mut();
    }
    (*s).base = raw;
    (*s).size = SEGMENT_SIZE;
    (*s).bump = AtomicUsize::new(0);
    loop {
        let old = SEGMENTS.load(Ordering::Acquire);
        (*s).next = old;
        if SEGMENTS
            .compare_exchange_weak(old, s, Ordering::Release, Ordering::Relaxed)
            .is_ok()
        {
            break;
        }
    }
    CURRENT.store(s, Ordering::Release);
    s
}

unsafe fn segment_try_alloc(size: usize, align: usize) -> Option<*mut u8> {
    if size > MEDIUM_PAGE_SIZE || align > SLICE_SIZE || size & (SLICE_SIZE - 1) != 0 {
        return None;
    }
    let _g = SEG_LOCK.lock();
    if let Some(head) = free_head_for(size) {
        let p = pop_free(head);
        if !p.is_null() {
            ptr::write_bytes(p, 0, core::mem::size_of::<*mut u8>());
            return Some(p);
        }
    }
    let mut s = CURRENT.load(Ordering::Acquire);
    if s.is_null() {
        s = new_segment();
        if s.is_null() {
            return None;
        }
    }
    loop {
        if let Some(aligned) = (*s).try_bump_offset(size, align) {
            return Some((*s).base.add(aligned));
        }
        s = new_segment();
        if s.is_null() {
            return None;
        }
    }
}

pub(super) fn mix_from_tid(tid: u32) {
    mix_rng(
        (tid as u64)
            .wrapping_mul(0xA076_1D64_78BD_642F)
            .wrapping_add(page_size() as u64),
    );
}

/// `CLOCK_MONOTONIC` in ms, offset by 1 so a working clock never reads 0.
pub(super) fn monotonic_ms() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &raw mut ts) } != 0 {
        return 0;
    }
    (ts.tv_sec as u64)
        .saturating_mul(1000)
        .saturating_add(ts.tv_nsec as u64 / 1_000_000)
        .saturating_add(1)
}

/// Generic POSIX [`BackingMemory`] (FreeBSD / OpenBSD / non-Linux, non-macOS Unix).
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub struct UnixMemory;

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
unsafe impl BackingMemory for UnixMemory {
    const MIN_PAGE_SIZE: usize = 4096;
    const DEFAULT_VA_BITS: usize = 47;
    const MAP_NORESERVE_FLAG: i32 = MAP_NORESERVE;
    const SUPPORTS_GUARD_PAGES: bool = true;
    const SUPPORTS_RESET: bool = true;
    const SUPPORTS_DECOMMIT: bool = true;

    #[inline]
    fn page_size() -> usize {
        page_size()
    }

    #[inline]
    fn va_bits() -> usize {
        47
    }

    #[inline]
    unsafe fn alloc_anon(size: usize) -> *mut u8 {
        mmap_anon(size)
    }

    #[inline]
    unsafe fn alloc_aligned(size: usize, align: usize, prot: i32, extra_flags: i32) -> *mut u8 {
        mmap_aligned_prot(size, align, prot, extra_flags)
    }

    #[inline]
    unsafe fn free_pages(ptr: *mut u8, size: usize, committed: bool) {
        munmap_ex(ptr, size, committed);
    }

    #[inline]
    unsafe fn protect(ptr: *mut u8, size: usize) -> bool {
        protect(ptr, size)
    }

    #[inline]
    unsafe fn unprotect(ptr: *mut u8, size: usize) -> bool {
        unprotect(ptr, size)
    }

    #[inline]
    unsafe fn commit(ptr: *mut u8, size: usize) -> bool {
        commit(ptr, size)
    }

    #[inline]
    unsafe fn decommit(p: *mut u8, size: usize) {
        if !p.is_null() && size != 0 {
            libc::madvise(p.cast(), size, libc::MADV_DONTNEED);
        }
    }

    #[inline]
    unsafe fn reset(p: *mut u8, size: usize) {
        if p.is_null() || size == 0 {
            return;
        }
        if libc::madvise(p.cast(), size, libc::MADV_FREE) != 0 {
            libc::madvise(p.cast(), size, libc::MADV_DONTNEED);
        }
    }
}

/// Generic POSIX [`Platform`].
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub struct UnixPlatform;

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
unsafe impl Platform for UnixPlatform {
    type Memory = UnixMemory;
    type Tls = NativeTls;

    const HAS_THREADS: bool = true;
    const HAS_FORK: bool = true;
    const HAS_ENV: bool = true;
    const DEFAULT_ALLOW_THP: i64 = 0;

    fn init() {
        init_page_size();
        set_va_bits(UnixMemory::va_bits());
        mix_from_tid(Self::thread_id());
    }

    #[inline]
    fn thread_id() -> u32 {
        unsafe { libc::pthread_self() as u32 }
    }

    #[inline]
    fn yield_now() {
        yield_now();
    }

    fn abort() -> ! {
        abort()
    }

    #[inline]
    fn now_ms() -> u64 {
        monotonic_ms()
    }

    #[inline]
    fn set_errno(err: i32) {
        set_errno(err);
    }

    #[inline]
    fn is_elevated() -> bool {
        is_elevated()
    }

    #[inline]
    unsafe fn with_env(key_nul: &[u8], f: impl FnOnce(&[u8])) {
        with_env(key_nul, f);
    }

    #[inline]
    unsafe fn realpath(
        fname: *const c_char,
        resolved: *mut c_char,
        buf: &mut [c_char],
    ) -> Option<*mut c_char> {
        realpath(fname, resolved, buf)
    }

    #[inline]
    fn fork_lock() {
        fork_lock();
    }

    #[inline]
    unsafe fn force_unlock() {
        force_unlock();
    }

    #[inline]
    fn register_atfork(
        prepare: unsafe extern "C" fn(),
        parent: unsafe extern "C" fn(),
        child: unsafe extern "C" fn(),
    ) {
        register_atfork(prepare, parent, child);
    }
}
