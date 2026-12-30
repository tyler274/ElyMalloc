//! Per-thread heap (`mi_theap_t`) and first-class heap (`mi_heap_t`).
//!
//! A **theap** owns pages and is the only context that may allocate. It is
//! bound to one thread (pthread TLS). A **heap** is the user-facing object
//! (`mi_heap_new`); its inner theap is created lazily per thread.
//!
//! Fast path: `current[bin]` is the page to pop. If empty, walk `lists[bin]`
//! then allocate a new page. Huge/singleton pages hang off `huge`.
//!
//! On thread exit, empty pages are unmapped and in-use pages are *abandoned*
//! (heap pointer cleared, pushed onto a process-wide list) so a later `free`
//! from any thread still finds them via the page map.

use crate::arena::{self, Arena};
use crate::bin::{self, BIN_COUNT};
use crate::page::{self, Page};
use crate::spin::SpinLock;
use crate::stats::AllocStats;
use crate::{align_up, os, LARGE_MAX_OBJ_SIZE, SLICE_SIZE};
use core::ptr;
use core::sync::atomic::{AtomicPtr, AtomicU32, AtomicU64, Ordering};

/// Thread-local heap (C `mi_theap_t`). Allocate/realloc only from this thread;
/// `free` of its blocks is allowed from any thread.
#[repr(C, align(64))]
pub struct ThreadHeap {
    pub tid: u32,
    /// Fast-path page per size class (C `pages_free_direct` / current queue head).
    pub current: [*mut Page; BIN_COUNT],
    /// All owned pages of that class (C `pages[bin]` queue).
    pub lists: [*mut Page; BIN_COUNT],
    /// Singleton / huge pages (`capacity == 1`).
    pub huge: *mut Page,
    pub next_meta: *mut ThreadHeap,
    /// Exclusive arena, or null to `mmap` each page.
    pub arena: *mut Arena,
    /// First-class heap this theap belongs to (may be the implicit main heap).
    pub owner: *mut Heap,
    /// Monotonic count used as the deferred-free heartbeat (C `heartbeat`).
    pub heartbeat: AtomicU64,
    /// Calls to the generic path; every 1000, run the deferred-free hook.
    pub generic_count: AtomicU32,
    pub subproc: *mut crate::subproc::Subproc,
    pub stats: AllocStats,
    pub guarded: crate::secure::GuardedSampler,
    pub in_threadpool: bool,
    pub profile_sample_rate: usize,
    pub profile_countdown: usize,
    pub sample_requested: u64,
}

/// Alias matching C `mi_theap_t`.
pub type Theap = ThreadHeap;

pub const HEAP_MAGIC: u32 = 0x4D494850; // 'MIHP'

/// First-class heap (C `mi_heap_t`). The default process heap is [`heap_main`].
#[repr(C, align(64))]
pub struct Heap {
    pub magic: u32,
    pub is_main: bool,
    inner: *mut ThreadHeap,
    arena: *mut Arena,
    lock: SpinLock,
    next_free: *mut Heap,
    next_all: *mut Heap,
    pub(crate) subproc: *mut crate::subproc::Subproc,
    numa_node: i32,
    pub(crate) stats: AllocStats,
    pub(crate) profiler: AtomicPtr<crate::profile::Profiler>,
    pub(crate) debug_fill_preserve: usize,
    released_tids: [u32; 32],
    released_len: usize,
}

static DONE_LOCK: SpinLock = SpinLock::new();
static DONE_THEAP: AtomicPtr<ThreadHeap> = AtomicPtr::new(ptr::null_mut());

#[inline]
unsafe fn sync_page_preserve(h: *mut ThreadHeap, page: *mut Page) {
    if !h.is_null() && !page.is_null() {
        let owner = (*h).owner;
        if !owner.is_null() && (*owner).magic == HEAP_MAGIC {
            (*page).debug_fill_preserve =
                (*owner).debug_fill_preserve.min(u32::MAX as usize) as u32;
        }
    }
}

unsafe fn done_theap() -> *mut ThreadHeap {
    let cur = DONE_THEAP.load(Ordering::Acquire);
    if !cur.is_null() {
        return cur;
    }
    let h = create();
    if !h.is_null() {
        DONE_THEAP.store(h, Ordering::Release);
    }
    h
}

pub unsafe fn done_malloc(size: usize) -> *mut u8 {
    let _g = DONE_LOCK.lock();
    let th = done_theap();
    if th.is_null() {
        os::enomem();
        return ptr::null_mut();
    }
    theap_malloc(th, size)
}

pub unsafe fn done_malloc_aligned(size: usize, align: usize) -> *mut u8 {
    let _g = DONE_LOCK.lock();
    let th = done_theap();
    if th.is_null() {
        os::enomem();
        return ptr::null_mut();
    }
    theap_malloc_aligned(th, size, align)
}

pub unsafe fn done_malloc_aligned_at(size: usize, align: usize, offset: usize) -> *mut u8 {
    let _g = DONE_LOCK.lock();
    let th = done_theap();
    if th.is_null() {
        os::enomem();
        return ptr::null_mut();
    }
    theap_malloc_aligned_at(th, size, align, offset)
}

static mut HEAP_BUMP: *mut u8 = ptr::null_mut();
static mut HEAP_END: *mut u8 = ptr::null_mut();
static mut HEAP_FREE: *mut Heap = ptr::null_mut();

static META_LOCK: SpinLock = SpinLock::new();
static mut META_BUMP: *mut u8 = ptr::null_mut();
static mut META_END: *mut u8 = ptr::null_mut();
static mut META_FREE: *mut ThreadHeap = ptr::null_mut();

unsafe fn register_heap(h: *mut Heap) {
    if h.is_null() {
        return;
    }
    loop {
        let old = ALL_HEAPS.load(Ordering::Acquire);
        (*h).next_all = old;
        if ALL_HEAPS
            .compare_exchange_weak(old, h, Ordering::Release, Ordering::Relaxed)
            .is_ok()
        {
            break;
        }
    }
}

unsafe fn unregister_heap(h: *mut Heap) {
    if h.is_null() {
        return;
    }
    let _g = META_LOCK.lock();
    let mut prev: *mut Heap = ptr::null_mut();
    let mut cur = ALL_HEAPS.load(Ordering::Acquire);
    while !cur.is_null() {
        let next = (*cur).next_all;
        if cur == h {
            if prev.is_null() {
                ALL_HEAPS.store(next, Ordering::Release);
            } else {
                (*prev).next_all = next;
            }
            (*h).next_all = ptr::null_mut();
            return;
        }
        prev = cur;
        cur = next;
    }
}

/// Walk heaps in `subproc` (null = all). Visitor returning false stops the walk.
pub unsafe fn visit_all_heaps(
    subproc: *mut crate::subproc::Subproc,
    visitor: crate::subproc::HeapVisitFun,
    arg: *mut core::ffi::c_void,
) -> bool {
    let mut cur = ALL_HEAPS.load(Ordering::Acquire);
    while !cur.is_null() {
        let next = (*cur).next_all;
        if heap_is_ok(cur) && (subproc.is_null() || (*cur).subproc == subproc) && !visitor(cur, arg)
        {
            return false;
        }
        cur = next;
    }
    true
}

static ABANDONED: AtomicPtr<AtomicPtr<Page>> = AtomicPtr::new(ptr::null_mut());
static MAIN_HEAP: AtomicPtr<Heap> = AtomicPtr::new(ptr::null_mut());
static ALL_HEAPS: AtomicPtr<Heap> = AtomicPtr::new(ptr::null_mut());

fn abandoned_table() -> *mut AtomicPtr<Page> {
    let p = ABANDONED.load(Ordering::Acquire);
    if !p.is_null() {
        return p;
    }
    let bytes = BIN_COUNT * core::mem::size_of::<*mut Page>();
    let Some(map) = os::Mapping::anon(bytes) else {
        os::abort();
    };
    let raw = map.as_ptr();
    match ABANDONED.compare_exchange(
        ptr::null_mut(),
        raw as *mut AtomicPtr<Page>,
        Ordering::Release,
        Ordering::Acquire,
    ) {
        Ok(_) => {
            let _ = map.leak();
            raw as *mut AtomicPtr<Page>
        }
        Err(cur) => cur,
    }
}

#[inline]
fn abandoned(bin: usize) -> &'static AtomicPtr<Page> {
    unsafe { &*abandoned_table().add(bin) }
}

const META_CHUNK: usize = 64 * 1024;

unsafe fn meta_alloc() -> *mut ThreadHeap {
    let _g = META_LOCK.lock();
    if !META_FREE.is_null() {
        let h = META_FREE;
        META_FREE = (*h).next_meta;
        ptr::write_bytes(h as *mut u8, 0, core::mem::size_of::<ThreadHeap>());
        return h;
    }
    let need = core::mem::size_of::<ThreadHeap>();
    if META_BUMP.is_null() || META_BUMP.add(need) > META_END {
        let chunk = os::Mapping::anon(META_CHUNK)
            .map(|m| m.leak())
            .unwrap_or(ptr::null_mut());
        if chunk.is_null() {
            return ptr::null_mut();
        }
        META_BUMP = chunk;
        META_END = chunk.add(META_CHUNK);
    }
    let h = META_BUMP as *mut ThreadHeap;
    META_BUMP = META_BUMP.add(need);
    ptr::write_bytes(h as *mut u8, 0, need);
    h
}

