//! ElyMalloc pages: one size class, local + concurrent free lists (C `page.c`).
//!
//! A *page* is a 64 KiB / 512 KiB / 4 MiB mapping (or a singleton huge block)
//! holding equal-sized objects. Metadata sits in the mapping behind OS
//! `PROT_NONE` guard pages (C `MI_SECURE` / `MI_SECURE=FULL`): lead and mid
//! around the page header, plus an end-of-page guard (`MI_SECURE>=5`).
//!
//! # Free lists
//!
//! C `mi_page_t` keeps three lists:
//!
//! - `free` - ready for `malloc` (this rewrite pops `local_free` after
//!   [`collect`] merges `thread_free`).
//! - `local_free` - blocks freed by the owning thread; not yet on the alloc path.
//! - `thread_free` - blocks freed by other threads (lock-free push).
//!
//! Accounting (C `types.h`):
//!
//! ```text
//! used - |thread_free|                 == live blocks
//! used - |thread_free| + |free| + |local_free| == capacity
//! ```
//!
//! Only the owning thread mutates non-atomic fields. Concurrent `free`
//! pushes onto `thread_free`. An abandoned page (`heap == NULL`) is still
//! findable via the page map so a later `free` can recycle or destroy it.
//!
//! # Encoding
//!
//! `Block.next` is not a raw pointer. C `mi_ptr_encode` uses per-page keys
//! `k1, k2`: `((p ^ k2) <<< k1) + k1`. XOR-only encoding leaks `k1` if `p`
//! is guessable; the rotate+add is non-associative. Null is encoded as the
//! page address so `(k2 <<< k1) + k1` is not a common sentinel. Decode that
//! is not a block start in this page is treated as heap corruption (`EFAULT`).
//! On `malloc`, C zeros `block->next` so the encoding is not leaked to the
//! caller; [`pop_local`] does the same.

use crate::arena::{self, Arena};
use crate::layout;
use crate::mem;
use crate::os;
use crate::page_map;
use crate::ptrx;
use crate::sync::AtomicPtr;
use crate::{align_up, PADDING_SIZE, PTR_SIZE, SLICE_SIZE};
use core::ptr;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// One allocated or free object. Overlay: the first word is the encoded next
/// pointer while the block is on a free list (C `mi_block_t`).
#[repr(C)]
pub struct Block {
    /// Encoded next pointer (see [`block_next`] / [`block_set_next`]).
    pub next: usize,
}

/// ElyMalloc page header (C `mi_page_t`). Cache-line aligned; lives in the
/// mapping at `map_base + OS_PAGE`, between lead and mid guard pages.
#[repr(C, align(64))]
pub struct Page {
    /// `PAGE_MAGIC` (`'MIPA'`) while the page is live.
    pub magic: u32,
    /// Bytes at the start of each block skipped by debug uninit/freed fills
    /// (`mi_heap_set_debug_fill_preserve`). Packs into `magic`'s alignment pad.
    pub debug_fill_preserve: u32,
    /// Bytes per block, including padding. Always `> 0`.
    pub block_size: usize,
    /// Number of blocks carved from [`Self::area`].
    pub capacity: u32,
    /// Blocks not on `local_free` (includes those still on `thread_free`).
    pub used: u32,
    /// Owning-thread free list (encoded `next`). `malloc` pops this.
    pub local_free: *mut Block,
    /// Concurrent free list from other threads (C `xthread_free`, without the ownership bit).
    pub thread_free: AtomicPtr<Block>,
    /// Next page of the same size class on the owning theap (or abandoned list).
    pub next: *mut Page,
    /// Previous page in that doubly-linked list.
    pub prev: *mut Page,
    /// Owning theap, or null if abandoned (C `theap == NULL`).
    pub heap: AtomicPtr<crate::heap::ThreadHeap>,
    /// First block. Every block is `block_size` bytes from here.
    pub area: *mut u8,
    /// `mmap` / arena base, including guards. Page-map keys use this range.
    pub map_base: *mut u8,
    /// Bytes from [`Self::map_base`]; multiple of [`crate::SLICE_SIZE`].
    pub map_size: usize,
    pub flags: AtomicU32,
    /// Per-page encode keys (C `page->keys[]`). `key1` is odd.
    pub key1: usize,
    pub key2: usize,
    pub subproc: *mut crate::subproc::Subproc,
    /// Originating [`Arena`] when `FLAG_ARENA` is set (for quota release on free).
    pub arena: *mut Arena,
    /// Delayed purge deadline in [`os::now_ms`] ms while this page sits empty
    /// (C arena `purge_expire`); 0 = not scheduled.
    pub purge_expire: u64,
}

/// Live-page sentinel (`'MIPA'`). Cleared implicitly by unmap.
pub const PAGE_MAGIC: u32 = 0x4D495041; // 'MIPA'
const FLAG_ABANDONED: u32 = 1;
const FLAG_ARENA: u32 = 2;
const FLAG_GUARDED: u32 = 4;
/// Empty cached page whose `area` was `MADV_DONTNEED`'d; free-list next pointers
/// in the blocks are gone until [`revive_purged`].
const FLAG_PURGED: u32 = 8;
/// Memory from a large/huge OS page arena (C `memid.is_pinned`): never purged.
const FLAG_PINNED: u32 = 16;

/// Match C `MI_DEBUG_UNINIT` / `MI_DEBUG_FREED` / `MI_DEBUG_PADDING`.
pub const DEBUG_UNINIT: u8 = 0xD0;
pub const DEBUG_FREED: u8 = 0xDF;
pub const DEBUG_PADDING: u8 = 0xDE;
const DEBUG_FILL_MAX: usize = 1024 * 1024;
/// C `mi_ptr_encode_canary_freed`: bit 9 set so it cannot match a live canary.
pub(crate) use crate::secure::CANARY_FREED;
/// C `MI_BLOCK_TAG_GUARDED`: `block.next` of a sampled guarded allocation.
const BLOCK_TAG_GUARDED: usize = usize::MAX;

