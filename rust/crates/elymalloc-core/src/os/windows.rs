//! Windows `VirtualAlloc` platform. No partial free; 64 KiB granularity.

use super::mix_rng;
use super::platform::{BackingMemory, Platform, SyncCell, PROT_READ, PROT_WRITE};
use super::tls_slot::NativeTls;
use crate::align_up;
use crate::spin::SpinLock;
use crate::{MEDIUM_PAGE_SIZE, SLICE_SIZE};
use core::ptr;
use core::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};
use windows_sys::Win32::Foundation::GetLastError;
use windows_sys::Win32::System::Memory::{
    VirtualAlloc, VirtualFree, VirtualProtect, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, MEM_RESET,
    PAGE_NOACCESS, PAGE_READWRITE,
};
use windows_sys::Win32::System::SystemInformation::{GetSystemInfo, GetTickCount64, SYSTEM_INFO};
use windows_sys::Win32::System::Threading::{ExitProcess, GetCurrentThreadId, SwitchToThread};

static OS_PAGE_SIZE: AtomicUsize = AtomicUsize::new(4096);
static GRANULE: AtomicUsize = AtomicUsize::new(65536);

#[inline]
fn page_size() -> usize {
    OS_PAGE_SIZE.load(Ordering::Acquire)
}

#[inline]
fn granule() -> usize {
    GRANULE.load(Ordering::Acquire)
}

unsafe fn virt_alloc(size: usize, commit: bool) -> *mut u8 {
    if size == 0 {
        return ptr::null_mut();
    }
    let ty = if commit {
        MEM_RESERVE | MEM_COMMIT
    } else {
        MEM_RESERVE
    };
    let p = VirtualAlloc(ptr::null(), size, ty, PAGE_READWRITE);
    if p.is_null() {
        let _ = GetLastError();
        ptr::null_mut()
    } else {
        crate::stats::mmap_map(size, commit);
        p.cast::<u8>()
    }
}

unsafe fn mmap_anon_prot(size: usize, prot: i32, extra_flags: i32) -> *mut u8 {
    let commit = extra_flags == 0 && (prot & (PROT_READ | PROT_WRITE)) != 0;
    virt_alloc(size, commit)
}

unsafe fn munmap_ex(p: *mut u8, size: usize, committed: bool) {
    if p.is_null() || size == 0 {
        return;
    }
    if recycle_slice(p, size) {
        return;
    }
    if in_segment(p) {
        return;
    }
    if let Some((base, total)) = take_overmap(p) {
        crate::stats::mmap_unmap(total, committed);
        let _ = VirtualFree(base.cast(), 0, MEM_RELEASE);
        return;
    }
    crate::stats::mmap_unmap(size, committed);
    // MEM_RELEASE requires dwSize 0 and the base of the allocation.
    let _ = VirtualFree(p.cast(), 0, MEM_RELEASE);
}

unsafe fn mmap_aligned_prot(size: usize, align: usize, prot: i32, extra_flags: i32) -> *mut u8 {
    if size == 0 || align == 0 || !align.is_power_of_two() {
        return ptr::null_mut();
    }
    let os = page_size();
    let size = align_up(size, os.max(granule()));
    let align = align.max(os);
    if extra_flags == 0 && prot == (PROT_READ | PROT_WRITE) {
        if let Some(p) = segment_try_alloc(size, align) {
            return p;
        }
    }
    // No partial free: if align <= allocation granularity, VirtualAlloc is enough.
    if align <= granule() {
        return virt_alloc(size, extra_flags == 0);
    }
    let total = size.saturating_add(align);
    let raw = virt_alloc(total, extra_flags == 0);
    if raw.is_null() {
        return ptr::null_mut();
    }
    let offset = align_up(raw.addr(), align) - raw.addr();
    let aligned = raw.add(offset);
    register_overmap(raw, aligned, total);
    aligned
}

struct Overmap {
    base: *mut u8,
    user: *mut u8,
    total: usize,
    next: *mut Overmap,
}

static OVERMAPS: AtomicPtr<Overmap> = AtomicPtr::new(ptr::null_mut());

unsafe fn register_overmap(base: *mut u8, user: *mut u8, total: usize) {
    let n = core::mem::size_of::<Overmap>();
    let slot = virt_alloc(align_up(n, page_size()), true);
    if slot.is_null() {
        return;
    }
    let o = slot.cast::<Overmap>();
    (*o).base = base;
    (*o).user = user;
    (*o).total = total;
    loop {
        let old = OVERMAPS.load(Ordering::Acquire);
        (*o).next = old;
        if OVERMAPS
            .compare_exchange_weak(old, o, Ordering::Release, Ordering::Relaxed)
            .is_ok()
        {
            return;
        }
    }
}

unsafe fn take_overmap(p: *mut u8) -> Option<(*mut u8, usize)> {
    let mut prev: *mut Overmap = ptr::null_mut();
    let mut cur = OVERMAPS.load(Ordering::Acquire);
    while !cur.is_null() {
        if (*cur).user == p || (*cur).base == p {
            let next = (*cur).next;
            if prev.is_null() {
                if OVERMAPS
                    .compare_exchange(cur, next, Ordering::AcqRel, Ordering::Acquire)
                    .is_err()
                {
                    prev = ptr::null_mut();
                    cur = OVERMAPS.load(Ordering::Acquire);
                    continue;
                }
            } else {
                (*prev).next = next;
            }
            let base = (*cur).base;
            let total = (*cur).total;
            let _ = VirtualFree(cur.cast(), 0, MEM_RELEASE);
            return Some((base, total));
        }
        prev = cur;
        cur = (*cur).next;
    }
    None
}