unsafe fn meta_free(h: *mut ThreadHeap) {
    if h.is_null() {
        return;
    }
    let _g = META_LOCK.lock();
    (*h).next_meta = META_FREE;
    META_FREE = h;
}

unsafe fn alloc_heap_obj() -> *mut Heap {
    let _g = META_LOCK.lock();
    if !HEAP_FREE.is_null() {
        let h = HEAP_FREE;
        HEAP_FREE = (*h).next_free;
        ptr::write_bytes(h as *mut u8, 0, core::mem::size_of::<Heap>());
        return h;
    }
    let need = core::mem::size_of::<Heap>();
    if HEAP_BUMP.is_null() || HEAP_BUMP.add(need) > HEAP_END {
        let chunk = os::Mapping::anon(META_CHUNK)
            .map(|m| m.leak())
            .unwrap_or(ptr::null_mut());
        if chunk.is_null() {
            return ptr::null_mut();
        }
        HEAP_BUMP = chunk;
        HEAP_END = chunk.add(META_CHUNK);
    }
    let h = HEAP_BUMP as *mut Heap;
    HEAP_BUMP = HEAP_BUMP.add(need);
    ptr::write_bytes(h as *mut u8, 0, need);
    h
}

unsafe fn free_heap_obj(h: *mut Heap) {
    if h.is_null() {
        return;
    }
    let _g = META_LOCK.lock();
    (*h).magic = 0;
    (*h).next_free = HEAP_FREE;
    HEAP_FREE = h;
}

fn list_push(head: &mut *mut Page, page: *mut Page) {
    unsafe {
        (*page).prev = ptr::null_mut();
        (*page).next = *head;
        if !(*head).is_null() {
            (**head).prev = page;
        }
        *head = page;
    }
}

fn list_remove(head: &mut *mut Page, page: *mut Page) {
    unsafe {
        let prev = (*page).prev;
        let next = (*page).next;
        if !prev.is_null() {
            (*prev).next = next;
        } else if *head == page {
            *head = next;
        }
        if !next.is_null() {
            (*next).prev = prev;
        }
        (*page).next = ptr::null_mut();
        (*page).prev = ptr::null_mut();
    }
}

unsafe fn reclaim_abandoned(h: *mut ThreadHeap, bin: usize) -> *mut Page {
    // C skips arbitrary reclaim when the thread is in a pool (blocked
    // workers should not absorb abandoned pages from other tasks), and an
    // arena-exclusive heap must never absorb non-arena abandoned pages.
    if (*h).in_threadpool || !(*h).arena.is_null() {
        return ptr::null_mut();
    }
    // A full abandoned page (live objects, empty `local_free`) must still be
    // bound to this heap so later `free`s work. It must not be treated as a
    // fresh page: `malloc_bin` used to `ENOMEM` on `pop_local` null (NixOS
    // checkPhase / Jackett thread-pool churn).
    for _ in 0..64 {
        let taken = take_one_abandoned(h, bin);
        if taken.is_null() {
            return ptr::null_mut();
        }
        if !(*taken).local_free.is_null() {
            return taken;
        }
    }
    ptr::null_mut()
}

unsafe fn take_one_abandoned(h: *mut ThreadHeap, bin: usize) -> *mut Page {
    let page = abandoned(bin).swap(ptr::null_mut(), Ordering::AcqRel);
    if page.is_null() {
        return ptr::null_mut();
    }
    let want = (*h).subproc;
    let mut cur = page;
    let mut taken: *mut Page = ptr::null_mut();
    let mut rest_head: *mut Page = ptr::null_mut();
    let mut rest_tail: *mut Page = ptr::null_mut();
    while !cur.is_null() {
        let next = (*cur).next;
        (*cur).next = ptr::null_mut();
        (*cur).prev = ptr::null_mut();
        if taken.is_null() && (*cur).subproc == want {
            taken = cur;
        } else if rest_head.is_null() {
            rest_head = cur;
            rest_tail = cur;
        } else {
            (*rest_tail).next = cur;
            rest_tail = cur;
        }
        cur = next;
    }
    if !rest_head.is_null() {
        loop {
            let old = abandoned(bin).load(Ordering::Relaxed);
            (*rest_tail).next = old;
            if abandoned(bin)
                .compare_exchange_weak(old, rest_head, Ordering::Release, Ordering::Relaxed)
                .is_ok()
            {
                break;
            }
        }
    }
    if taken.is_null() {
        return ptr::null_mut();
    }
    (*taken).heap.store(h, Ordering::Release);
    (*taken).set_abandoned(false);
    page::collect(taken);
    list_push(&mut (*h).lists[bin], taken);
    taken
}

unsafe fn new_page(h: *mut ThreadHeap, bin: usize, block_size: usize) -> *mut Page {
    let reclaimed = reclaim_abandoned(h, bin);
    if !reclaimed.is_null() {
        return reclaimed;
    }
    let map_size = bin::page_size_for_block(block_size);
    let page = page::create(block_size, map_size, (*h).arena);
    if page.is_null() {
        return ptr::null_mut();
    }
    (*page).heap.store(h, Ordering::Release);
    (*page).subproc = (*h).subproc;
    sync_page_preserve(h, page);
    (*h).stats.add_page();
    list_push(&mut (*h).lists[bin], page);
    page
}

unsafe fn maybe_deferred_free(h: *mut ThreadHeap) {
    let c = (*h).generic_count.fetch_add(1, Ordering::Relaxed) + 1;
    if c >= 1000 {
        (*h).generic_count.store(0, Ordering::Relaxed);
        let hb = (*h).heartbeat.fetch_add(1, Ordering::Relaxed) + 1;
        crate::hooks::deferred_free(false, hb);
    }
}

/// Allocate from the current page of `bin`, then other owned pages, then a new page.
#[inline]
pub(crate) unsafe fn malloc_bin_page(h: *mut ThreadHeap, bin: usize) -> (*mut u8, *mut Page) {
    let block_size = bin::bin_size(bin);
    let arena = (*h).arena;
    if !arena.is_null() && arena::is_valid(arena) && !(*arena).quota.try_charge(block_size) {
        os::enomem();
        return (ptr::null_mut(), ptr::null_mut());
    }
    let mut page = (*h).current[bin];
    if !page.is_null() {
        sync_page_preserve(h, page);
        let p = page::pop_or_collect(page);
        if !p.is_null() {
            crate::stats::malloc_add(block_size);
            (*h).stats.add_malloc(block_size);
            return (p, page);
        }
    }
    maybe_deferred_free(h);
    // Collect `thread_free` on every owned page. Stopping after 8 left
    // cross-thread frees stranded (.NET / KWin) so we kept mmap'ing until
    // `nothrow new` returned null (NixOS gen 51 KWin LLVM OOM, Jackett exit 1).
    page = (*h).lists[bin];
    let mut n = 0u32;
    while !page.is_null() {
        sync_page_preserve(h, page);
        let p = page::pop_or_collect(page);
        if !p.is_null() {
            (*h).current[bin] = page;
            crate::stats::malloc_add(block_size);
            (*h).stats.add_malloc(block_size);
            return (p, page);
        }
        page = (*page).next;
        n = n.wrapping_add(1);
        if n > 1_000_000 {
            break;
        }
    }
    if !arena.is_null() && arena::is_valid(arena) && (*arena).quota.is_no_grow() {
        (*arena).quota.rollback_charge(block_size, true);
        os::enomem();
        return (ptr::null_mut(), ptr::null_mut());
    }
    page = new_page(h, bin, block_size);
    if page.is_null() {
        if !arena.is_null() && arena::is_valid(arena) {
            (*arena).quota.rollback_charge(block_size, true);
        }
        os::enomem();
        return (ptr::null_mut(), ptr::null_mut());
    }
    sync_page_preserve(h, page);
    (*h).current[bin] = page;
    let p = page::pop_local(page);
    if p.is_null() {
        // Reclaim bound a full page; `new_page` should have created a fresh
        // one, but if `pop_local` is still empty, map another.
        let fresh = {
            let map_size = bin::page_size_for_block(block_size);
            page::create(block_size, map_size, (*h).arena)
        };
        if fresh.is_null() {
            if !arena.is_null() && arena::is_valid(arena) {
                (*arena).quota.rollback_charge(block_size, true);
            }
            os::enomem();
            return (ptr::null_mut(), ptr::null_mut());
        }
        (*fresh).heap.store(h, Ordering::Release);
        (*fresh).subproc = (*h).subproc;
        sync_page_preserve(h, fresh);
        (*h).stats.add_page();
        list_push(&mut (*h).lists[bin], fresh);
        (*h).current[bin] = fresh;
        let p = page::pop_local(fresh);
        if p.is_null() {
            if !arena.is_null() && arena::is_valid(arena) {
                (*arena).quota.rollback_charge(block_size, true);
            }
            os::enomem();
            return (ptr::null_mut(), ptr::null_mut());
        }
        crate::stats::malloc_add(block_size);
        (*h).stats.add_malloc(block_size);
        return (p, fresh);
    }
    crate::stats::malloc_add(block_size);
    (*h).stats.add_malloc(block_size);
    (p, page)
}