/// Trailer at `block + block_size - 8` (C `mi_padding_t`).
///
/// `canary` is a truncated encode of the block pointer (lowest byte cleared so
/// a one-byte overflow is not a valid canary). `delta` is slack between the
/// user size and the trailer: `usable = block_size - PADDING_SIZE - delta`.
#[repr(C)]
struct Padding {
    canary: u32,
    delta: u32,
}

#[inline]
fn fill_enabled() -> bool {
    cfg!(all(
        not(kani),
        any(debug_assertions, feature = "debug-fill")
    ))
}

/// C `MI_PADDING_CHECK_BYTES` (`MI_SECURE>=5` or debug): fill slack between the
/// user size and the canary trailer so a short overflow is visible on `free`.
#[inline]
fn padding_check_bytes() -> bool {
    true
}

#[inline]
fn debug_fill_from(p: *mut u8, skip: usize, size: usize, byte: u8) {
    if fill_enabled() && !p.is_null() && skip < size {
        unsafe {
            mem::fill(p.add(skip), byte, size - skip);
        }
    }
}

impl Page {
    #[inline]
    pub fn set_abandoned(&self, yes: bool) {
        if yes {
            self.flags.fetch_or(FLAG_ABANDONED, Ordering::Release);
        } else {
            self.flags.fetch_and(!FLAG_ABANDONED, Ordering::Release);
        }
    }

    /// True if the mapping came from an exclusive arena and must not be `munmap`'d.
    #[inline]
    pub fn is_arena(&self) -> bool {
        self.flags.load(Ordering::Relaxed) & FLAG_ARENA != 0
    }

    #[inline]
    fn set_arena(&self) {
        self.flags.fetch_or(FLAG_ARENA, Ordering::Release);
    }

    #[inline]
    pub fn is_pinned(&self) -> bool {
        self.flags.load(Ordering::Relaxed) & FLAG_PINNED != 0
    }

    /// Mark arena-backed memory pinned when the arena uses large OS pages.
    #[inline]
    unsafe fn set_arena_from(&mut self, arena: *mut Arena) {
        self.arena = arena;
        self.set_arena();
        if arena::is_valid(arena) && (*arena).is_large {
            self.flags.fetch_or(FLAG_PINNED, Ordering::Release);
        }
    }

    /// Pin this page so delayed empty-page purging never resets its free list
    /// (used by hard-RT `prewarm_slabs`).
    #[inline]
    pub fn pin(&self) {
        self.flags.fetch_or(FLAG_PINNED, Ordering::Release);
    }

    /// Sampled allocation with a `PROT_NONE` OS page after the object (C `MI_GUARDED`).
    #[inline]
    pub fn is_guarded(&self) -> bool {
        self.flags.load(Ordering::Relaxed) & FLAG_GUARDED != 0
    }

    #[inline]
    pub fn set_guarded(&self) {
        self.flags.fetch_or(FLAG_GUARDED, Ordering::Release);
    }

    #[inline]
    pub fn is_purged(&self) -> bool {
        self.flags.load(Ordering::Relaxed) & FLAG_PURGED != 0
    }

    #[inline]
    fn set_purged(&self, yes: bool) {
        if yes {
            self.flags.fetch_or(FLAG_PURGED, Ordering::Release);
        } else {
            self.flags.fetch_and(!FLAG_PURGED, Ordering::Release);
        }
    }
}

static KEY_SEQ: AtomicU64 = AtomicU64::new(0x9E37_79B9);

pub(crate) use crate::secure::{decode_addr, encode_addr};

#[inline]
unsafe fn encode_ptr(page: *const Page, p: *mut Block) -> usize {
    let x = if p.is_null() {
        ptrx::addr(page)
    } else {
        ptrx::addr_mut(p)
    };
    encode_addr((*page).key1, (*page).key2, x)
}

/// Decode `block.next` and abort if the pointer is outside this page.
///
/// Range checks use [`layout::in_range`] / [`layout::is_block_start`] and
/// rebuild the pointer via `(*page).area.add(decoded - start)` so strict
/// pointer provenance (Miri / CBMC) stays anchored to the page's block area.
/// Corruption is [`os::efault`] (`page_corrupt_next_always_aborts`).
///
/// # Safety
/// `page` and `block` must be live; `block` belongs to `page`.
#[inline]
pub unsafe fn block_next(page: *mut Page, block: *mut Block) -> *mut Block {
    if page.is_null() || block.is_null() {
        return ptr::null_mut();
    }
    let decoded = decode_addr((*page).key1, (*page).key2, (*block).next);
    if decoded == ptrx::addr(page as *const Page) {
        return ptr::null_mut();
    }
    let area = (*page).area;
    let start = ptrx::addr(area);
    let bs = (*page).block_size;
    let len = ((*page).capacity as usize).saturating_mul(bs);
    if area.is_null()
        || decoded == 0
        || !layout::in_range(start, len, decoded)
        || !layout::is_block_start(start, len, bs, decoded)
    {
        os::efault();
    }
    area.add(decoded - start) as *mut Block
}

/// Encode `next` (or the page address for null) into `block.next`.
#[inline]
pub unsafe fn block_set_next(page: *mut Page, block: *mut Block, next: *mut Block) {
    if block.is_null() {
        return;
    }
    (*block).next = encode_ptr(page, next);
}

unsafe fn map_page_memory(size: usize, align: usize, arena: *mut Arena) -> (*mut u8, bool) {
    if !arena.is_null() {
        let p = arena::alloc(arena, size, align);
        if !p.is_null() {
            return (p, true);
        }
        if arena::is_valid(arena) && (*arena).exclusive {
            return (ptr::null_mut(), true);
        }
    }
    (
        os::Mapping::aligned(size, align)
            .map(|m| m.leak())
            .unwrap_or(ptr::null_mut()),
        false,
    )
}

unsafe fn unmap_page_memory(base: *mut u8, size: usize, from_arena: bool) {
    if from_arena {
        return;
    }
    os::munmap(base, size);
}