const SEGMENT_SIZE: usize = crate::LARGE_PAGE_SIZE;

#[repr(C)]
struct Seg {
    base: *mut u8,
    size: usize,
    bump: AtomicUsize,
    next: *mut Seg,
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
        let chunk = virt_alloc(4096, true);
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
    let raw = virt_alloc(SEGMENT_SIZE, true);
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
    if size > MEDIUM_PAGE_SIZE || align > SLICE_SIZE || size % SLICE_SIZE != 0 {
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
        let pos = (*s).bump.load(Ordering::Relaxed);
        let aligned = align_up(pos, align.max(SLICE_SIZE));
        let Some(new_pos) = aligned.checked_add(size) else {
            return None;
        };
        if new_pos > (*s).size {
            s = new_segment();
            if s.is_null() {
                return None;
            }
            continue;
        }
        if (*s)
            .bump
            .compare_exchange_weak(pos, new_pos, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
        {
            return Some((*s).base.add(aligned));
        }
    }
}

/// Windows [`BackingMemory`] implementation.
pub struct WindowsMemory;

unsafe impl BackingMemory for WindowsMemory {
    const MIN_PAGE_SIZE: usize = 4096;
    const DEFAULT_VA_BITS: usize = 47;
    const MAP_NORESERVE_FLAG: i32 = 0;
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
        mmap_anon_prot(size, PROT_READ | PROT_WRITE, 0)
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
    unsafe fn protect(p: *mut u8, size: usize) -> bool {
        if p.is_null() || size == 0 {
            return true;
        }
        let mut old = 0u32;
        VirtualProtect(p.cast(), size, PAGE_NOACCESS, &raw mut old) != 0
    }

    #[inline]
    unsafe fn unprotect(p: *mut u8, size: usize) -> bool {
        if p.is_null() || size == 0 {
            return true;
        }
        let mut old = 0u32;
        VirtualProtect(p.cast(), size, PAGE_READWRITE, &raw mut old) != 0
    }

    #[inline]
    unsafe fn commit(p: *mut u8, size: usize) -> bool {
        if p.is_null() || size == 0 {
            return true;
        }
        !VirtualAlloc(p.cast(), size, MEM_COMMIT, PAGE_READWRITE).is_null()
    }

    /// Decommit would require recommit; leave pages committed and reset instead.
    #[inline]
    unsafe fn decommit(p: *mut u8, size: usize) {
        Self::reset(p, size);
    }

    /// C `_mi_prim_reset` on Windows: `VirtualAlloc(MEM_RESET)` keeps the commit.
    #[inline]
    unsafe fn reset(p: *mut u8, size: usize) {
        if p.is_null() || size == 0 {
            return;
        }
        let _ = VirtualAlloc(p.cast(), size, MEM_RESET, PAGE_READWRITE);
    }
}

/// Windows [`Platform`] implementation.
pub struct WindowsPlatform;

unsafe impl Platform for WindowsPlatform {
    type Memory = WindowsMemory;
    type Tls = NativeTls;

    const HAS_THREADS: bool = true;
    const HAS_FORK: bool = false;
    const HAS_ENV: bool = true;
    const DEFAULT_ALLOW_THP: i64 = 0;

    fn init() {
        unsafe {
            let mut info: SYSTEM_INFO = core::mem::zeroed();
            GetSystemInfo(&raw mut info);
            if info.dwPageSize > 0 {
                OS_PAGE_SIZE.store(info.dwPageSize as usize, Ordering::Release);
            }
            if info.dwAllocationGranularity > 0 {
                GRANULE.store(info.dwAllocationGranularity as usize, Ordering::Release);
            }
        }
        mix_rng(
            (Self::thread_id() as u64)
                .wrapping_mul(0xA076_1D64_78BD_642F)
                .wrapping_add(page_size() as u64),
        );
    }

    #[inline]
    fn thread_id() -> u32 {
        unsafe { GetCurrentThreadId() }
    }

    #[inline]
    fn yield_now() {
        unsafe {
            SwitchToThread();
        }
    }

    #[inline]
    fn abort() -> ! {
        unsafe {
            ExitProcess(1);
        }
    }

    #[inline]
    fn now_ms() -> u64 {
        unsafe { GetTickCount64().saturating_add(1) }
    }

    fn set_errno(err: i32) {
        // CRT errno; rustc links ucrt on this target.
        unsafe extern "C" {
            fn _errno() -> *mut i32;
        }
        unsafe {
            *_errno() = err;
        }
    }

    unsafe fn with_env(key_nul: &[u8], f: impl FnOnce(&[u8])) {
        unsafe extern "C" {
            fn getenv(name: *const core::ffi::c_char) -> *const core::ffi::c_char;
            fn strlen(s: *const core::ffi::c_char) -> usize;
        }
        let v = getenv(key_nul.as_ptr().cast::<core::ffi::c_char>());
        if v.is_null() {
            return;
        }
        f(core::slice::from_raw_parts(v.cast::<u8>(), strlen(v)));
    }

    #[inline]
    fn fork_lock() {
        SEG_LOCK.lock_raw();
    }

    #[inline]
    unsafe fn force_unlock() {
        SEG_LOCK.force_unlock();
    }
}