/// Singleton page for objects above [`crate::LARGE_MAX_OBJ_SIZE`] or large alignment.
pub unsafe fn malloc_huge(h: *mut ThreadHeap, size: usize, align: usize) -> *mut u8 {
    malloc_huge_at(h, size, align, 0)
}

pub unsafe fn malloc_huge_at(
    h: *mut ThreadHeap,
    size: usize,
    align: usize,
    offset: usize,
) -> *mut u8 {
    let _irq = crate::spin::IrqGuard::new();
    let arena = (*h).arena;
    if !arena.is_null() && arena::is_valid(arena) {
        if (*arena).quota.is_no_grow() {
            (*arena).quota.record_rejection();
            os::enomem();
            return ptr::null_mut();
        }
        let max = (*arena).quota.max_bytes();
        let live = (*arena).quota.stats().live_bytes;
        if size > max || live.saturating_add(size) > max {
            (*arena).quota.record_rejection();
            os::enomem();
            return ptr::null_mut();
        }
    }
    let page = page::create_huge(size, align, offset, arena);
    if page.is_null() {
        if !arena.is_null() && arena::is_valid(arena) {
            (*arena).quota.record_rejection();
        }
        os::enomem();
        return ptr::null_mut();
    }
    let charge = page::stat_size(page);
    if !arena.is_null() && arena::is_valid(arena) && !(*arena).quota.try_charge(charge) {
        page::destroy(page);
        os::enomem();
        return ptr::null_mut();
    }
    (*page).heap.store(h, Ordering::Release);
    (*page).subproc = (*h).subproc;
    sync_page_preserve(h, page);
    (*h).stats.add_page();
    list_push(&mut (*h).huge, page);
    let p = page::pop_local(page);
    if p.is_null() {
        if !arena.is_null() && arena::is_valid(arena) {
            (*arena).quota.rollback_charge(charge, false);
        }
        list_remove(&mut (*h).huge, page);
        page::destroy(page);
        os::enomem();
        return ptr::null_mut();
    }
    crate::stats::malloc_add(charge);
    (*h).stats.add_malloc(charge);
    p
}

pub unsafe fn unlink_huge(h: *mut ThreadHeap, page: *mut Page) {
    if h.is_null() || page.is_null() {
        return;
    }
    let _irq = crate::spin::IrqGuard::new();
    list_remove(&mut (*h).huge, page);
}

#[inline]
unsafe fn should_guard(h: *mut ThreadHeap, size: usize) -> bool {
    let Some(th) = h.as_mut() else {
        return false;
    };
    th.guarded.should_guard(size)
}

unsafe fn malloc_guarded(h: *mut ThreadHeap, size: usize, align: usize) -> *mut u8 {
    let arena = (*h).arena;
    if !arena.is_null() && arena::is_valid(arena) && (*arena).quota.is_no_grow() {
        (*arena).quota.record_rejection();
        os::enomem();
        return ptr::null_mut();
    }
    let os = os::page_size();
    let align = if align == 0 { 16 } else { align };
    let obj = align_up(page::request_size(size), 16.max(align).min(os));
    let payload =
        align_up(obj.saturating_add(core::mem::size_of::<page::Block>()), os).saturating_add(os);
    let page = page::create_huge(payload, os, 0, arena);
    if page.is_null() {
        os::enomem();
        return ptr::null_mut();
    }
    let charge = (*page).block_size.saturating_sub(os);
    if !arena.is_null() && arena::is_valid(arena) && !(*arena).quota.try_charge(charge) {
        page::destroy(page);
        os::enomem();
        return ptr::null_mut();
    }
    (*page).heap.store(h, Ordering::Release);
    (*page).subproc = (*h).subproc;
    sync_page_preserve(h, page);
    (*h).stats.add_page();
    list_push(&mut (*h).huge, page);
    let raw = page::pop_local(page);
    if raw.is_null() {
        if !arena.is_null() && arena::is_valid(arena) {
            (*arena).quota.rollback_charge(charge, false);
        }
        list_remove(&mut (*h).huge, page);
        page::destroy(page);
        os::enomem();
        return ptr::null_mut();
    }
    let p = page::arm_guarded(page, obj);
    if p.is_null() {
        if !arena.is_null() && arena::is_valid(arena) {
            (*arena).quota.rollback_charge(charge, false);
        }
        list_remove(&mut (*h).huge, page);
        page::destroy(page);
        os::enomem();
        return ptr::null_mut();
    }
    crate::stats::malloc_add((*page).block_size);
    (*h).stats.add_malloc((*page).block_size);
    crate::stats::malloc_guarded_add();
    crate::profile::on_malloc(h, p, size);
    p
}

pub unsafe fn theap_guarded_set_sample_rate(th: *mut ThreadHeap, sample_rate: usize, seed: usize) {
    let Some(t) = th.as_mut() else {
        return;
    };
    let effective_seed = if seed == 0 {
        t.heartbeat.load(Ordering::Relaxed) as usize ^ t.tid as usize ^ (th as usize)
    } else {
        seed
    };
    t.guarded.set_sample_rate(sample_rate, effective_seed);
}

pub unsafe fn theap_guarded_set_size_bound(th: *mut ThreadHeap, min: usize, max: usize) {
    if let Some(t) = th.as_mut() {
        t.guarded.set_size_bound(min, max);
    }
}

/// Create the thread's default theap (called from TLS on first malloc).
pub unsafe fn create() -> *mut ThreadHeap {
    let h = meta_alloc();
    if h.is_null() {
        return ptr::null_mut();
    }
    (*h).init_fields(os::gettid(), crate::subproc::current_ptr(), heap_main());
    h
}

/// `mi_heap_new`: a heap whose theap is created on first use.
pub unsafe fn heap_new() -> *mut Heap {
    crate::init();
    let inner = create();
    if inner.is_null() {
        return ptr::null_mut();
    }
    let h = alloc_heap_obj();
    if h.is_null() {
        meta_free(inner);
        return ptr::null_mut();
    }
    let subproc = crate::subproc::current_ptr();
    (*h).init_fields(false, inner, ptr::null_mut(), subproc);
    (*inner).owner = h;
    (*inner).subproc = subproc;
    crate::profile::inherit_from_subproc(h);
    crate::stats::heap_add();
    register_heap(h);
    h
}

/// `mi_heap_new_in_arena`: pages come from `arena` instead of `mmap`.
pub unsafe fn heap_new_in_arena(arena: *mut Arena) -> *mut Heap {
    if !arena::is_valid(arena) {
        os::einval();
        return ptr::null_mut();
    }
    let h = heap_new();
    if h.is_null() {
        return ptr::null_mut();
    }
    let arena_subproc = (*arena).subproc;
    (*h).bind_arena(arena, arena_subproc);
    (*(*h).inner).bind_arena(arena, arena_subproc);
    h
}

/// Process default heap (`mi_heap_main`). Created once, never deleted.
pub unsafe fn heap_main() -> *mut Heap {
    crate::init();
    let existing = MAIN_HEAP.load(Ordering::Acquire);
    if !existing.is_null() {
        return existing;
    }
    let h = alloc_heap_obj();
    if h.is_null() {
        return ptr::null_mut();
    }
    (*h).init_fields(
        true,
        ptr::null_mut(),
        ptr::null_mut(),
        crate::subproc::main().ptr,
    );
    match MAIN_HEAP.compare_exchange(ptr::null_mut(), h, Ordering::Release, Ordering::Acquire) {
        Ok(_) => {
            register_heap(h);
            h
        }
        Err(cur) => {
            free_heap_obj(h);
            cur
        }
    }
}

#[inline]
/// True if `h` is a live heap (magic + inner theap).
pub unsafe fn heap_is_ok(h: *const Heap) -> bool {
    !h.is_null() && (*h).magic == HEAP_MAGIC
}

#[inline]
/// Inner theap without creating one (`NULL` if this thread has not used `h`).
pub unsafe fn heap_inner(h: *mut Heap) -> *mut ThreadHeap {
    if !heap_is_ok(h) {
        return ptr::null_mut();
    }
    if (*h).is_main || (*h).inner.is_null() {
        return crate::tls::thread_heap();
    }
    (*h).inner
}

/// Theap of `h` on this thread, creating one if needed (`mi_heap_get_default` path).
pub unsafe fn heap_theap(h: *mut Heap) -> *mut Theap {
    if h.is_null() {
        return crate::tls::thread_heap();
    }
    heap_inner(h)
}

/// Heap that owns `p`, via the page map (`mi_heap_of`).
pub unsafe fn heap_of(p: *const u8) -> *mut Heap {
    crate::init();
    if p.is_null() {
        return ptr::null_mut();
    }
    let page = crate::page_map::get(p);
    if page.is_null() || (*page).magic != page::PAGE_MAGIC {
        return ptr::null_mut();
    }
    let th = (*page).heap.load(Ordering::Acquire);
    if th.is_null() {
        return heap_main();
    }
    let owner = (*th).owner;
    if owner.is_null() || (*owner).magic != HEAP_MAGIC {
        return heap_main();
    }
    owner
}