/// Align the first block so every block is aligned to the largest power of two
/// that divides `block_size` (needed for `malloc_aligned` over-size classes).
///
/// C `MI_PAGE_MIN_START_BLOCK_ALIGN` is 16; power-of-two sizes then stay
/// naturally aligned up to 4 KiB (`MI_PAGE_MAX_START_BLOCK_ALIGN2`).
fn block_align(block_size: usize) -> usize {
    layout::block_align(block_size)
}

/// `[lead guard][Page][mid guard][blocks…][end guard]` - C `MI_SECURE` / `MI_SECURE=FULL`.
fn meta_prefix(block_align: usize) -> (usize, usize, usize) {
    layout::meta_prefix(os::page_size(), core::mem::size_of::<Page>(), block_align)
}

#[inline]
fn end_guard_size() -> usize {
    os::page_size()
}

unsafe fn install_meta_guards(base: *mut u8, lead: usize, meta: usize) {
    let os = os::page_size();
    let _ = os::protect(base, os);
    let _ = os::protect(base.add(lead + meta), os);
}

unsafe fn install_end_guard(base: *mut u8, map_size: usize) {
    let os = end_guard_size();
    if base.is_null() || map_size <= os {
        return;
    }
    let _ = os::protect(base.add(map_size - os), os);
}

unsafe fn unprotect_meta_guards(page: *mut Page) {
    if page.is_null() || (*page).map_base.is_null() {
        return;
    }
    let os = os::page_size();
    let base = (*page).map_base;
    let lead = os;
    let meta = align_up(core::mem::size_of::<Page>(), os);
    let _ = os::unprotect(base, os);
    let _ = os::unprotect(base.add(lead + meta), os);
    let size = (*page).map_size;
    if size > os {
        let _ = os::unprotect(base.add(size - os), os);
    }
}

use crate::secure::shuffle_usize;

/// Randomized free list (C `mi_page_free_list_extend_secure`, `MI_SECURE>=2`).
pub(crate) unsafe fn init_local_free(
    page: *mut Page,
    area: *mut u8,
    bsize: usize,
    capacity: usize,
) {
    #[cfg(kani)]
    const MAX_SHIFT: usize = 3; // 8 slices (sufficient for Kani's bounded page capacities)
    #[cfg(not(kani))]
    const MAX_SHIFT: usize = 6; // 64 slices (production)
    const MAX_SLICES: usize = 1usize << MAX_SHIFT;
    (*page).local_free = ptr::null_mut();
    if capacity == 0 || area.is_null() || bsize == 0 {
        return;
    }
    if capacity < 4 {
        let mut i = capacity;
        while i > 0 {
            i -= 1;
            let b = area.add(i * bsize) as *mut Block;
            block_set_next(page, b, (*page).local_free);
            (*page).local_free = b;
        }
        return;
    }
    let shift = ((usize::BITS as usize - 1) - (capacity.leading_zeros() as usize)).min(MAX_SHIFT);
    let slice_count = 1usize << shift;
    let slice_mask = slice_count - 1;
    let slice_extend = capacity >> shift;
    let mut blocks = [ptr::null_mut::<Block>(); MAX_SLICES];
    let mut counts = [0usize; MAX_SLICES];
    let mut i = 0;
    while i < slice_count {
        blocks[i] = area.add(i * slice_extend * bsize) as *mut Block;
        counts[i] = slice_extend;
        i += 1;
    }
    counts[slice_count - 1] += capacity & slice_mask;

    let mut rnd = (*page).key1 | 1;
    let mut current = rnd & slice_mask;
    counts[current] -= 1;
    let free_start = blocks[current];
    rnd = shuffle_usize(rnd);
    i = 1;
    while i < capacity {
        let round = i % PTR_SIZE;
        if round == 0 {
            rnd = shuffle_usize(rnd);
        }
        let mut next = (rnd >> (8 * round)) & (slice_count - 1);
        let mut tries = 0usize;
        while counts[next] == 0 && tries < slice_count {
            next = (next + 1) & (slice_count - 1);
            tries += 1;
        }
        counts[next] -= 1;
        let block = blocks[current];
        blocks[current] = (block as *mut u8).add(bsize) as *mut Block;
        block_set_next(page, block, blocks[next]);
        current = next;
        i += 1;
    }
    block_set_next(page, blocks[current], ptr::null_mut());
    (*page).local_free = free_start;
}

/// Allocate a page of `map_size` bytes holding equal `block_size` blocks.
///
/// Mapping: `[lead PROT_NONE][Page][mid PROT_NONE][blocks…][end PROT_NONE]`.
/// Registers every 64 KiB slice of `map_base..+map_size` in the page map.
pub unsafe fn create(block_size: usize, map_size: usize, arena: *mut Arena) -> *mut Page {
    let align = block_align(block_size);
    let (lead, meta, area_off) = meta_prefix(align);
    let tail = end_guard_size();
    let need = area_off.saturating_add(block_size).saturating_add(tail);
    let map_size = align_up(map_size.max(SLICE_SIZE).max(need), SLICE_SIZE);
    let (base, from_arena) = map_page_memory(map_size, SLICE_SIZE, arena);
    if base.is_null() {
        return ptr::null_mut();
    }
    if area_off.saturating_add(block_size).saturating_add(tail) > map_size {
        unmap_page_memory(base, map_size, from_arena);
        return ptr::null_mut();
    }
    let page = base.add(lead) as *mut Page;
    ptr::write_bytes(page as *mut u8, 0, core::mem::size_of::<Page>());
    let area = base.add(area_off);
    let capacity = layout::capacity(map_size, area_off, tail, block_size);
    if capacity == 0 {
        unmap_page_memory(base, map_size, from_arena);
        return ptr::null_mut();
    }

    #[cfg(not(kani))]
    let ent = crate::hw::hardware_entropy_u64();
    #[cfg(kani)]
    let ent = 0u64;
    (*page).init_fields(block_size, capacity as u32, area, base, map_size, ent);
    if from_arena {
        (*page).set_arena_from(arena);
    }
    init_local_free(page, area, block_size, capacity);
    install_meta_guards(base, lead, meta);
    install_end_guard(base, map_size);

    page_map::set_range(base, map_size, page);
    crate::stats::page_add();
    page
}

