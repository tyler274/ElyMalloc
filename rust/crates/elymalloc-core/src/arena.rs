//! Reserved OS regions (C `arena.c`).
//!
//! C arenas use an atomic bitmap of 64 KiB slices and are shared across
//! threads. This rewrite bump-allocates from an exclusive arena when a heap
//! is created with [`heap_new_in_arena`](crate::heap_new_in_arena); otherwise
//! pages call `mmap` directly. Adopted mappings (`manage`) are not `munmap`'d.
//!
//! Arenas are process-shared metadata; the bump is atomic. Slice alignment
//! is required so the page map can key each 64 KiB.

use crate::layout;
use crate::os;
use crate::spin::SpinLock;
use crate::sync::{
    AtomicBool as QuotaAtomicBool, AtomicU64 as QuotaAtomicU64, AtomicUsize as QuotaAtomicUsize,
    Ordering as SyncOrdering,
};
use crate::{align_up, SLICE_SIZE};
use core::ptr;
use core::sync::atomic::{AtomicPtr, Ordering};

pub const ARENA_MAGIC: u32 = 0x4D494152; // 'MIAR'
pub const ARENA_MIN_SIZE: usize = 32 * 1024 * 1024;
pub const ARENA_MIN_ALIGN: usize = SLICE_SIZE;

/// Partition budget and growth policy for an isolated [`Arena`] (RT-M3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ArenaConfig {
    /// Hard upper bound on live slab bytes allocated from this arena.
    /// `usize::MAX` disables the byte cap (bounded only by arena capacity).
    pub max_bytes: usize,
    /// When `true`, runtime allocation paths refuse to carve new pages from
    /// the arena/OS backend (only slabs pre-warmed via `prewarm_slabs` may
    /// serve allocations).
    pub no_grow: bool,
}

impl ArenaConfig {
    /// Unlimited byte quota with dynamic slice growth enabled.
    #[inline]
    pub const fn unlimited() -> Self {
        Self {
            max_bytes: usize::MAX,
            no_grow: false,
        }
    }

    /// INTEGRITY-style partitioned byte quota with dynamic slice growth from
    /// the arena's backing buffer up to `max_bytes`.
    #[inline]
    pub const fn partition(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            no_grow: false,
        }
    }

    /// Hard-RT partition configuration: hard `max_bytes` quota + `no_grow`
    /// enforced after `prewarm_slabs()`.
    #[inline]
    pub const fn hard_rt(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            no_grow: true,
        }
    }
}

impl Default for ArenaConfig {
    #[inline]
    fn default() -> Self {
        Self::unlimited()
    }
}

/// Per-arena health and quota telemetry snapshot for Elysia-RT Health Monitor.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ArenaStats {
    /// Current live bytes charged against this arena's quota.
    pub live_bytes: usize,
    /// High-water mark of `live_bytes` observed over the arena's lifetime.
    pub peak_bytes: usize,
    /// Total successful allocations charged to this arena.
    pub alloc_count: u64,
    /// Total allocations rejected due to `max_bytes` quota or `no_grow`.
    pub quota_rejections: u64,
}

/// Lock-free atomic hard-quota and telemetry tracker embedded in [`Arena`].
///
/// Guarantees `live_bytes <= max_bytes` and `peak_bytes <= max_bytes` across
/// concurrent threads/CPUs without blocking or allocating.
#[repr(C)]
pub struct ArenaQuota {
    max_bytes: QuotaAtomicUsize,
    no_grow: QuotaAtomicBool,
    live_bytes: QuotaAtomicUsize,
    peak_bytes: QuotaAtomicUsize,
    alloc_count: QuotaAtomicU64,
    quota_rejections: QuotaAtomicU64,
}

impl ArenaQuota {
    /// Construct a new quota tracker for `config`.
    #[cfg(not(all(test, loom)))]
    #[inline]
    pub const fn new(config: ArenaConfig) -> Self {
        Self {
            max_bytes: QuotaAtomicUsize::new(config.max_bytes),
            no_grow: QuotaAtomicBool::new(config.no_grow),
            live_bytes: QuotaAtomicUsize::new(0),
            peak_bytes: QuotaAtomicUsize::new(0),
            alloc_count: QuotaAtomicU64::new(0),
            quota_rejections: QuotaAtomicU64::new(0),
        }
    }