/// `mi_heap_contains_block`: `p` is in a page whose owner is `h`.
pub unsafe fn heap_contains(h: *const Heap, p: *const u8) -> bool {
    if p.is_null() || !heap_is_ok(h) {
        return false;
    }
    core::ptr::eq(heap_of(p), h)
}

/// `mi_is_in_heap_region`: page map has a live page for `p`.
pub unsafe fn any_heap_contains(p: *const u8) -> bool {
    !heap_of(p).is_null()
}

unsafe fn destroy_thread_heap_pages(th: *mut ThreadHeap) {
    if th.is_null() {
        return;
    }
    for bin in 0..BIN_COUNT {
        let mut page = (*th).lists[bin];
        (*th).lists[bin] = ptr::null_mut();
        (*th).current[bin] = ptr::null_mut();
        while !page.is_null() {
            let next = (*page).next;
            page::destroy(page);
            page = next;
        }
    }
    let mut page = (*th).huge;
    (*th).huge = ptr::null_mut();
    while !page.is_null() {
        let next = (*page).next;
        page::destroy(page);
        page = next;
    }
}

unsafe fn migrate_thread_heap(src: *mut ThreadHeap, dst: *mut ThreadHeap) {
    if src.is_null() || dst.is_null() {
        return;
    }
    for bin in 0..BIN_COUNT {
        let mut page = (*src).lists[bin];
        (*src).lists[bin] = ptr::null_mut();
        (*src).current[bin] = ptr::null_mut();
        while !page.is_null() {
            let next = (*page).next;
            (*page).next = ptr::null_mut();
            (*page).prev = ptr::null_mut();
            (*page).heap.store(dst, Ordering::Release);
            list_push(&mut (*dst).lists[bin], page);
            page = next;
        }
    }
    let mut page = (*src).huge;
    (*src).huge = ptr::null_mut();
    while !page.is_null() {
        let next = (*page).next;
        (*page).next = ptr::null_mut();
        (*page).prev = ptr::null_mut();
        (*page).heap.store(dst, Ordering::Release);
        list_push(&mut (*dst).huge, page);
        page = next;
    }
    (*dst).stats.merge_from(&(*src).stats);
}

/// `mi_heap_delete`: migrate pages to the main heap, then free the heap object.
pub unsafe fn heap_delete(h: *mut Heap) {
    if !heap_is_ok(h) {
        return;
    }
    if (*h).is_main {
        return;
    }
    let dest = crate::tls::thread_heap();
    let _g = (*h).lock.lock();
    if !dest.is_null() && !(*h).inner.is_null() {
        migrate_thread_heap((*h).inner, dest);
    }
    meta_free((*h).inner);
    (*h).inner = ptr::null_mut();
    drop(_g);
    crate::stats::heap_sub();
    unregister_heap(h);
    free_heap_obj(h);
}

/// Tear down every page in `h`, reset its exclusive arena bump cursor to `0`,
/// and clear `ArenaQuota::live_bytes` without freeing the `Heap` or `Arena`
/// handles (RT-M6.4 warm/cold `RestartPartition`).
///
/// # Safety
/// Every prior allocation from `h` must be abandoned/dead and never accessed
/// afterwards. Stale `free` calls become harmless no-ops because all `page_map`
/// entries are cleared during page teardown.
pub unsafe fn heap_reset_in_place(h: *mut Heap) {
    if !heap_is_ok(h) || (*h).is_main {
        return;
    }
    let _g = (*h).lock.lock();
    let th = (*h).inner;
    if !th.is_null() {
        destroy_thread_heap_pages(th);
        let arena = (*th).arena;
        if !arena.is_null() && arena::is_valid(arena) {
            (*arena).quota.reset_live_bytes();
            if (*arena).exclusive {
                arena::reset_bump(arena);
            }
        }
    }
}

/// `mi_heap_destroy`: unmap all pages (leaks user pointers), then free the heap.
pub unsafe fn heap_destroy(h: *mut Heap) {
    if !heap_is_ok(h) {
        return;
    }
    if (*h).is_main {
        return;
    }
    let _g = (*h).lock.lock();
    destroy_thread_heap_pages((*h).inner);
    meta_free((*h).inner);
    (*h).inner = ptr::null_mut();
    drop(_g);
    crate::stats::heap_sub();
    unregister_heap(h);
    free_heap_obj(h);
}

unsafe fn finish_user(th: *mut ThreadHeap, p: *mut u8, size: usize) -> *mut u8 {
    let p = page::finish_alloc(p, page::request_size(size));
    crate::profile::on_malloc(th, p, size);
    p
}

#[inline]
unsafe fn finish_user_on_page(
    th: *mut ThreadHeap,
    page: *mut Page,
    p: *mut u8,
    size: usize,
) -> *mut u8 {
    if !p.is_null() {
        page::write_padding_on_page(page, p, page::request_size(size));
    }
    crate::profile::on_malloc(th, p, size);
    p
}

/// Allocate `size` bytes from `th` (C `_mi_theap_malloc`).
pub unsafe fn theap_malloc(th: *mut ThreadHeap, size: usize) -> *mut u8 {
    let _irq = crate::spin::IrqGuard::new();
    if th.is_null() {
        os::enomem();
        return ptr::null_mut();
    }
    if !crate::layout::max_alloc_ok(size) {
        os::enomem();
        return ptr::null_mut();
    }
    if should_guard(th, size) {
        let p = malloc_guarded(th, size, 16);
        if !p.is_null() {
            return p;
        }
    }
    let need = page::padded_need(size);
    let bin = bin::bin_for_size(need);
    if bin >= crate::BIN_HUGE {
        let p = malloc_huge(th, need.max(1), 16);
        finish_user(th, p, size)
    } else {
        let (p, pg) = malloc_bin_page(th, bin);
        finish_user_on_page(th, pg, p, size)
    }
}

/// Aligned allocate. Size classes whose `block_size` is a multiple of `align`
/// are used when possible; otherwise a singleton page.
pub unsafe fn theap_malloc_aligned(th: *mut ThreadHeap, size: usize, align: usize) -> *mut u8 {
    let _irq = crate::spin::IrqGuard::new();
    if th.is_null() {
        os::enomem();
        return ptr::null_mut();
    }
    let align = if align == 0 { 16 } else { align };
    if !align.is_power_of_two() {
        os::einval();
        return ptr::null_mut();
    }
    if !crate::layout::max_alloc_ok(size) {
        os::enomem();
        return ptr::null_mut();
    }
    if align < SLICE_SIZE && should_guard(th, size) {
        let p = malloc_guarded(th, size, align);
        if !p.is_null() {
            return p;
        }
    }
    if align >= SLICE_SIZE {
        return finish_user(
            th,
            malloc_huge(th, page::padded_need(size).max(1), align),
            size,
        );
    }
    // Do not use `malloc(size)` for align<=16: 8- and 24-byte classes are not
    // 16-aligned, and size=0 must still honor the requested alignment.
    let mut need = page::padded_need(size).max(align);
    loop {
        let bin = bin::bin_for_size(need);
        if bin >= crate::BIN_HUGE {
            return finish_user(th, malloc_huge(th, need.max(1), align), size);
        }
        let bs = bin::bin_size(bin);
        if bs.is_multiple_of(align) {
            let (p, pg) = malloc_bin_page(th, bin);
            if p.is_null() || (p as usize).is_multiple_of(align) {
                return finish_user_on_page(th, pg, p, size);
            }
            crate::stats::malloc_sub((*pg).block_size);
            (*th).stats.sub_malloc((*pg).block_size);
            if !(*th).arena.is_null() && arena::is_valid((*th).arena) {
                (*(*th).arena)
                    .quota
                    .rollback_charge((*pg).block_size, false);
            }
            page::push_local(pg, p);
            return finish_user(
                th,
                malloc_huge(th, page::padded_need(size).max(1), align),
                size,
            );
        }
        need = bs.saturating_add(1);
        if need > LARGE_MAX_OBJ_SIZE {
            return finish_user(
                th,
                malloc_huge(th, page::padded_need(size).max(align).max(1), align),
                size,
            );
        }
    }
}

#[inline]
unsafe fn heap_is_released_for_me(h: *const Heap) -> bool {
    (*h).is_released_for_tid(os::thread_id())
}

/// `mi_thread_heap_release`: mark `h` released for the calling thread so future
/// allocations in `h` from this thread return NULL (blocks can still be freed).
pub unsafe fn thread_heap_release(h: *mut Heap) {
    if !heap_is_ok(h) || (*h).is_main {
        return;
    }
    let me = os::thread_id();
    let _g = (*h).lock.lock();
    (*h).mark_released_tid(me);
}