/// Dedicated huge/aligned allocation: one block covering `size` bytes (plus header).
///
/// C `MI_PAGE_SINGLETON`: objects `> MI_LARGE_MAX_OBJ_SIZE` or alignment
/// `> MI_PAGE_MAX_OVERALLOC_ALIGN` (64 KiB). `offset` is for `malloc_aligned_at`.
pub unsafe fn create_huge(
    size: usize,
    align: usize,
    offset: usize,
    arena: *mut Arena,
) -> *mut Page {
    let align = if align == 0 { 16 } else { align };
    if !align.is_power_of_two() {
        return ptr::null_mut();
    }
    // Over-allocate to the next power of two (min one 64 KiB slice) so
    // programs that `realloc` in small steps (kmod/xz grows a .ko 8 KiB
    // at a time) can stay in-place instead of mmap+copy+munmap each call.
    let need = size.max(16);
    let payload = align_up(
        need.checked_next_power_of_two()
            .unwrap_or(need)
            .max(SLICE_SIZE),
        SLICE_SIZE,
    );
    let (lead, meta, prefix) = meta_prefix(16);
    let tail = end_guard_size();
    let total = align_up(
        prefix
            .saturating_add(align)
            .saturating_add(payload)
            .saturating_add(tail),
        SLICE_SIZE.max(align.min(SLICE_SIZE * 16)),
    );
    let map_align = align.max(SLICE_SIZE);
    let (base, from_arena) = map_page_memory(total, map_align, arena);
    if base.is_null() {
        return ptr::null_mut();
    }
    let page = base.add(lead) as *mut Page;
    ptr::write_bytes(page as *mut u8, 0, core::mem::size_of::<Page>());
    let area0 = (base as usize) + prefix;
    let off = offset % align;
    let want = if off == 0 { 0 } else { align - off };
    let cur = area0 % align;
    let add = (want + align - cur) % align;
    let area = (area0 + add) as *mut u8;
    if (area as usize) + payload + tail > (base as usize) + total {
        unmap_page_memory(base, total, from_arena);
        return ptr::null_mut();
    }
    let area_end = (base as usize) + total - tail;
    let block_bytes = area_end.saturating_sub(area as usize);
    if block_bytes < need {
        unmap_page_memory(base, total, from_arena);
        return ptr::null_mut();
    }
    #[cfg(not(kani))]
    let ent = crate::hw::hardware_entropy_u64();
    #[cfg(kani)]
    let ent = 0u64;
    (*page).init_fields(block_bytes, 1, area, base, total, ent);
    (*page).local_free = area as *mut Block;
    if from_arena {
        (*page).set_arena_from(arena);
    } else {
        crate::stats::pages_os_allocated_add();
    }
    install_meta_guards(base, lead, meta);
    install_end_guard(base, total);
    page_map::set_range(base, total, page);
    crate::stats::page_add();
    page
}

/// After `MADV_DONTNEED` on an empty cached page, drop `local_free` (it
/// pointed into reset memory) and mark the page so the next pop rebuilds it.
pub unsafe fn after_purge(page: *mut Page) {
    if let Some(pg) = page.as_mut() {
        pg.after_purge_ref();
    }
}

/// Delayed purge of an empty, still-cached page (C arena `mi_arena_schedule_purge`
/// / `mi_arenas_try_purge`). The first call arms a deadline of
/// `purge_delay * arena_purge_mult` ms; a later call at or after it purges.
/// `force` (or a delay of 0) purges now; `purge_delay < 0` never purges.
/// Returns true if the page was purged.
pub unsafe fn try_purge_empty(page: *mut Page, force: bool) -> bool {
    if page.is_null()
        || (*page).used != 0
        || (*page).is_purged()
        || (*page).is_pinned()
        || (*page).capacity == 1
    {
        return false;
    }
    let n = ((*page).capacity as usize).saturating_mul((*page).block_size);
    if n < os::min_purge_size() {
        return false;
    }
    match os::purge_step(
        (*page).purge_expire,
        os::now_ms(),
        os::purge_delay_ms(),
        force,
    ) {
        os::PurgeStep::Never | os::PurgeStep::Wait => false,
        os::PurgeStep::Schedule(t) => {
            (*page).purge_expire = t;
            false
        }
        os::PurgeStep::Now => {
            let purged = os::purge((*page).area, n);
            if purged {
                after_purge(page);
            } else {
                (*page).purge_expire = 0;
            }
            purged
        }
    }
}

/// Commit a purged empty page and rebuild `local_free` (C re-extends after reset).
pub unsafe fn revive_purged(page: *mut Page) {
    let Some(pg) = page.as_mut() else {
        return;
    };
    let Some(n) = pg.revive_purged_bytes() else {
        return;
    };
    if n != 0 {
        os::reuse(pg.area, n);
    }
    let area = pg.area;
    let bs = pg.block_size;
    let cap = pg.capacity as usize;
    init_local_free(page, area, bs, cap);
    pg.set_purged(false);
}

/// Unmap the page: clear the page map, drop guard protection, `munmap` unless arena-backed.
pub unsafe fn destroy(page: *mut Page) {
    if page.is_null() {
        return;
    }
    unprotect_meta_guards(page);
    unguard(page);
    let from_arena = (*page).is_arena();
    let owner = (*page).heap.load(Ordering::Acquire);
    if !owner.is_null() {
        (*owner).stats.sub_page();
    }
    let base = (*page).map_base;
    let size = (*page).map_size;
    page_map::clear_range(base, size);
    crate::stats::page_sub();
    unmap_page_memory(base, size, from_arena);
}