    /// Construct a new Loom-instrumented quota tracker for `config`.
    #[cfg(all(test, loom))]
    #[inline]
    pub fn new(config: ArenaConfig) -> Self {
        Self {
            max_bytes: QuotaAtomicUsize::new(config.max_bytes),
            no_grow: QuotaAtomicBool::new(config.no_grow),
            live_bytes: QuotaAtomicUsize::new(0),
            peak_bytes: QuotaAtomicUsize::new(0),
            alloc_count: QuotaAtomicU64::new(0),
            quota_rejections: QuotaAtomicU64::new(0),
        }
    }

    /// Active [`ArenaConfig`] snapshot.
    #[inline]
    pub fn config(&self) -> ArenaConfig {
        ArenaConfig {
            max_bytes: self.max_bytes.load(Ordering::Acquire),
            no_grow: self.no_grow.load(Ordering::Acquire),
        }
    }

    /// Configured hard byte limit.
    #[inline]
    pub fn max_bytes(&self) -> usize {
        self.max_bytes.load(Ordering::Acquire)
    }

    /// True if dynamic page growth is disallowed (`no_grow`).
    #[inline]
    pub fn is_no_grow(&self) -> bool {
        self.no_grow.load(Ordering::Acquire)
    }

    /// Update `max_bytes` and `no_grow` policy atomically.
    #[inline]
    pub fn configure(&self, config: ArenaConfig) {
        self.max_bytes.store(config.max_bytes, Ordering::Release);
        self.no_grow.store(config.no_grow, Ordering::Release);
    }

    /// Update `no_grow` policy (e.g. arming `no_grow = true` after init-time prewarm).
    #[inline]
    pub fn set_no_grow(&self, no_grow: bool) {
        self.no_grow.store(no_grow, Ordering::Release);
    }