/// `mi_heap_set_debug_fill_preserve`: skip the first `preserve` bytes on debug fills.
pub unsafe fn heap_set_debug_fill_preserve(h: *mut Heap, preserve: usize) {
    crate::init();
    let h = if h.is_null() { heap_main() } else { h };
    if !heap_is_ok(h) {
        return;
    }
    if (*h).is_main {
        (*h).debug_fill_preserve = preserve;
        let th = crate::tls::default_theap();
        if !th.is_null() {
            set_theap_preserve(th, preserve);
        }
        return;
    }
    let _g = (*h).lock.lock();
    (*h).debug_fill_preserve = preserve;
    if !(*h).inner.is_null() {
        set_theap_preserve((*h).inner, preserve);
    }
}

unsafe fn set_theap_preserve(th: *mut ThreadHeap, preserve: usize) {
    let p = preserve.min(u32::MAX as usize) as u32;
    for bin in 0..BIN_COUNT {
        let mut page = (*th).lists[bin];
        while !page.is_null() {
            (*page).debug_fill_preserve = p;
            page = (*page).next;
        }
    }
    let mut page = (*th).huge;
    while !page.is_null() {
        (*page).debug_fill_preserve = p;
        page = (*page).next;
    }
}

/// `mi_theap_get_heap`.
pub unsafe fn theap_get_heap(th: *const ThreadHeap) -> *mut Heap {
    if th.is_null() {
        return ptr::null_mut();
    }
    let owner = (*th).owner;
    if owner.is_null() || (*owner).magic != HEAP_MAGIC {
        heap_main()
    } else {
        owner
    }
}

/// `mi_theap_quiescent_abandon`: abandon all pages of `th`, keeping `th` valid.
pub unsafe fn theap_quiescent_abandon(th: *mut ThreadHeap) {
    if th.is_null() {
        return;
    }
    let _irq = crate::spin::IrqGuard::new();
    abandon_pages_only(th);
}

/// `mi_theap_delete`: abandon pages and delete a non-main theap.
pub unsafe fn theap_delete(th: *mut ThreadHeap) {
    if th.is_null() {
        return;
    }
    let _irq = crate::spin::IrqGuard::new();
    if th == crate::tls::default_theap() {
        let _ = crate::tls::set_default_theap(ptr::null_mut());
    }
    let owner = (*th).owner;
    if !owner.is_null() && (*owner).magic == HEAP_MAGIC && (*owner).inner == th {
        (*owner).inner = ptr::null_mut();
    }
    abandon(th);
}

/// `mi_thread_id_of`: return owner thread ID of the page containing `p` (0 if none).
pub unsafe fn thread_id_of(p: *const u8) -> usize {
    if p.is_null() {
        return 0;
    }
    crate::init();
    let page = crate::page_map::get(p);
    if page.is_null() || (*page).magic != page::PAGE_MAGIC {
        return 0;
    }
    let th = (*page).heap.load(Ordering::Acquire);
    if th.is_null() {
        0
    } else {
        (*th).tid as usize
    }
}

/// `mi_arenas_purge`: force-collect and purge empty pages across heaps.
pub unsafe fn arenas_purge() {
    collect_all(true);
}

/// `mi_heap_malloc`.
pub unsafe fn heap_malloc(h: *mut Heap, size: usize) -> *mut u8 {
    if !heap_is_ok(h) {
        os::enomem();
        return ptr::null_mut();
    }
    if (*h).is_main {
        if crate::tls::is_thread_done() {
            return done_malloc(size);
        }
        return theap_malloc(crate::tls::thread_heap(), size);
    }
    if crate::tls::is_thread_done() {
        return ptr::null_mut();
    }
    let _g = (*h).lock.lock();
    if heap_is_released_for_me(h) {
        return ptr::null_mut();
    }
    theap_malloc((*h).inner, size)
}

/// `mi_heap_malloc_aligned`.
pub unsafe fn heap_malloc_aligned(h: *mut Heap, size: usize, align: usize) -> *mut u8 {
    if !heap_is_ok(h) {
        os::enomem();
        return ptr::null_mut();
    }
    if (*h).is_main {
        if crate::tls::is_thread_done() {
            return done_malloc_aligned(size, align);
        }
        return theap_malloc_aligned(crate::tls::thread_heap(), size, align);
    }
    if crate::tls::is_thread_done() {
        return ptr::null_mut();
    }
    let _g = (*h).lock.lock();
    if heap_is_released_for_me(h) {
        return ptr::null_mut();
    }
    theap_malloc_aligned((*h).inner, size, align)
}

/// Maximum number of pre-warmed pages scanned in `heap_try_alloc_deterministic`
/// to preserve a strict O(1) bounded WCET.
const MAX_DETERMINISTIC_PAGES: usize = 4;

/// Resolve `(bin, block_size)` for a slab-eligible `(size, align)` request.
///
/// Returns `None` if `align` is invalid, `align >= SLICE_SIZE`, or the padded
/// request exceeds [`LARGE_MAX_OBJ_SIZE`] (requiring a huge singleton page).
pub fn aligned_bin_for_layout(size: usize, align: usize) -> Option<(usize, usize)> {
    let align = if align == 0 { 16 } else { align };
    if !align.is_power_of_two() || align >= SLICE_SIZE || !crate::layout::max_alloc_ok(size) {
        return None;
    }
    bin::init_bin_sizes();
    let mut need = page::padded_need(size).max(align);
    loop {
        let b = bin::bin_for_size(need);
        if b >= crate::BIN_HUGE {
            return None;
        }
        let bs = bin::bin_size(b);
        if bs & (align - 1) == 0 {
            return Some((b, bs));
        }
        need = bs.saturating_add(1);
        if need > LARGE_MAX_OBJ_SIZE {
            return None;
        }
    }
}

/// Pre-warm `pages` pinned slab pages for `bin` inside `h`'s backing arena.
///
/// Explicitly allowed even when `(*arena).quota.is_no_grow()` is `true` so
/// hard-RT partitions can pre-populate resident slabs during init before
/// entering their deterministic real-time loop. Pre-warmed pages are marked
/// pinned (`FLAG_PINNED`) so delayed empty-page purging never clears their
/// encoded free lists. Returns the number of pages successfully pre-warmed.
pub unsafe fn heap_prewarm_slab_bin(h: *mut Heap, bin: usize, pages: usize) -> usize {
    if !heap_is_ok(h) || (*h).is_main || bin >= crate::BIN_HUGE || pages == 0 {
        return 0;
    }
    crate::init();
    let _g = (*h).lock.lock();
    let th = (*h).inner;
    if th.is_null() {
        return 0;
    }
    let block_size = bin::bin_size(bin);
    if block_size == 0 {
        return 0;
    }
    let map_size = bin::page_size_for_block(block_size);
    let mut warmed = 0usize;
    while warmed < pages {
        let pg = page::create(block_size, map_size, (*th).arena);
        if pg.is_null() {
            break;
        }
        (*pg).heap.store(th, Ordering::Release);
        (*pg).subproc = (*th).subproc;
        (*pg).pin();
        sync_page_preserve(th, pg);
        (*th).stats.add_page();
        list_push(&mut (*th).lists[bin], pg);
        if (*th).current[bin].is_null() {
            (*th).current[bin] = pg;
        }
        warmed += 1;
    }
    warmed
}

/// Deterministic non-blocking O(1) allocation from pre-warmed slabs in `h`.
///
/// - Uses `SpinLock::try_lock()` (zero spinning, IRQ-safe).
/// - Atomically enforces `ArenaQuota::try_charge(block_size)` (fail-closed).
/// - Pops strictly from already-warmed pinned pages in `bin` (`pop_local`, with
///   a bounded 4-retry `pop_thread_free_one` fallback).
/// - **Never** invokes `new_page`, `page::create`, `arena::alloc`, OS/VMM
///   backends, `maybe_deferred_free`, or cross-arena reclaim.
/// - Preserves full `MI_SECURE` 8-byte `{canary, delta}` trailer + `0xDE` slack
///   fill via `finish_user`.
pub unsafe fn heap_try_alloc_deterministic(h: *mut Heap, size: usize, align: usize) -> *mut u8 {
    if !heap_is_ok(h) || (*h).is_main || crate::tls::is_thread_done() {
        return ptr::null_mut();
    }
    let align = if align == 0 { 16 } else { align };
    let Some((bin, block_size)) = aligned_bin_for_layout(size, align) else {
        os::enomem();
        return ptr::null_mut();
    };
    let Some(_g) = (*h).lock.try_lock() else {
        return ptr::null_mut();
    };
    if heap_is_released_for_me(h) {
        return ptr::null_mut();
    }
    let th = (*h).inner;
    if th.is_null() {
        return ptr::null_mut();
    }
    let arena = (*th).arena;
    if !arena.is_null() && arena::is_valid(arena) && !(*arena).quota.try_charge(block_size) {
        os::enomem();
        return ptr::null_mut();
    }

    let mut cur = (*th).current[bin];
    let head = (*th).lists[bin];
    if cur.is_null() {
        cur = head;
    }
    let mut wrapped = cur == head;
    let mut scanned = 0usize;
    while !cur.is_null() && scanned < MAX_DETERMINISTIC_PAGES {
        sync_page_preserve(th, cur);
        let mut from_thread_free = false;
        let mut p = page::pop_local(cur);
        if p.is_null() {
            p = page::pop_thread_free_one(cur);
            from_thread_free = !p.is_null();
        }
        if !p.is_null() {
            if p.addr() & (align - 1) == 0 {
                (*th).current[bin] = cur;
                crate::stats::malloc_add(block_size);
                (*th).stats.add_malloc(block_size);
                return finish_user(th, p, size);
            }
            if from_thread_free {
                page::push_thread_free(cur, p);
            } else {
                page::push_local(cur, p);
            }
            break;
        }
        cur = (*cur).next;
        if cur.is_null() && !wrapped {
            cur = head;
            wrapped = true;
        }
        scanned += 1;
    }

    if !arena.is_null() && arena::is_valid(arena) {
        (*arena).quota.rollback_charge(block_size, true);
    }
    os::enomem();
    ptr::null_mut()
}