/// Move `thread_free` onto `local_free` and subtract from `used` (C `_mi_page_free_collect`).
///
/// After this, `used` is the live count and `local_free` is the alloc list.
/// Aborts if the concurrent list is longer than `capacity` (corruption).
#[inline]
pub unsafe fn collect(page: *mut Page) {
    if page.is_null() {
        return;
    }
    let mut p = (*page).thread_free.swap(ptr::null_mut(), Ordering::AcqRel);
    let max = (*page).capacity.max((*page).used);
    let mut n = 0u32;
    while !p.is_null() {
        n += 1;
        if n > max {
            os::efault();
        }
        let next = block_next(page, p);
        block_set_next(page, p, (*page).local_free);
        (*page).local_free = p;
        p = next;
    }
    (*page).used = (*page).used.saturating_sub(n);
}

/// Pop one block from `local_free`. Huge pages (`capacity == 1`) return `area` once.
///
/// After the pop, `block.next` is cleared (C `mi_page_malloc_zero`: `block->next = 0`)
/// so the encoded free-list pointer is not leaked to the caller.
#[inline]
pub unsafe fn pop_local(page: *mut Page) -> *mut u8 {
    if (*page).is_purged() {
        revive_purged(page);
    }
    if (*page).capacity == 1 {
        if (*page).used != 0 || (*page).area.is_null() {
            return ptr::null_mut();
        }
        if (*page).local_free.is_null() {
            return ptr::null_mut();
        }
        (*page).local_free = ptr::null_mut();
        (*page).used = 1;
        let p = (*page).area;
        os::reuse(p, (*page).block_size);
        clear_block_next(p);
        return p;
    }
    let b = (*page).local_free;
    if b.is_null() {
        return ptr::null_mut();
    }
    (*page).local_free = block_next(page, b);
    (*page).used = (*page).used.saturating_add(1);
    let p = b as *mut u8;
    if (*page).used == 1 && (*page).purge_expire != 0 {
        // Page is live again: cancel any pending delayed purge.
        (*page).purge_expire = 0;
        let n = ((*page).capacity as usize).saturating_mul((*page).block_size);
        os::reuse((*page).area, n);
    }
    clear_block_next(p);
    debug_fill_from(
        p,
        (*page).debug_fill_preserve as usize,
        (*page).block_size.saturating_sub(PADDING_SIZE),
        DEBUG_UNINIT,
    );
    p
}

/// Non-blocking O(1) pop of a single block from `thread_free` for hard-RT
/// deterministic allocation paths.
///
/// # Safety
/// Caller must hold exclusive consumer ownership of `page` (e.g. `Heap::lock`),
/// guaranteeing no concurrent `collect` or other consumer can cause ABA.
#[inline]
pub unsafe fn pop_thread_free_one(page: *mut Page) -> *mut u8 {
    if page.is_null() {
        return ptr::null_mut();
    }
    for _ in 0..4 {
        let old = (*page).thread_free.load(Ordering::Acquire);
        if old.is_null() {
            return ptr::null_mut();
        }
        let next = block_next(page, old);
        if (*page)
            .thread_free
            .compare_exchange(old, next, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            let p = old as *mut u8;
            clear_block_next(p);
            return p;
        }
    }
    ptr::null_mut()
}

/// Owning-thread alloc fast path (C `mi_page_malloc` + `_mi_page_free_collect`).
///
/// Owner frees land on `local_free` and are popped directly here without
/// touching the atomic `thread_free`. Only when `local_free` is empty do we
/// swap in `thread_free` (C collects when `page->free == NULL`), so the
/// common malloc/free ping-pong does not pay an `AcqRel` swap per call.
#[inline]
pub unsafe fn pop_or_collect(page: *mut Page) -> *mut u8 {
    if page.is_null() {
        return ptr::null_mut();
    }
    let p = pop_local(page);
    if !p.is_null() {
        return p;
    }
    if (*page).thread_free.load(Ordering::Relaxed).is_null() {
        return ptr::null_mut();
    }
    collect(page);
    pop_local(page)
}

#[inline]
unsafe fn clear_block_next(p: *mut u8) {
    if !p.is_null() {
        (*(p as *mut Block)).next = 0;
    }
}

/// Owning-thread free: push onto `local_free` (C `mi_free_block_local`).
#[inline]
pub unsafe fn push_local(page: *mut Page, ptr: *mut u8) {
    if (*page).capacity == 1 {
        (*page).local_free = ptr as *mut Block;
        (*page).used = 0;
        return;
    }
    debug_fill_from(
        ptr,
        (*page).debug_fill_preserve as usize,
        (*page)
            .block_size
            .saturating_sub(PADDING_SIZE)
            .min(DEBUG_FILL_MAX),
        DEBUG_FREED,
    );
    let b = ptr as *mut Block;
    block_set_next(page, b, (*page).local_free);
    (*page).local_free = b;
    (*page).used = (*page).used.saturating_sub(1);
}

/// Other-thread free: lock-free push onto `thread_free` (C `mi_free_block_mt`).
#[inline]
pub unsafe fn push_thread_free(page: *mut Page, ptr: *mut u8) {
    debug_fill_from(
        ptr,
        (*page).debug_fill_preserve as usize,
        (*page)
            .block_size
            .saturating_sub(PADDING_SIZE)
            .min(DEBUG_FILL_MAX),
        DEBUG_FREED,
    );
    let b = ptr as *mut Block;
    loop {
        let old = (*page).thread_free.load(Ordering::Relaxed);
        block_set_next(page, b, old);
        #[cfg(any(kani, all(test, loom)))]
        let res =
            (*page)
                .thread_free
                .compare_exchange(old, b, Ordering::Release, Ordering::Relaxed);
        #[cfg(not(any(kani, all(test, loom))))]
        let res =
            (*page)
                .thread_free
                .compare_exchange_weak(old, b, Ordering::Release, Ordering::Relaxed);
        if res.is_ok() {
            break;
        }
    }
}