    /// Atomically charge `bytes` against `max_bytes`.
    ///
    /// Returns `true` and updates `live_bytes`, `peak_bytes`, and `alloc_count`
    /// if `live_bytes + bytes <= max_bytes`. On overflow or quota exceedance,
    /// increments `quota_rejections`, leaves `live_bytes` unchanged, and
    /// returns `false` (fail-closed).
    #[inline]
    pub fn try_charge(&self, bytes: usize) -> bool {
        let max = self.max_bytes.load(Ordering::Acquire);
        #[cfg(kani)]
        {
            let cur = self.live_bytes.load(Ordering::Relaxed);
            let Some(next) = cur.checked_add(bytes) else {
                self.quota_rejections.fetch_add(1, Ordering::Relaxed);
                return false;
            };
            if next > max {
                self.quota_rejections.fetch_add(1, Ordering::Relaxed);
                return false;
            }
            self.live_bytes.store(next, Ordering::Release);
            self.alloc_count.fetch_add(1, Ordering::Relaxed);
            self.peak_bytes.fetch_max(next, Ordering::AcqRel);
            return true;
        }
        #[cfg(not(kani))]
        {
            let mut cur = self.live_bytes.load(Ordering::Relaxed);
            loop {
                let Some(next) = cur.checked_add(bytes) else {
                    self.quota_rejections.fetch_add(1, Ordering::Relaxed);
                    return false;
                };
                if next > max {
                    self.quota_rejections.fetch_add(1, Ordering::Relaxed);
                    return false;
                }
                #[cfg(all(test, loom))]
                let res = self.live_bytes.compare_exchange(
                    cur,
                    next,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
                #[cfg(not(all(test, loom)))]
                let res = self.live_bytes.compare_exchange_weak(
                    cur,
                    next,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
                match res {
                    Ok(_) => {
                        self.alloc_count.fetch_add(1, Ordering::Relaxed);
                        #[cfg(all(test, loom))]
                        {
                            let mut p = self.peak_bytes.load(Ordering::Relaxed);
                            while next > p {
                                match self.peak_bytes.compare_exchange(
                                    p,
                                    next,
                                    Ordering::AcqRel,
                                    Ordering::Acquire,
                                ) {
                                    Ok(_) => break,
                                    Err(actual) => p = actual,
                                }
                            }
                        }
                        #[cfg(not(all(test, loom)))]
                        self.peak_bytes.fetch_max(next, Ordering::AcqRel);
                        return true;
                    }
                    Err(actual) => cur = actual,
                }
            }
        }
    }

    /// Credit back `bytes` when an allocation is freed or rolled back.
    #[inline]
    pub fn release(&self, bytes: usize) {
        let _ = self.release_checked(bytes);
    }

    /// Credit back up to `bytes` from `live_bytes` and return the exact number
    /// of bytes actually subtracted (`cur - next`).
    ///
    /// Returning the exact delta prevents double-crediting a parent/global
    /// budget when `release` races with `reset_live_bytes`.
    #[inline]
    pub fn release_checked(&self, bytes: usize) -> usize {
        if bytes == 0 {
            return 0;
        }
        #[cfg(kani)]
        {
            let cur = self.live_bytes.load(Ordering::Relaxed);
            let next = cur.saturating_sub(bytes);
            self.live_bytes.store(next, Ordering::Release);
            return cur - next;
        }
        #[cfg(not(kani))]
        {
            let mut cur = self.live_bytes.load(Ordering::Relaxed);
            loop {
                let next = cur.saturating_sub(bytes);
                #[cfg(all(test, loom))]
                let res = self.live_bytes.compare_exchange(
                    cur,
                    next,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
                #[cfg(not(all(test, loom)))]
                let res = self.live_bytes.compare_exchange_weak(
                    cur,
                    next,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
                match res {
                    Ok(_) => return cur - next,
                    Err(actual) => cur = actual,
                }
            }
        }
    }

    /// Roll back a previously charged allocation that failed downstream (e.g.
    /// `no_grow` or backing exhaustion) without counting it as a completed
    /// allocation, while recording a rejection when requested.
    #[inline]
    pub fn rollback_charge(&self, bytes: usize, count_rejection: bool) {
        let _ = self.rollback_charge_checked(bytes, count_rejection);
    }

    /// Roll back a previously charged allocation and return the exact number of
    /// bytes actually subtracted from `live_bytes` (`cur - next`).
    #[inline]
    pub fn rollback_charge_checked(&self, bytes: usize, count_rejection: bool) -> usize {
        let released = self.release_checked(bytes);
        #[cfg(kani)]
        {
            let cur = self.alloc_count.load(Ordering::Relaxed);
            let next = cur.saturating_sub(1);
            self.alloc_count.store(next, Ordering::Release);
        }
        #[cfg(not(kani))]
        {
            let mut cur = self.alloc_count.load(Ordering::Relaxed);
            loop {
                let next = cur.saturating_sub(1);
                #[cfg(all(test, loom))]
                let res = self.alloc_count.compare_exchange(
                    cur,
                    next,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
                #[cfg(not(all(test, loom)))]
                let res = self.alloc_count.compare_exchange_weak(
                    cur,
                    next,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
                match res {
                    Ok(_) => break,
                    Err(actual) => cur = actual,
                }
            }
        }
        if count_rejection {
            self.quota_rejections.fetch_add(1, Ordering::Relaxed);
        }
        released
    }

    /// Increment `quota_rejections` (e.g. `no_grow` page growth rejection).
    #[inline]
    pub fn record_rejection(&self) {
        self.quota_rejections.fetch_add(1, Ordering::Relaxed);
    }

    /// Snapshot telemetry counters for health monitoring.
    #[inline]
    pub fn stats(&self) -> ArenaStats {
        ArenaStats {
            live_bytes: self.live_bytes.load(Ordering::Acquire),
            peak_bytes: self.peak_bytes.load(Ordering::Acquire),
            alloc_count: self.alloc_count.load(Ordering::Acquire),
            quota_rejections: self.quota_rejections.load(Ordering::Acquire),
        }
    }

    /// Zero `live_bytes` on partition warm-restart / teardown while preserving
    /// cumulative `peak_bytes`, `alloc_count`, and `quota_rejections` for
    /// Elysia-RT Health Monitor auditability (RT-M6.4).
    ///
    /// Returns the previous `live_bytes` count that was reclaimed.
    #[inline]
    pub fn reset_live_bytes(&self) -> usize {
        self.live_bytes.swap(0, Ordering::AcqRel)
    }

    /// Roll `live_bytes` back to a previously captured `SafeResumeCheckpoint`
    /// budget without ever increasing `live_bytes` or exceeding `max_bytes`.
    ///
    /// Returns the number of bytes reclaimed (`prev_live - new_live`).
    #[inline]
    pub fn rollback_to_checkpoint(&self, checkpoint_live_bytes: usize) -> usize {
        let max = self.max_bytes.load(Ordering::Acquire);
        let cap = checkpoint_live_bytes.min(max);
        #[cfg(kani)]
        {
            let cur = self.live_bytes.load(Ordering::Relaxed);
            let next = cur.min(cap);
            if next == cur {
                return 0;
            }
            self.live_bytes.store(next, Ordering::Release);
            cur - next
        }
        #[cfg(not(kani))]
        {
            let mut cur = self.live_bytes.load(Ordering::Relaxed);
            loop {
                let next = cur.min(cap);
                if next == cur {
                    return 0;
                }
                #[cfg(all(test, loom))]
                let res = self.live_bytes.compare_exchange(
                    cur,
                    next,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
                #[cfg(not(all(test, loom)))]
                let res = self.live_bytes.compare_exchange_weak(
                    cur,
                    next,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
                match res {
                    Ok(_) => return cur - next,
                    Err(actual) => cur = actual,
                }
            }
        }
    }

    /// Reset all quota and telemetry counters (`live_bytes`, `peak_bytes`,
    /// `alloc_count`, `quota_rejections`) to zero for cold `RestartPartition`,
    /// returning the pre-reset [`ArenaStats`] snapshot (RT-M6.4).
    #[inline]
    pub fn reset_arena_stats(&self) -> ArenaStats {
        let prev = self.stats();
        self.live_bytes.store(0, Ordering::Release);
        self.peak_bytes.store(0, Ordering::Release);
        self.alloc_count.store(0, Ordering::Release);
        self.quota_rejections.store(0, Ordering::Release);
        prev
    }
}

/// Fixed OS reservation from which exclusive heaps take slices.
#[repr(C)]
pub struct Arena {
    pub magic: u32,
    /// Heaps created in this arena must not fall back to OS `mmap`.
    pub exclusive: bool,
    pub committed: bool,
    /// True if we `mmap`'d `base` and should `munmap` on destroy.
    pub owned: bool,
    pub base: *mut u8,
    pub size: usize,
    pub subproc: *mut crate::subproc::Subproc,
    pub numa_node: i32,
    bump: QuotaAtomicUsize,
    next: *mut Arena,
    /// Backed by explicit large/huge OS pages (`MAP_HUGETLB`): pinned, never
    /// purged (C `memid.is_pinned`).
    pub is_large: bool,
    /// Per-arena hard byte quota, `no_grow` flag, and telemetry counters.
    pub quota: ArenaQuota,
}

static LOCK: SpinLock = SpinLock::new();
static LIST: AtomicPtr<Arena> = AtomicPtr::new(ptr::null_mut());
static mut META_BUMP: *mut u8 = ptr::null_mut();
static mut META_END: *mut u8 = ptr::null_mut();

const META_CHUNK: usize = 64 * 1024;

unsafe fn meta_alloc() -> *mut Arena {
    let _g = LOCK.lock();
    let need = core::mem::size_of::<Arena>();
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
    let a = META_BUMP as *mut Arena;
    META_BUMP = META_BUMP.add(need);
    ptr::write_bytes(a as *mut u8, 0, need);
    a
}

#[inline]
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub fn is_valid(a: *const Arena) -> bool {
    // SAFETY: Caller passes a null or valid `Arena` metadata pointer; we check
    // non-null before reading the `magic` tag.
    !a.is_null() && unsafe { (*a).magic == ARENA_MAGIC }
}

/// `mi_reserve_os_memory_ex`: `mmap` a new owned arena.
///
/// With `allow_large` and `commit` (C forces `allow_large=false` when not
/// committing), a 2 MiB-multiple reservation first tries explicit large OS
/// pages (`MAP_HUGETLB`) when `allow_large_os_pages` is set, then falls back to
/// a normal map advised with `MADV_HUGEPAGE` when `allow_thp` is non-zero
/// (C `unix_mmap`).
pub unsafe fn reserve(size: usize, commit: bool, allow_large: bool, exclusive: bool) -> *mut Arena {
    reserve_with_config(
        size,
        commit,
        allow_large,
        exclusive,
        ArenaConfig::unlimited(),
    )
}

/// Reserve a new OS-owned arena with an explicit [`ArenaConfig`] partition
/// quota and `no_grow` policy (RT-M3).
pub unsafe fn reserve_with_config(
    size: usize,
    commit: bool,
    allow_large: bool,
    exclusive: bool,
    config: ArenaConfig,
) -> *mut Arena {
    Arena::reserve_with_config_safe(size, commit, allow_large, exclusive, config)
}

/// `mi_reserve_huge_os_pages_at_ex`: `pages` huge (1 GiB) OS pages bound to
/// `numa_node` (`-1` = any; otherwise taken modulo the node count, as in C).
///
/// Tries 1 GiB hugetlb pages, then 2 MiB ones (C `unix_mmap` large-only path).
/// Returns `Err(ENOMEM)` when the OS has no huge pages, like C: there is no
/// silent fallback to normal pages. One contiguous `mmap` means `timeout_ms`
/// has nothing to bound (C uses it between per-page maps).
pub unsafe fn reserve_huge_os_pages_at(
    pages: usize,
    numa_node: i32,
    _timeout_ms: usize,
    exclusive: bool,
) -> Result<*mut Arena, i32> {
    Arena::reserve_huge_os_pages_at_safe(pages, numa_node, exclusive)
}

/// `mi_reserve_huge_os_pages_interleave`: spread `pages` over `numa_nodes`
/// (0 = detected count) like C, stopping at the first error.
pub unsafe fn reserve_huge_os_pages_interleave(
    pages: usize,
    numa_nodes: usize,
    timeout_ms: usize,
) -> i32 {
    if pages == 0 {
        return 0;
    }
    let count = if numa_nodes > 0 && numa_nodes <= i32::MAX as usize {
        numa_nodes
    } else {
        os::numa_node_count()
    }
    .max(1);
    let per = pages / count;
    let rem = pages % count;
    let timeout_per = if timeout_ms == 0 {
        0
    } else {
        timeout_ms / count + 50
    };
    let mut left = pages;
    let mut node = 0usize;
    while node < count && left > 0 {
        let n = per + usize::from(node < rem);
        if let Err(e) = reserve_huge_os_pages_at(n, node as i32, timeout_per, false) {
            return e;
        }
        left = left.saturating_sub(n);
        node += 1;
    }
    0
}

/// Fill arena metadata for a mapping we own and publish it.
unsafe fn register(
    base: *mut u8,
    size: usize,
    commit: bool,
    exclusive: bool,
    owned: bool,
    numa_node: i32,
    is_large: bool,
) -> *mut Arena {
    register_with_config(
        base,
        size,
        commit,
        exclusive,
        owned,
        numa_node,
        is_large,
        ArenaConfig::unlimited(),
    )
}

#[allow(clippy::too_many_arguments)]
unsafe fn register_with_config(
    base: *mut u8,
    size: usize,
    commit: bool,
    exclusive: bool,
    owned: bool,
    numa_node: i32,
    is_large: bool,
    config: ArenaConfig,
) -> *mut Arena {
    let a = meta_alloc();
    if a.is_null() {
        return ptr::null_mut();
    }
    (*a).magic = ARENA_MAGIC;
    (*a).exclusive = exclusive;
    (*a).committed = commit;
    (*a).owned = owned;
    (*a).base = base;
    (*a).size = size;
    (*a).subproc = crate::subproc::current_ptr();
    (*a).numa_node = numa_node;
    (*a).is_large = is_large;
    (*a).bump = QuotaAtomicUsize::new(0);
    (*a).quota = ArenaQuota::new(config);
    crate::stats::arena_add();
    loop {
        let old = LIST.load(Ordering::Acquire);
        (*a).next = old;
        if LIST
            .compare_exchange_weak(old, a, Ordering::Release, Ordering::Relaxed)
            .is_ok()
        {
            break;
        }
    }
    a
}

impl Arena {
    /// Safe `&self` core for `reserve_with_config`.
    fn reserve_with_config_safe(
        size: usize,
        commit: bool,
        allow_large: bool,
        exclusive: bool,
        config: ArenaConfig,
    ) -> *mut Arena {
        crate::init();
        if size == 0 {
            return ptr::null_mut();
        }
        let size = align_up(size.max(SLICE_SIZE), SLICE_SIZE);
        let allow_large = allow_large && commit;
        let large_fit = size.is_multiple_of(os::LARGE_OS_PAGE_SIZE);
        if allow_large
            && large_fit
            && crate::options::is_enabled(crate::options::OPTION_ALLOW_LARGE_OS_PAGES)
        {
            // SAFETY: `size` is non-zero and `SLICE_SIZE`-aligned.
            let p = unsafe { os::mmap_large(size, false, false) };
            if !p.is_null() {
                let map_guard =
                    crate::allocator::DropGuard::new(p, |ptr| unsafe { os::munmap(ptr, size) });
                // SAFETY: `p` is a freshly committed large mapping of `size` bytes.
                let a = unsafe {
                    register_with_config(p, size, true, exclusive, true, -1, true, config)
                };
                if a.is_null() {
                    os::enomem();
                    return ptr::null_mut();
                }
                let _ = crate::allocator::DropGuard::dismiss(map_guard);
                return a;
            }
        }
        let extra = if commit { 0 } else { os::MAP_NORESERVE };
        let prot = if commit {
            os::PROT_READ | os::PROT_WRITE
        } else {
            os::PROT_NONE
        };
        let Some(map) = os::Mapping::aligned_prot(size, SLICE_SIZE, prot, extra) else {
            os::enomem();
            return ptr::null_mut();
        };
        if allow_large && large_fit && crate::options::is_enabled(crate::options::OPTION_ALLOW_THP)
        {
            // SAFETY: `map` is valid for `size` bytes.
            unsafe {
                let _ = os::advise_hugepage(map.as_ptr(), size);
            }
        }
        // SAFETY: `map` is valid for `size` bytes and leaked on success.
        let a = unsafe {
            register_with_config(
                map.as_ptr(),
                size,
                commit,
                exclusive,
                true,
                -1,
                false,
                config,
            )
        };
        if a.is_null() {
            os::enomem();
            return ptr::null_mut();
        }
        let _ = map.leak();
        a
    }

    /// Safe core for `reserve_huge_os_pages_at`.
    fn reserve_huge_os_pages_at_safe(
        pages: usize,
        numa_node: i32,
        exclusive: bool,
    ) -> Result<*mut Arena, i32> {
        crate::init();
        if pages == 0 {
            return Ok(ptr::null_mut());
        }
        let mut node = if numa_node < -1 { -1 } else { numa_node };
        if node >= 0 {
            node = (node as usize % os::numa_node_count().max(1)) as i32;
        }
        let Some(size) = pages.checked_mul(os::HUGE_OS_PAGE_SIZE) else {
            return Err(os::ENOMEM);
        };
        // SAFETY: `size` is a non-zero multiple of `HUGE_OS_PAGE_SIZE`.
        let p = unsafe { os::mmap_large(size, true, true) };
        if p.is_null() {
            return Err(os::ENOMEM);
        }
        let map_guard = crate::allocator::DropGuard::new(p, |ptr| unsafe { os::munmap(ptr, size) });
        if node >= 0 {
            // SAFETY: `p` is valid for `size` bytes.
            unsafe {
                let _ = os::bind_numa_preferred(p, size, node);
            }
        }
        // SAFETY: `p` is a freshly committed huge mapping of `size` bytes.
        let a = unsafe { register(p, size, true, exclusive, true, node, true) };
        if a.is_null() {
            return Err(os::ENOMEM);
        }
        let _ = crate::allocator::DropGuard::dismiss(map_guard);
        Ok(a)
    }

    /// Safe `&self` slice bump allocation returning `(aligned_offset, aligned_size)`.
    #[inline]
    pub fn try_bump_offset(
        &self,
        size: usize,
        align: usize,
        min_slice: usize,
    ) -> Option<(usize, usize)> {
        if self.magic != ARENA_MAGIC || size == 0 {
            return None;
        }
        let align = align.max(1);
        if !align.is_power_of_two() {
            return None;
        }
        let size = crate::checked_align_up(size, min_slice)?;
        loop {
            let pos = self.bump.load(SyncOrdering::Relaxed);
            let (aligned, new_pos) = layout::arena_bump_next(pos, size, align, self.size)?;
            #[cfg(any(kani, all(test, loom)))]
            let res = self.bump.compare_exchange(
                pos,
                new_pos,
                SyncOrdering::AcqRel,
                SyncOrdering::Relaxed,
            );
            #[cfg(not(any(kani, all(test, loom))))]
            let res = self.bump.compare_exchange_weak(
                pos,
                new_pos,
                SyncOrdering::AcqRel,
                SyncOrdering::Relaxed,
            );
            if res.is_ok() {
                return Some((aligned, size));
            }
        }
    }

    /// Construct a minimal standalone `Arena` for Loom SMP testing of [`Self::try_bump_offset`].
    #[cfg(all(test, loom))]
    pub(crate) fn new_loom_test(size: usize) -> Self {
        Self {
            magic: ARENA_MAGIC,
            exclusive: true,
            committed: true,
            owned: false,
            base: ptr::null_mut(),
            size,
            subproc: ptr::null_mut(),
            numa_node: -1,
            bump: QuotaAtomicUsize::new(0),
            next: ptr::null_mut(),
            is_large: false,
            quota: ArenaQuota::new(ArenaConfig::unlimited()),
        }
    }

    /// Bytes carved so far from this arena's slice bump cursor.
    #[inline]
    pub fn bump_offset_ref(&self) -> usize {
        self.bump.load(SyncOrdering::Acquire)
    }

    /// Telemetry snapshot for this arena.
    #[inline]
    pub fn stats_ref(&self) -> ArenaStats {
        self.quota.stats()
    }

    /// Reset all quota/telemetry counters on this arena.
    #[inline]
    pub fn reset_arena_stats_ref(&self) -> ArenaStats {
        self.quota.reset_arena_stats()
    }

    /// Reset this arena's slice bump cursor back to `0`.
    #[inline]
    pub fn reset_bump_ref(&self) {
        self.bump.store(0, SyncOrdering::Release);
    }
}

/// Bump-allocate `size` bytes at `align` from `arena`. Both must be slice-aligned
/// in practice so the page map can key off 64 KiB slices.
pub unsafe fn alloc(arena: *mut Arena, size: usize, align: usize) -> *mut u8 {
    if !is_valid(arena) {
        return ptr::null_mut();
    }
    let a = &*arena;
    let Some((aligned, size)) = a.try_bump_offset(size, align, SLICE_SIZE.max(os::page_size()))
    else {
        return ptr::null_mut();
    };
    let p = a.base.add(aligned);
    if !a.committed {
        let _ = os::commit(p, size);
        crate::stats::commit_add(size);
    }
    p
}

/// True if `p` lies in `[base, base+size)`.
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub fn contains(arena: *const Arena, p: *const u8) -> bool {
    if !is_valid(arena) || p.is_null() {
        return false;
    }
    // SAFETY: `is_valid(arena)` confirmed `arena` is non-null with `ARENA_MAGIC`.
    unsafe {
        let b = crate::ptrx::addr((*arena).base);
        layout::in_range(b, (*arena).size, crate::ptrx::addr(p))
    }
}

/// Base pointer and size (`mi_arena_area`).
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub fn area(arena: *const Arena, size_out: *mut usize) -> *mut u8 {
    if !is_valid(arena) {
        if !size_out.is_null() {
            // SAFETY: Caller provided a non-null `size_out` out-parameter.
            unsafe {
                *size_out = 0;
            }
        }
        return ptr::null_mut();
    }
    // SAFETY: `is_valid(arena)` confirmed `arena` is valid; `size_out` is checked non-null.
    unsafe {
        if !size_out.is_null() {
            *size_out = (*arena).size;
        }
        (*arena).base
    }
}

/// Bytes carved so far from `arena`'s slice bump cursor.
///
/// # Safety
/// `arena` must be null or point to a valid [`Arena`] metadata record.
pub unsafe fn bump_offset(arena: *const Arena) -> usize {
    if !is_valid(arena) {
        return 0;
    }
    (*arena).bump_offset_ref()
}

/// Telemetry snapshot for `arena` (zeros if `arena` is invalid).
///
/// # Safety
/// `arena` must be null or point to a valid [`Arena`] metadata record.
pub unsafe fn stats(arena: *const Arena) -> ArenaStats {
    if !is_valid(arena) {
        return ArenaStats::default();
    }
    (*arena).stats_ref()
}

/// Reset all quota/telemetry counters on `arena`, returning the prior snapshot.
pub unsafe fn reset_arena_stats(arena: *mut Arena) -> ArenaStats {
    if !is_valid(arena) {
        return ArenaStats::default();
    }
    (*arena).reset_arena_stats_ref()
}

/// Reset `arena`'s slice bump cursor back to `0` after all pages carved from it
/// have been destroyed (used by RT-M6.4 `RestartPartition`).
///
/// # Safety
/// No live `Page` or `page_map` entry may still reference memory in `arena`.
pub unsafe fn reset_bump(arena: *mut Arena) {
    if is_valid(arena) {
        (*arena).reset_bump_ref();
    }
}

/// Adopt an existing mapping as an arena (does not take ownership / munmap it).
pub unsafe fn manage(
    start: *mut u8,
    size: usize,
    is_committed: bool,
    is_pinned: bool,
    is_zero: bool,
    numa_node: i32,
    exclusive: bool,
) -> *mut Arena {
    manage_with_config(
        start,
        size,
        is_committed,
        is_pinned,
        is_zero,
        numa_node,
        exclusive,
        ArenaConfig::unlimited(),
    )
}

/// Adopt an existing mapping as an arena with an explicit [`ArenaConfig`]
/// partition quota and `no_grow` policy (RT-M3).
#[allow(clippy::too_many_arguments)]
pub unsafe fn manage_with_config(
    start: *mut u8,
    size: usize,
    is_committed: bool,
    _is_pinned: bool,
    _is_zero: bool,
    numa_node: i32,
    exclusive: bool,
    config: ArenaConfig,
) -> *mut Arena {
    crate::init();
    if start.is_null() {
        return ptr::null_mut();
    }
    let Some((skip, usable)) = layout::manage_aligned_span(start.addr(), size, SLICE_SIZE) else {
        return ptr::null_mut();
    };
    let a = meta_alloc();
    if a.is_null() {
        return ptr::null_mut();
    }
    (*a).magic = ARENA_MAGIC;
    (*a).exclusive = exclusive;
    (*a).committed = is_committed;
    (*a).owned = false;
    (*a).base = start.add(skip);
    (*a).size = usable;
    (*a).subproc = crate::subproc::current_ptr();
    (*a).numa_node = if numa_node < 0 { -1 } else { numa_node };
    (*a).bump = QuotaAtomicUsize::new(0);
    (*a).quota = ArenaQuota::new(config);
    loop {
        let old = LIST.load(Ordering::Acquire);
        (*a).next = old;
        if LIST
            .compare_exchange_weak(old, a, Ordering::Release, Ordering::Relaxed)
            .is_ok()
        {
            break;
        }
    }
    a
}

pub type ArenaVisitFun =
    unsafe extern "C" fn(arena: *mut Arena, arg: *mut core::ffi::c_void) -> bool;

pub unsafe fn visit_all(visitor: ArenaVisitFun, arg: *mut core::ffi::c_void) -> bool {
    let mut cur = LIST.load(Ordering::Acquire);
    while !cur.is_null() {
        let next = (*cur).next;
        if (*cur).magic == ARENA_MAGIC && !visitor(cur, arg) {
            return false;
        }
        cur = next;
    }
    true
}

#[allow(dead_code)]
pub fn fork_lock() {
    LOCK.lock_raw();
}

pub fn force_unlock() {
    // SAFETY: Only invoked from the single-threaded post-`fork` child handler.
    unsafe {
        LOCK.force_unlock();
    }
}

/// Invalidate an arena metadata record without unmapping backing memory.
pub unsafe fn invalidate(a: *mut Arena) {
    if is_valid(a) {
        (*a).magic = 0;
    }
}

/// Destroy a single arena: invalidates its record and unmaps its backing region
/// if it was OS-reserved (`owned == true`).
pub unsafe fn destroy_owned(a: *mut Arena) {
    if !is_valid(a) {
        return;
    }
    let owned = (*a).owned;
    let base = (*a).base;
    let size = (*a).size;
    (*a).magic = 0;
    if owned && !base.is_null() && size != 0 {
        os::munmap(base, size);
    }
}

/// Unmap arenas we own that were created in `subproc` (not `manage` adoptions).
pub unsafe fn destroy_owned_in_subproc(s: *mut crate::subproc::Subproc) {
    if s.is_null() {
        return;
    }
    let mut cur = LIST.load(Ordering::Acquire);
    while !cur.is_null() {
        let next = (*cur).next;
        if (*cur).magic == ARENA_MAGIC && (*cur).owned && (*cur).subproc == s {
            (*cur).magic = 0;
            os::munmap((*cur).base, (*cur).size);
        }
        cur = next;
    }
}