/// Non-blocking O(1) local free back onto `(*page).local_free` for a scoped
/// heap/arena handle.
///
/// Returns `true` if `p` was handled directly (including invalid/corrupted
/// canary rejection), or `false` if the caller should fall back to
/// [`crate::alloc::free`] (e.g. lock contended, huge singleton page, quarantine
/// active, or foreign pointer).
pub unsafe fn heap_try_free_local(h: *mut Heap, p: *mut u8) -> bool {
    if !heap_is_ok(h) || (*h).is_main || p.is_null() {
        return false;
    }
    if crate::options::get_size(crate::quarantine::OPTION_QUARANTINE) != 0
        || crate::quarantine::contains(p)
    {
        return false;
    }
    let pg = crate::page_map::get(p);
    if pg.is_null()
        || (*pg).magic != page::PAGE_MAGIC
        || (*pg).capacity <= 1
        || (*pg).is_guarded()
        || !page::contains(pg, p)
        || !page::is_block_start(pg, p)
    {
        return false;
    }
    let Some(_g) = (*h).lock.try_lock() else {
        return false;
    };
    let th = (*h).inner;
    if th.is_null() || (*pg).heap.load(Ordering::Acquire) != th {
        return false;
    }
    crate::profile::on_free(p);
    let user = page::usable_size(pg, p);
    if !page::check_free(pg, p) {
        return true;
    }
    if crate::quarantine::zero_on_free() && user != 0 {
        crate::mem::fill(p, 0, user);
    }
    let usable = page::stat_size(pg);
    crate::stats::malloc_sub(usable);
    (*th).stats.sub_malloc(usable);
    let arena = (*pg).arena;
    if !arena.is_null() && arena::is_valid(arena) {
        (*arena).quota.release(usable);
    }
    page::push_local(pg, p);
    true
}

pub unsafe fn theap_malloc_aligned_at(
    th: *mut ThreadHeap,
    size: usize,
    align: usize,
    offset: usize,
) -> *mut u8 {
    let _irq = crate::spin::IrqGuard::new();
    if th.is_null() {
        os::enomem();
        return ptr::null_mut();
    }
    if align == 0 || !align.is_power_of_two() {
        os::einval();
        return ptr::null_mut();
    }
    if offset.is_multiple_of(align) {
        return theap_malloc_aligned(th, size, align);
    }
    finish_user(
        th,
        malloc_huge_at(th, page::padded_need(size).max(1), align, offset),
        size,
    )
}

/// Word-size small alloc (`mi_theap_wmalloc_small`).
pub unsafe fn theap_wmalloc_small(th: *mut ThreadHeap, wsize: usize) -> *mut u8 {
    theap_malloc(th, wsize.saturating_mul(crate::PTR_SIZE))
}

/// Zeroed word-size small alloc (`mi_theap_wzalloc_small`).
pub unsafe fn theap_wzalloc_small(th: *mut ThreadHeap, wsize: usize) -> *mut u8 {
    let n = wsize.saturating_mul(crate::PTR_SIZE);
    let p = theap_malloc(th, n);
    if !p.is_null() {
        crate::mem::zero_user(p, n);
    }
    p
}

pub unsafe fn heap_malloc_aligned_at(
    h: *mut Heap,
    size: usize,
    align: usize,
    offset: usize,
) -> *mut u8 {
    if !heap_is_ok(h) {
        os::enomem();
        return ptr::null_mut();
    }
    if (*h).is_main {
        if crate::tls::is_thread_done() {
            return done_malloc_aligned_at(size, align, offset);
        }
        return theap_malloc_aligned_at(crate::tls::thread_heap(), size, align, offset);
    }
    if crate::tls::is_thread_done() {
        return ptr::null_mut();
    }
    let _g = (*h).lock.lock();
    if heap_is_released_for_me(h) {
        return ptr::null_mut();
    }
    theap_malloc_aligned_at((*h).inner, size, align, offset)
}

pub unsafe fn heap_collect(h: *mut Heap, force: bool) {
    if !heap_is_ok(h) {
        return;
    }
    if (*h).is_main {
        collect_heap(crate::tls::thread_heap(), force);
        return;
    }
    let _g = (*h).lock.lock();
    collect_heap((*h).inner, force);
}

pub unsafe fn theap_collect(th: *mut ThreadHeap, force: bool) {
    collect_heap(th, force);
}

/// Unmap an empty page unless it is the current-page cache for its bin.
pub unsafe fn maybe_retire(h: *mut ThreadHeap, page: *mut Page) {
    if page.is_null() {
        return;
    }
    let _irq = crate::spin::IrqGuard::new();
    if (*page).used != 0 {
        return;
    }
    // Avoid an unconditional `LOCK XCHG` on `thread_free` when no remote frees are pending;
    // `Acquire` synchronizes-with remote `push_thread_free` `Release` stores before retire/destroy.
    if !(*page).thread_free.load(Ordering::Acquire).is_null() {
        page::collect(page);
    }
    if (*page).used != 0 {
        return;
    }
    let bin = ThreadHeap::page_bin_for_retire(&*page);
    if (*h).is_current_page(bin, page) {
        // Keep one empty page as a cache.
        return;
    }
    if bin < BIN_COUNT {
        list_remove(&mut (*h).lists[bin], page);
        if (*h).current[bin] == page {
            (*h).current[bin] = (*h).lists[bin];
        }
    }
    page::destroy(page);
}

unsafe fn abandon_pages_only(h: *mut ThreadHeap) {
    if h.is_null() {
        return;
    }
    crate::alloc::flush_quarantine();
    for bin in 0..BIN_COUNT {
        let mut page = (*h).lists[bin];
        (*h).lists[bin] = ptr::null_mut();
        (*h).current[bin] = ptr::null_mut();
        while !page.is_null() {
            let next = (*page).next;
            (*page).next = ptr::null_mut();
            (*page).prev = ptr::null_mut();
            page::collect(page);
            if (*page).used == 0 {
                page::destroy(page);
            } else {
                (*page).heap.store(ptr::null_mut(), Ordering::Release);
                (*page).set_abandoned(true);
                loop {
                    let old = abandoned(bin).load(Ordering::Relaxed);
                    (*page).next = old;
                    if abandoned(bin)
                        .compare_exchange_weak(old, page, Ordering::Release, Ordering::Relaxed)
                        .is_ok()
                    {
                        break;
                    }
                }
            }
            page = next;
        }
    }
    let mut page = (*h).huge;
    (*h).huge = ptr::null_mut();
    while !page.is_null() {
        let next = (*page).next;
        (*page).next = ptr::null_mut();
        (*page).prev = ptr::null_mut();
        if (*page).used == 0 {
            page::destroy(page);
        } else {
            (*page).heap.store(ptr::null_mut(), Ordering::Release);
            (*page).set_abandoned(true);
        }
        page = next;
    }
}

/// Thread is exiting: abandon in-use pages, free empty ones, recycle the heap.
pub unsafe fn abandon(h: *mut ThreadHeap) {
    if h.is_null() {
        return;
    }
    let _irq = crate::spin::IrqGuard::new();
    abandon_pages_only(h);
    meta_free(h);
}

#[allow(dead_code)]
pub fn fork_lock_meta() {
    DONE_LOCK.lock_raw();
    META_LOCK.lock_raw();
    crate::arena::fork_lock();
    crate::subproc::fork_lock();
}

#[allow(dead_code)]
pub unsafe fn force_unlock_meta() {
    crate::subproc::force_unlock();
    crate::arena::force_unlock();
    META_LOCK.force_unlock();
    DONE_LOCK.force_unlock();
}

/// Reset every heap lock after `fork` in the child.
#[allow(dead_code)]
pub unsafe fn force_unlock_all() {
    force_unlock_meta();
    let mut cur = ALL_HEAPS.load(Ordering::Acquire);
    while !cur.is_null() {
        let next = (*cur).next_all;
        (*cur).lock.force_unlock();
        cur = next;
    }
}

/// `mi_heap_set_default` / `mi_heap_get_default` (theap, not the first-class heap).
pub unsafe fn theap_set_default(theap: *mut Theap) -> *mut Theap {
    crate::tls::set_default_theap(theap)
}

/// Current default theap (`mi_heap_get_default`).
pub unsafe fn theap_get_default() -> *mut Theap {
    crate::tls::default_theap()
}