impl Page {
    /// Initialize per-page keys for pointer encoding (key1 is odd).
    pub fn init_keys_ref(&mut self, ent: u64) {
        let seq = KEY_SEQ.fetch_add(0x9E37, Ordering::Relaxed);
        let n = (seq ^ ent) as usize;
        let a = ptrx::addr(self as *const Page);
        self.key1 = a
            .wrapping_mul(0x9E37_79B9_7F4A_7C15u64 as usize)
            .wrapping_add(n)
            | 1;
        self.key2 = self.key1.rotate_left(13) ^ n.wrapping_mul(0xA076_1D64_78BD_642Fu64 as usize);
    }

    /// Initialize a freshly zeroed `Page` header (safe `&mut self` core).
    #[allow(clippy::too_many_arguments)]
    pub fn init_fields(
        &mut self,
        block_size: usize,
        capacity: u32,
        area: *mut u8,
        map_base: *mut u8,
        map_size: usize,
        ent: u64,
    ) {
        self.magic = PAGE_MAGIC;
        self.block_size = block_size;
        self.capacity = capacity;
        self.used = 0;
        self.local_free = ptr::null_mut();
        self.thread_free = AtomicPtr::new(ptr::null_mut());
        self.next = ptr::null_mut();
        self.prev = ptr::null_mut();
        self.heap = AtomicPtr::new(ptr::null_mut());
        self.area = area;
        self.map_base = map_base;
        self.map_size = map_size;
        self.flags = AtomicU32::new(0);
        self.init_keys_ref(ent);
    }

    /// True if `self` is under-utilized per `perc_threshold` (`0..=100`).
    #[inline]
    pub fn is_under_utilized_ref(&self, perc_threshold: usize) -> bool {
        if self.used == self.capacity || self.prev.is_null() {
            return false;
        }
        let cap = self.capacity as usize;
        if cap == 0 {
            return false;
        }
        if perc_threshold >= 100 {
            return true;
        }
        perc_threshold >= (100 * self.used as usize) / cap
    }

    /// True if `addr` lies within `[area, area + capacity * block_size)`.
    #[inline]
    pub fn contains_addr(&self, addr: usize) -> bool {
        let start = ptrx::addr(self.area);
        let len = (self.capacity as usize).saturating_mul(self.block_size);
        layout::in_range(start, len, addr)
    }

    /// Start address of the block containing `addr`, or `None`.
    #[inline]
    pub fn block_start_addr(&self, addr: usize) -> Option<usize> {
        let start = ptrx::addr(self.area);
        let bs = self.block_size;
        let len = (self.capacity as usize).saturating_mul(bs);
        layout::block_start(start, len, bs, addr)
    }

    /// True if `addr` is the exact start of a block in this page.
    #[inline]
    pub fn is_block_start_addr(&self, addr: usize) -> bool {
        let start = ptrx::addr(self.area);
        let bs = self.block_size;
        let len = (self.capacity as usize).saturating_mul(bs);
        layout::is_block_start(start, len, bs, addr)
    }

    /// Bytes charged to stats for this page (safe `&self` core).
    #[inline]
    pub fn stat_size_ref(&self, os_page: usize) -> usize {
        if self.is_guarded() {
            self.block_size.saturating_sub(os_page)
        } else {
            self.block_size
        }
    }

    /// Guarded-page usable size from `addr` (safe `&self` core).
    #[inline]
    pub fn guarded_usable_size_addr(&self, addr: usize, os_page: usize) -> usize {
        let bs = self.block_size;
        if bs <= os_page {
            return 0;
        }
        let guard = ptrx::addr(self.area) + bs - os_page;
        guard.saturating_sub(addr)
    }

    /// Safe `&self` decision for `realloc_is_in_place`.
    #[inline]
    pub fn realloc_is_in_place_ref(
        &self,
        usable: usize,
        newsize: usize,
        small_block_max: usize,
        supports_reset: bool,
        purge_delay: i64,
    ) -> bool {
        if newsize == 0 || newsize > usable {
            return false;
        }
        if !self.is_guarded()
            && newsize <= crate::alloc::SMALL_SIZE_MAX
            && self.block_size > small_block_max
        {
            return false;
        }
        if newsize >= usable - (usable / 8) {
            return true;
        }
        supports_reset
            && self.capacity == 1
            && !self.is_guarded()
            && !self.is_pinned()
            && self.block_size > crate::LARGE_MAX_OBJ_SIZE
            && newsize >= usable / 2
            && purge_delay >= 0
    }

    /// Safe `&self` range calculation for `shrink_in_place`.
    #[inline]
    pub fn shrink_in_place_range(
        &self,
        addr: usize,
        newsize: usize,
        usable: usize,
        ps: usize,
        supports_reset: bool,
        purge_delay: i64,
    ) -> Option<(usize, usize)> {
        if supports_reset
            && self.capacity == 1
            && !self.is_guarded()
            && !self.is_pinned()
            && self.block_size > crate::LARGE_MAX_OBJ_SIZE
            && newsize < usable
            && purge_delay >= 0
        {
            let tail_start = crate::align_up(addr.saturating_add(newsize), ps);
            let tail_end = addr.saturating_add(usable) & !(ps - 1);
            if tail_end > tail_start {
                return Some((tail_start, tail_end - tail_start));
            }
        }
        None
    }

    /// Mark page as purged after OS reset (safe `&mut self` core).
    #[inline]
    pub fn after_purge_ref(&mut self) {
        self.local_free = ptr::null_mut();
        self.purge_expire = 0;
        self.set_purged(true);
    }

    /// Safe `&self` eligibility check + byte span for `try_purge_empty`.
    #[inline]
    pub fn purge_candidate_bytes(&self) -> Option<usize> {
        if self.used != 0
            || self.is_purged()
            || self.is_pinned()
            || self.capacity == 1
            || self.area.is_null()
        {
            return None;
        }
        let n = (self.capacity as usize).saturating_mul(self.block_size);
        if n == 0 {
            None
        } else {
            Some(n)
        }
    }