/// `mi_heap_area_t`: one page as seen by `mi_heap_visit_blocks`.
/// Layout-compatible with C `mi_heap_area_t`.
#[repr(C)]
pub struct HeapArea {
    /// Start of the block area.
    pub blocks: *mut u8,
    pub reserved: usize,
    pub committed: usize,
    /// Live blocks (`used` after collect is approximate if `thread_free` is unmerged).
    pub used: usize,
    pub block_size: usize,
    pub full_block_size: usize,
    /// This rewrite stores the `Page*` here for the visitor.
    pub reserved1: *mut core::ffi::c_void,
}

pub type BlockVisitFun = unsafe extern "C" fn(
    heap: *const Heap,
    area: *const HeapArea,
    block: *mut core::ffi::c_void,
    block_size: usize,
    arg: *mut core::ffi::c_void,
) -> bool;

fn area_from_page_ref(page: &Page) -> HeapArea {
    let bs = page.block_size;
    let cap = page.capacity as usize;
    HeapArea {
        blocks: page.area,
        reserved: page.map_size,
        committed: cap.saturating_mul(bs),
        used: page.used as usize,
        block_size: bs,
        full_block_size: bs,
        reserved1: page as *const Page as *mut core::ffi::c_void,
    }
}

struct VisitBitmap {
    stack: [u64; 64],
    mapping: Option<os::Mapping>,
    need_words: usize,
}

impl VisitBitmap {
    fn new(cap: usize) -> Option<Self> {
        let need_words = cap.div_ceil(64);
        let mapping = if need_words <= 64 {
            None
        } else {
            let mapped_bytes = need_words.saturating_mul(core::mem::size_of::<u64>());
            Some(os::Mapping::anon(mapped_bytes)?)
        };
        Some(Self {
            stack: [0u64; 64],
            mapping,
            need_words,
        })
    }

    #[inline]
    fn words_mut(&mut self) -> &mut [u64] {
        if let Some(ref m) = self.mapping {
            // SAFETY: `m` was anonymously mapped for `need_words * 8` bytes (8-byte aligned).
            unsafe { core::slice::from_raw_parts_mut(m.as_ptr().cast::<u64>(), self.need_words) }
        } else {
            &mut self.stack[..self.need_words]
        }
    }

    #[inline]
    fn mark_free(&mut self, idx: usize) {
        let w = idx / 64;
        let b = idx % 64;
        let words = self.words_mut();
        if w < words.len() {
            words[w] |= 1u64 << b;
        }
    }

    #[inline]
    fn is_free(&mut self, idx: usize) -> bool {
        let w = idx / 64;
        let b = idx % 64;
        let words = self.words_mut();
        w < words.len() && (words[w] & (1u64 << b)) != 0
    }
}

unsafe fn visit_page_blocks(
    heap: *const Heap,
    page: *mut Page,
    visit_blocks: bool,
    visitor: BlockVisitFun,
    arg: *mut core::ffi::c_void,
) -> bool {
    if page.is_null() {
        return true;
    }
    page::collect(page);
    let area = area_from_page_ref(&*page);
    if !visit_blocks {
        return visitor(heap, &area, ptr::null_mut(), 0, arg);
    }
    if (*page).used == 0 {
        return true;
    }
    let cap = (*page).capacity as usize;
    let bs = (*page).block_size;
    let start = (*page).area;
    if cap == 1 {
        return visitor(heap, &area, start as *mut core::ffi::c_void, bs, arg);
    }

    let Some(mut bm) = VisitBitmap::new(cap) else {
        return false;
    };

    let mut b = (*page).local_free;
    while !b.is_null() {
        let off = (b as usize).wrapping_sub(start as usize);
        if bs != 0 && off.is_multiple_of(bs) {
            let idx = off / bs;
            if idx < cap {
                bm.mark_free(idx);
            }
        }
        b = page::block_next(page, b);
    }

    let mut ok = true;
    for i in 0..cap {
        if bm.is_free(i) {
            continue;
        }
        let p = start.add(i * bs);
        if !visitor(heap, &area, p as *mut core::ffi::c_void, bs, arg) {
            ok = false;
            break;
        }
    }
    ok
}

unsafe fn visit_theap_pages(
    heap: *const Heap,
    th: *mut ThreadHeap,
    visit_blocks: bool,
    visitor: BlockVisitFun,
    arg: *mut core::ffi::c_void,
) -> bool {
    if th.is_null() {
        return true;
    }
    for bin in 0..BIN_COUNT {
        let mut page = (*th).lists[bin];
        while !page.is_null() {
            let next = (*page).next;
            if !visit_page_blocks(heap, page, visit_blocks, visitor, arg) {
                return false;
            }
            page = next;
        }
    }
    let mut page = (*th).huge;
    while !page.is_null() {
        let next = (*page).next;
        if !visit_page_blocks(heap, page, visit_blocks, visitor, arg) {
            return false;
        }
        page = next;
    }
    true
}

/// `mi_theap_visit_blocks`.
pub unsafe fn theap_visit_blocks(
    th: *mut ThreadHeap,
    visit_blocks: bool,
    visitor: Option<BlockVisitFun>,
    arg: *mut core::ffi::c_void,
) -> bool {
    let Some(visitor) = visitor else {
        return true;
    };
    let _irq = crate::spin::IrqGuard::new();
    let heap = if th.is_null() || (*th).owner.is_null() {
        heap_main()
    } else {
        (*th).owner
    };
    visit_theap_pages(heap, th, visit_blocks, visitor, arg)
}

pub unsafe fn heap_visit_blocks(
    h: *mut Heap,
    visit_blocks: bool,
    visitor: Option<BlockVisitFun>,
    arg: *mut core::ffi::c_void,
) -> bool {
    let Some(visitor) = visitor else {
        return true;
    };
    if !heap_is_ok(h) {
        return false;
    }
    if (*h).is_main {
        return visit_theap_pages(h, crate::tls::thread_heap(), visit_blocks, visitor, arg);
    }
    let _g = (*h).lock.lock();
    visit_theap_pages(h, (*h).inner, visit_blocks, visitor, arg)
}

pub unsafe fn heap_visit_abandoned_blocks(
    h: *mut Heap,
    visit_blocks: bool,
    visitor: Option<BlockVisitFun>,
    arg: *mut core::ffi::c_void,
) -> bool {
    let Some(visitor) = visitor else {
        return true;
    };
    let heap = if heap_is_ok(h) { h } else { heap_main() };
    let table = abandoned_table();
    if table.is_null() {
        return true;
    }
    for bin in 0..BIN_COUNT {
        let mut page = (*table.add(bin)).load(Ordering::Acquire);
        while !page.is_null() {
            let next = (*page).next;
            if !visit_page_blocks(heap, page, visit_blocks, visitor, arg) {
                return false;
            }
            page = next;
        }
    }
    true
}

/// Best-effort purge of empty pages on the current heap.
/// Best-effort purge of empty pages on the current heap (C `mi_collect`).
pub unsafe fn collect_heap(h: *mut ThreadHeap, force: bool) {
    if h.is_null() {
        return;
    }
    let _irq = crate::spin::IrqGuard::new();
    if force {
        crate::alloc::flush_quarantine();
    }
    let hb = (*h).heartbeat.fetch_add(1, Ordering::Relaxed) + 1;
    crate::hooks::deferred_free(force, hb);
    for bin in 0..BIN_COUNT {
        let mut page = (*h).lists[bin];
        while !page.is_null() {
            let next = (*page).next;
            page::collect(page);
            if (*page).used == 0 && (force || (*h).current[bin] != page) {
                list_remove(&mut (*h).lists[bin], page);
                if (*h).current[bin] == page {
                    (*h).current[bin] = (*h).lists[bin];
                }
                page::destroy(page);
            } else if (*page).used == 0 {
                // C `purge_delay`: the first collect arms a deadline; a later
                // collect past it purges (decommit or reset per `purge_decommits`).
                let _ = page::try_purge_empty(page, force);
            }
            page = next;
        }
    }
    // C `mi_theap_collect_ex`: merge theap stats into the parent heap.
    if crate::stats::collect_merges_stats() {
        theap_stats_merge_to_heap(h);
    }
}

impl Heap {
    /// Safe `&self` check for valid heap magic.
    #[inline]
    pub fn is_ok_ref(&self) -> bool {
        self.magic == HEAP_MAGIC
    }

    /// Safe `&self` NUMA node getter.
    #[inline]
    pub fn numa_node_ref(&self) -> i32 {
        self.numa_node
    }

    /// Safe `&mut self` NUMA affinity setter.
    #[inline]
    pub fn set_numa_affinity_ref(&mut self, numa_node: i32) {
        self.numa_node = if numa_node < 0 { -1 } else { numa_node };
    }

    /// Safe `&self` check for whether `tid` has released this heap.
    #[inline]
    pub fn is_released_for_tid(&self, tid: u32) -> bool {
        let count = self.released_len.min(self.released_tids.len());
        self.released_tids[..count].contains(&tid)
    }