    /// Safe `&self` byte span for `revive_purged`.
    #[inline]
    pub fn revive_purged_bytes(&self) -> Option<usize> {
        if !self.is_purged() {
            return None;
        }
        let n = (self.capacity as usize).saturating_mul(self.block_size);
        if !self.area.is_null() && n != 0 {
            Some(n)
        } else {
            Some(0)
        }
    }

    /// Safe `&self` trailing guard-page offset for `unguard`.
    #[inline]
    pub fn unguard_offset(&self, os_page: usize) -> Option<usize> {
        if !self.is_guarded() || self.block_size <= os_page || self.area.is_null() {
            return None;
        }
        Some(self.block_size - os_page)
    }
}

/// True if `ptr` lies in `[area, area + capacity * block_size)`.
///
/// Integer core: [`layout::in_range`] (Kani `in_range_block_start`).
#[inline]
pub unsafe fn contains(page: *mut Page, ptr: *const u8) -> bool {
    if page.is_null() || ptr.is_null() {
        return false;
    }
    (*page).contains_addr(ptrx::addr(ptr))
}

/// Block start containing `p` (C `_mi_page_ptr_unalign`).
///
/// Integer core: [`layout::block_start`].
#[inline]
pub unsafe fn block_start_of(page: *mut Page, ptr: *const u8) -> *mut u8 {
    if page.is_null() || ptr.is_null() {
        return ptr::null_mut();
    }
    let area = (*page).area;
    if area.is_null() {
        return ptr::null_mut();
    }
    let start = ptrx::addr(area);
    match (*page).block_start_addr(ptrx::addr(ptr)) {
        Some(a) => area.add(a - start),
        None => ptr::null_mut(),
    }
}

/// True if `ptr` is the start of a block (offset from `area` is a multiple of `block_size`).
///
/// Integer core: [`layout::is_block_start`].
#[inline]
pub unsafe fn is_block_start(page: *mut Page, ptr: *const u8) -> bool {
    if page.is_null() || ptr.is_null() {
        return false;
    }
    (*page).is_block_start_addr(ptrx::addr(ptr))
}

pub(crate) use crate::secure::encode_canary;
pub use crate::secure::{padded_need, request_size};

#[inline]
unsafe fn canary(page: *const Page, block: *mut u8) -> u32 {
    encode_canary(encode_ptr(page, block as *mut Block) as u32)
}

unsafe fn padding_ptr(page: *mut Page, block: *mut u8) -> *mut Padding {
    let bsize = (*page).block_size.saturating_sub(PADDING_SIZE);
    block.add(bsize) as *mut Padding
}

/// Write the `{canary, delta}` trailer when the caller already holds the live
/// block-aligned `page` returned by `malloc_bin`.
#[inline]
pub(crate) unsafe fn write_padding_on_page(page: *mut Page, p: *mut u8, user_size: usize) {
    if page.is_null() || p.is_null() || (*page).is_guarded() {
        return;
    }
    let Some((user, delta)) = crate::secure::padding_delta((*page).block_size, user_size) else {
        return;
    };
    let pad = padding_ptr(page, p);
    (*pad).canary = canary(page, p);
    (*pad).delta = delta as u32;
    if padding_check_bytes() && (*page).capacity != 1 && delta != 0 {
        let n = delta.min(crate::MAX_ALIGN_SIZE);
        mem::fill(p.add(user), DEBUG_PADDING, n);
    }
}

/// Write the `{canary, delta}` trailer after a successful allocation (C `_mi_padding`).
pub unsafe fn write_padding(p: *mut u8, user_size: usize) {
    if p.is_null() {
        return;
    }
    let page = page_map::get(p);
    if page.is_null() || (*page).magic != PAGE_MAGIC || (*page).is_guarded() {
        return;
    }
    if !is_block_start(page, p) {
        return;
    }
    write_padding_on_page(page, p, user_size);
}

/// Stamp padding on a freshly popped block. No-op on null (OOM).
pub unsafe fn finish_alloc(p: *mut u8, user_size: usize) -> *mut u8 {
    if !p.is_null() {
        write_padding(p, user_size);
    }
    p
}

/// Grow (or shrink) in the existing block if the size class / huge mapping
/// has room. Updates the padding trailer so `usable_size` stays exact.
/// Guarded objects only succeed when `newsize` already fits before the OS page.
pub unsafe fn try_realloc_in_place(p: *mut u8, newsize: usize) -> bool {
    if p.is_null() || newsize == 0 {
        return false;
    }
    let page = page_map::get(p);
    if page.is_null() || (*page).magic != PAGE_MAGIC {
        return false;
    }
    if (*page).is_guarded() {
        return usable_size(page, p) >= newsize;
    }
    if (*page).block_size < PADDING_SIZE || !is_block_start(page, p) {
        return false;
    }
    let bsize = (*page).block_size - PADDING_SIZE;
    let need = request_size(newsize);
    if need > bsize {
        return false;
    }
    write_padding(p, need);
    true
}

unsafe fn decode_padding(page: *mut Page, block: *mut u8) -> Option<(usize, usize)> {
    let pad = padding_ptr(page, block);
    crate::secure::decode_padding_fields(
        (*page).block_size,
        (*pad).canary,
        canary(page, block),
        (*pad).delta,
    )
}

/// Byte-precise usable size from `p` (remaining if `p` is an interior).
pub unsafe fn usable_size(page: *mut Page, p: *const u8) -> usize {
    if page.is_null() || p.is_null() || !contains(page, p) {
        return 0;
    }
    if (*page).is_guarded() {
        return (*page).guarded_usable_size_addr(ptrx::addr(p), os::page_size());
    }
    let block = block_start_of(page, p);
    if block.is_null() {
        return 0;
    }
    let full = match decode_padding(page, block) {
        Some((delta, bsize)) => bsize - delta,
        None => return 0,
    };
    let adjust = ptrx::addr(p) - ptrx::addr(block);
    full.saturating_sub(adjust)
}

/// Allocated block size for `p` (`mi_allocated_size`): the underlying size
/// class / block payload size (including padding), matching C `mi_allocated_size`.
pub unsafe fn allocated_size(page: *mut Page, p: *const u8) -> usize {
    if page.is_null() || p.is_null() || !contains(page, p) {
        return 0;
    }
    if (*page).is_guarded() {
        usable_size(page, p)
    } else {
        (*page).block_size
    }
}

/// Upstream C `mi_realloc_is_in_place`: keep a block in place only when
/// `newsize` fits and does not waste more than 1/8th of the block (or ≥ 1/2
/// for a huge singleton block whose tail can be reset), and never leave a
/// small request on a non-small page (so `mi_free_sized(p, newsize)` stays valid).
pub unsafe fn realloc_is_in_place(page: *mut Page, usable: usize, newsize: usize) -> bool {
    if page.is_null() {
        return false;
    }
    let small_block_max =
        crate::bin::good_size(crate::alloc::SMALL_SIZE_MAX).saturating_add(PADDING_SIZE);
    (*page).realloc_is_in_place_ref(
        usable,
        newsize,
        small_block_max,
        <os::HostMemory as os::BackingMemory>::SUPPORTS_RESET,
        crate::options::get(crate::options::OPTION_PURGE_DELAY),
    )
}

/// Reset OS pages in the unused tail of a huge singleton block shrunk in place.
pub unsafe fn shrink_in_place(page: *mut Page, p: *mut u8, newsize: usize, usable: usize) {
    if let Some(pg) = page.as_ref() {
        if let Some((tail_start, len)) = pg.shrink_in_place_range(
            ptrx::addr_mut(p),
            newsize,
            usable,
            os::page_size(),
            <os::HostMemory as os::BackingMemory>::SUPPORTS_RESET,
            crate::options::get(crate::options::OPTION_PURGE_DELAY),
        ) {
            os::reset(p.with_addr(tail_start), len);
        }
    }
}

/// Bytes charged to stats for this page (class / huge payload, not the user size).
#[inline]
pub unsafe fn stat_size(page: *mut Page) -> usize {
    if page.is_null() {
        return 0;
    }
    if !(*page).is_guarded() {
        return (*page).block_size;
    }
    (*page).stat_size_ref(os::page_size())
}

/// Combined single-pass `usable_size` + `check_free` for callers that already
/// validated `page` magic, `contains(page, p)`, and `is_block_start(page, p)`.
/// Returns `Some(user_size)` if the block may be recycled, or `None` on double-free
/// or corruption.
#[inline]
pub(crate) unsafe fn check_free_and_user(page: *mut Page, p: *mut u8) -> Option<usize> {
    if (*page).is_guarded() {
        let user = (*page).guarded_usable_size_addr(ptrx::addr(p), os::page_size());
        return Some(user);
    }
    if (*page).block_size < PADDING_SIZE {
        return None;
    }
    let bsize = (*page).block_size - PADDING_SIZE;
    let pad = padding_ptr(page, p);
    if (*pad).canary == CANARY_FREED {
        os::eagain();
        return None;
    }
    match decode_padding(page, p) {
        Some((delta, _)) => {
            let user = bsize - delta;
            if padding_check_bytes() && (*page).capacity != 1 && delta != 0 {
                let n = delta.min(crate::MAX_ALIGN_SIZE);
                if !mem::eq_filled(p.add(user), DEBUG_PADDING, n) {
                    os::efault_report();
                    return None;
                }
            }
            (*pad).canary = CANARY_FREED;
            Some(user)
        }
        None => {
            os::efault_report();
            None
        }
    }
}

/// Verify padding, mark the canary as freed, and report overflow / double-free.
/// Returns `false` if the block must not be recycled.
pub unsafe fn check_free(page: *mut Page, p: *mut u8) -> bool {
    if page.is_null() || p.is_null() {
        return false;
    }
    if (*page).is_guarded() {
        return true;
    }
    if !is_block_start(page, p) {
        return false;
    }
    if (*page).block_size < PADDING_SIZE {
        return false;
    }
    let bsize = (*page).block_size - PADDING_SIZE;
    let pad = padding_ptr(page, p);
    if (*pad).canary == CANARY_FREED {
        os::eagain();
        return false;
    }
    match decode_padding(page, p) {
        Some((delta, _)) => {
            if padding_check_bytes() && (*page).capacity != 1 && delta != 0 {
                let user = bsize - delta;
                let n = delta.min(crate::MAX_ALIGN_SIZE);
                if !mem::eq_filled(p.add(user), DEBUG_PADDING, n) {
                    os::efault_report();
                    return false;
                }
            }
            (*pad).canary = CANARY_FREED;
            true
        }
        None => {
            os::efault_report();
            false
        }
    }
}

/// Drop `PROT_NONE` on a guarded object's trailing OS page before `munmap`.
pub unsafe fn unguard(page: *mut Page) {
    let os = os::page_size();
    let Some(pg) = page.as_ref() else {
        return;
    };
    if let Some(off) = pg.unguard_offset(os) {
        os::unprotect(pg.area.add(off), os);
    }
}

/// Tag a huge page as a sampled guarded allocation and protect the last OS page.
/// Returns the user pointer placed immediately before the guard page.
pub unsafe fn arm_guarded(page: *mut Page, obj_size: usize) -> *mut u8 {
    if page.is_null() || (*page).area.is_null() {
        return ptr::null_mut();
    }
    let os = os::page_size();
    let bs = (*page).block_size;
    if bs
        < obj_size
            .saturating_add(os)
            .saturating_add(core::mem::size_of::<Block>())
    {
        return ptr::null_mut();
    }
    (*page).set_guarded();
    let area = (*page).area;
    (*(area as *mut Block)).next = BLOCK_TAG_GUARDED;
    let guard = area.add(bs - os);
    let _ = os::protect(guard, os);
    let p = guard.sub(obj_size);
    if ptrx::addr(p) < ptrx::addr(area) + core::mem::size_of::<Block>() {
        os::unprotect(guard, os);
        return ptr::null_mut();
    }
    p
}