    /// Safe `&mut self` record that `tid` has released this heap.
    #[inline]
    pub fn mark_released_tid(&mut self, tid: u32) {
        if self.is_released_for_tid(tid) {
            return;
        }
        let len = self.released_len;
        if len < self.released_tids.len() {
            self.released_tids[len] = tid;
            self.released_len = len + 1;
        } else {
            self.released_tids[len % self.released_tids.len()] = tid;
        }
    }

    /// Safe `&self` stats snapshot for non-main heaps.
    #[inline]
    pub fn stats_get_ref(&self, out: &mut crate::stats::Stats) {
        if self.is_main {
            crate::stats::fill_ref(out);
            return;
        }
        crate::stats::clear_ref(out);
        self.stats.copy_into_ref(out);
    }

    /// Safe `&self` stats addition for non-main heaps.
    #[inline]
    pub fn stats_add_into_ref(&self, out: &mut crate::stats::Stats) {
        if !self.is_main {
            self.stats.add_into_ref(out);
        }
    }

    /// Safe `&mut self` field initialization for `heap_new` / `heap_main`.
    #[inline]
    pub fn init_fields(
        &mut self,
        is_main: bool,
        inner: *mut ThreadHeap,
        arena: *mut Arena,
        subproc: *mut crate::subproc::Subproc,
    ) {
        self.magic = HEAP_MAGIC;
        self.is_main = is_main;
        self.inner = inner;
        self.arena = arena;
        self.subproc = subproc;
        self.numa_node = -1;
    }

    /// Safe `&self` CAS update of the attached profiler.
    #[inline]
    pub fn set_profiler_ref(&self, profiler: *mut crate::profile::Profiler) -> bool {
        if self.magic != HEAP_MAGIC {
            return false;
        }
        let previous = if profiler.is_null() {
            self.profiler.load(Ordering::Acquire)
        } else {
            ptr::null_mut()
        };
        self.profiler
            .compare_exchange(previous, profiler, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// Safe `&mut self` arena binding for `heap_new_in_arena`.
    #[inline]
    pub fn bind_arena(&mut self, arena: *mut Arena, arena_subproc: *mut crate::subproc::Subproc) {
        self.arena = arena;
        if !arena_subproc.is_null() {
            self.subproc = arena_subproc;
        }
    }
}

impl ThreadHeap {
    /// Safe `&self` stats snapshot.
    #[inline]
    pub fn stats_get_ref(&self, out: &mut crate::stats::Stats) {
        crate::stats::clear_ref(out);
        self.stats.copy_into_ref(out);
    }

    /// Safe `&mut self` threadpool hint.
    #[inline]
    pub fn set_in_threadpool_ref(&mut self, in_tp: bool) {
        self.in_threadpool = in_tp;
    }

    /// Safe `&mut self` initial identity/config setup.
    #[inline]
    pub fn init_fields(
        &mut self,
        tid: u32,
        subproc: *mut crate::subproc::Subproc,
        owner: *mut Heap,
    ) {
        self.tid = tid;
        self.subproc = subproc;
        self.guarded.max_size = 1 << 30; // 1 GiB, matching C `mi_option_guarded_max`
        if self.owner.is_null() {
            self.owner = owner;
        }
    }

    /// Safe `&self` check for whether `page` is cached as `current[bin]`.
    #[inline]
    pub fn is_current_page(&self, bin: usize, page: *const Page) -> bool {
        bin < BIN_COUNT && core::ptr::eq(self.current[bin], page)
    }

    /// Safe `&self` heartbeat increment.
    #[inline]
    pub fn next_heartbeat(&self) -> u64 {
        self.heartbeat.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Safe bin index for `page` during retirement.
    #[inline]
    pub fn page_bin_for_retire(page: &Page) -> usize {
        if page.capacity == 1 && page.block_size > LARGE_MAX_OBJ_SIZE {
            BIN_COUNT - 1
        } else {
            bin::bin_for_size(page.block_size)
        }
    }

    /// Safe `&mut self` arena binding for `heap_new_in_arena`.
    #[inline]
    pub fn bind_arena(&mut self, arena: *mut Arena, arena_subproc: *mut crate::subproc::Subproc) {
        self.arena = arena;
        if !arena_subproc.is_null() {
            self.subproc = arena_subproc;
        }
    }
}

pub unsafe fn heap_stats_get(h: *mut Heap, out: *mut crate::stats::Stats) -> bool {
    if out.is_null() || !heap_is_ok(h) {
        return false;
    }
    let out_ref = &mut *out;
    (*h).stats_get_ref(out_ref);
    if !(*h).is_main && !(*h).inner.is_null() {
        (*(*h).inner).stats.add_into_ref(out_ref);
    }
    true
}

pub unsafe fn theap_stats_get(th: *mut ThreadHeap, out: *mut crate::stats::Stats) -> bool {
    if out.is_null() || th.is_null() {
        return false;
    }
    (*th).stats_get_ref(&mut *out);
    true
}

pub unsafe fn heap_stats_add_into(h: *mut Heap, out: *mut crate::stats::Stats) {
    if h.is_null() || out.is_null() || !heap_is_ok(h) {
        return;
    }
    let out_ref = &mut *out;
    (*h).stats_add_into_ref(out_ref);
    if !(*h).is_main && !(*h).inner.is_null() {
        (*(*h).inner).stats.add_into_ref(out_ref);
    }
}

pub unsafe fn heap_stats_merge_to_subproc(h: *mut Heap) {
    if !heap_is_ok(h) || (*h).inner.is_null() || (*h).subproc.is_null() {
        return;
    }
    (*(*h).subproc).stats.take_from(&(*(*h).inner).stats);
}

/// Add theap stats to the parent heap and clear the theap (`mi_theap_stats_merge_to_heap`).
pub unsafe fn theap_stats_merge_to_heap(th: *mut ThreadHeap) {
    if th.is_null() || (*th).owner.is_null() {
        return;
    }
    (*(*th).owner).stats.take_from(&(*th).stats);
}

/// `mi_heap_set_numa_affinity`. Negative `numa_node` means any node.
pub unsafe fn heap_set_numa_affinity(h: *mut Heap, numa_node: i32) {
    crate::init();
    let h = if h.is_null() { heap_main() } else { h };
    if !heap_is_ok(h) {
        return;
    }
    (*h).set_numa_affinity_ref(numa_node);
}

pub unsafe fn heap_numa_node(h: *const Heap) -> i32 {
    if !heap_is_ok(h) {
        return -1;
    }
    (*h).numa_node_ref()
}

/// Hint that this theap is used from a thread pool (C `mi_thread_set_in_threadpool`).
pub unsafe fn theap_set_in_threadpool(th: *mut ThreadHeap) {
    if let Some(t) = th.as_mut() {
        t.set_in_threadpool_ref(true);
    }
}

/// C `mi_unsafe_heap_page_is_under_utilized`: skip the current-queue head
/// (list `prev == NULL`) to avoid immediate thrashing.
pub unsafe fn page_is_under_utilized(heap: *mut Heap, p: *const u8, perc_threshold: usize) -> bool {
    if p.is_null() {
        return false;
    }
    crate::init();
    let page = crate::page_map::get(p);
    if page.is_null() || (*page).magic != page::PAGE_MAGIC {
        return false;
    }
    if !(*page).is_under_utilized_ref(perc_threshold) {
        return false;
    }
    let th = (*page).heap.load(Ordering::Acquire);
    if th.is_null() {
        return false;
    }
    let page_heap = if (*th).owner.is_null() || (*(*th).owner).magic != HEAP_MAGIC {
        heap_main()
    } else {
        (*th).owner
    };
    if page_heap.is_null() {
        return false;
    }
    heap.is_null() || heap == page_heap
}

/// Force-collect every heap (inspired `mi_collect_reduce`).
pub unsafe fn collect_all(force: bool) {
    crate::init();
    collect_heap(crate::tls::default_theap(), force);
    let mut cur = ALL_HEAPS.load(Ordering::Acquire);
    while !cur.is_null() {
        let next = (*cur).next_all;
        if heap_is_ok(cur) {
            heap_collect(cur, force);
        }
        cur = next;
    }
}

/// Merge the current thread's theap stats into its subprocess and reset.
/// Matches C `mi_stats_merge` (thread-local, not every heap).
pub unsafe fn stats_merge() {
    crate::init();
    let th = crate::tls::default_theap();
    if th.is_null() || (*th).subproc.is_null() {
        return;
    }
    (*(*th).subproc).stats.take_from(&(*th).stats);
}

/// Destroy non-main heaps tagged with `s` (`mi_subproc_delete` path).
pub unsafe fn destroy_heaps_in_subproc(s: *mut crate::subproc::Subproc) {
    if s.is_null() {
        return;
    }
    loop {
        let mut cur = ALL_HEAPS.load(Ordering::Acquire);
        let mut found: *mut Heap = ptr::null_mut();
        while !cur.is_null() {
            let next = (*cur).next_all;
            if heap_is_ok(cur) && !(*cur).is_main && (*cur).subproc == s {
                found = cur;
                break;
            }
            cur = next;
        }
        if found.is_null() {
            break;
        }
        heap_destroy(found);
    }
}
