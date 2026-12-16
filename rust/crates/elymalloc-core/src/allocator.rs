//! Scoped allocator handles and `core::alloc::Allocator` integration.
//!
//! Provides:
//! - [`ElyMalloc`]: process-wide allocator handle (implements `GlobalAlloc` and,
//!   with `--features allocator-api` on Rust 1.100+, `core::alloc::Allocator`).
//! - [`HeapAlloc`]: RAII first-class [`Heap`](crate::Heap) handle suitable for
//!   isolated subsystem heaps (`Box::new_in`, `Vec::new_in`).
//! - [`ArenaAlloc`]: RAII exclusive [`Arena`](crate::Arena) + [`Heap`](crate::Heap)
//!   handle backed by either an OS reservation or caller-owned contiguous memory
//!   (e.g. kernel DMA buffers or bounded UEFI pools). Allocations never escape
//!   the arena and return OOM cleanly on exhaustion.
//!
//! All always-on `MI_SECURE` mitigations remain active: returned slice lengths
//! match the exact requested `layout.size()` so callers never overwrite the
//! 8-byte `{canary, delta}` trailer or `0xDE` slack fill.

use crate::alloc as mi;
use crate::arena::{self, Arena, ArenaConfig, ArenaQuota, ArenaStats};
use crate::global::ElyMalloc;
use crate::heap::{self, Heap};
use crate::page;
use crate::page_map;
use crate::partition::{PartitionId, PartitionRegistry, DEFAULT_MAX_PARTITIONS};
use core::alloc::Layout;
use core::mem::ManuallyDrop;
use core::num::NonZeroUsize;
use core::ptr::{self, NonNull};

#[cfg(feature = "allocator-api")]
use core::alloc::{AllocError, Allocator};

/// Standard `core::mem::DropGuard` when `--features allocator-api` (Rust 1.100+)
/// is enabled, or an API-identical zero-cost `no_std` fallback on Rust 1.99.x.
#[cfg(feature = "allocator-api")]
pub(crate) use core::mem::DropGuard;

#[cfg(not(feature = "allocator-api"))]
#[must_use = "DropGuard executes its cleanup immediately if dropped without binding"]
pub(crate) struct DropGuard<T, F: FnOnce(T)> {
    value: ManuallyDrop<T>,
    f: ManuallyDrop<F>,
}

#[cfg(not(feature = "allocator-api"))]
impl<T, F: FnOnce(T)> DropGuard<T, F> {
    #[inline]
    pub(crate) fn new(value: T, f: F) -> Self {
        Self {
            value: ManuallyDrop::new(value),
            f: ManuallyDrop::new(f),
        }
    }

    #[inline]
    pub(crate) fn dismiss(guard: Self) -> T {
        let mut guard = ManuallyDrop::new(guard);
        // SAFETY: `guard` is wrapped in `ManuallyDrop`, so `Drop` will not run.
        // We move out `value` and drop `f` exactly once.
        unsafe {
            ManuallyDrop::drop(&mut guard.f);
            ManuallyDrop::take(&mut guard.value)
        }
    }
}

#[cfg(not(feature = "allocator-api"))]
impl<T, F: FnOnce(T)> Drop for DropGuard<T, F> {
    #[inline]
    fn drop(&mut self) {
        // SAFETY: `drop` runs at most once; neither field is touched again.
        let value = unsafe { ManuallyDrop::take(&mut self.value) };
        let f = unsafe { ManuallyDrop::take(&mut self.f) };
        f(value);
    }
}

/// Strict-provenance dangling pointer aligned to `layout.align()` for ZSTs.
#[inline]
pub(crate) fn layout_dangling(layout: Layout) -> NonNull<u8> {
    // SAFETY: `Layout::align()` is guaranteed to be a non-zero power of two.
    let align = unsafe { NonZeroUsize::new_unchecked(layout.align()) };
    NonNull::without_provenance(align)
}

#[inline]
pub(crate) unsafe fn raw_alloc_with(
    layout: Layout,
    zeroed: bool,
    alloc_fn: impl FnOnce(usize, usize) -> *mut u8,
) -> Option<NonNull<[u8]>> {
    let size = layout.size();
    if size == 0 {
        return Some(NonNull::slice_from_raw_parts(layout_dangling(layout), 0));
    }
    let p = alloc_fn(size, layout.align());
    let nn = NonNull::new(p)?;
    if zeroed {
        crate::mem::zero_user(nn.as_ptr(), size);
    }
    // Byte-exact slice length preserves the MI_SECURE 8-byte `{canary, delta}`
    // trailer placed immediately at `p + size`.
    Some(NonNull::slice_from_raw_parts(nn, size))
}

#[inline]
pub(crate) unsafe fn raw_dealloc_with(
    ptr: NonNull<u8>,
    layout: Layout,
    free_fn: impl FnOnce(*mut u8),
) {
    if layout.size() != 0 {
        free_fn(ptr.as_ptr());
    }
}

#[inline]
unsafe fn raw_dealloc(ptr: NonNull<u8>, layout: Layout) {
    raw_dealloc_with(ptr, layout, |p| mi::free(p));
}

#[inline]
unsafe fn raw_grow_with(
    ptr: NonNull<u8>,
    old_layout: Layout,
    new_layout: Layout,
    zeroed: bool,
    alloc_fn: impl FnOnce(usize, usize) -> *mut u8,
) -> Option<NonNull<[u8]>> {
    debug_assert!(
        new_layout.size() >= old_layout.size(),
        "`new_layout.size()` must be greater than or equal to `old_layout.size()`"
    );
    let old_size = old_layout.size();
    let new_size = new_layout.size();
    if old_size == 0 {
        return raw_alloc_with(new_layout, zeroed, alloc_fn);
    }
    let aligned_ok = ptr.as_ptr().addr() & (new_layout.align() - 1) == 0;
    if new_size == old_size && aligned_ok {
        return Some(NonNull::slice_from_raw_parts(ptr, new_size));
    }
    if aligned_ok && page::try_realloc_in_place(ptr.as_ptr(), new_size) {
        if zeroed && new_size > old_size {
            crate::mem::zero_user(ptr.as_ptr().add(old_size), new_size - old_size);
        }
        return Some(NonNull::slice_from_raw_parts(ptr, new_size));
    }
    let new_slice = raw_alloc_with(new_layout, false, alloc_fn)?;
    let dst = new_slice.as_ptr().cast::<u8>();
    ptr::copy_nonoverlapping(ptr.as_ptr(), dst, old_size);
    if zeroed && new_size > old_size {
        crate::mem::zero_user(dst.add(old_size), new_size - old_size);
    }
    mi::free(ptr.as_ptr());
    Some(new_slice)
}

#[inline]
unsafe fn raw_shrink_with(
    ptr: NonNull<u8>,
    old_layout: Layout,
    new_layout: Layout,
    alloc_fn: impl FnOnce(usize, usize) -> *mut u8,
) -> Option<NonNull<[u8]>> {
    debug_assert!(
        new_layout.size() <= old_layout.size(),
        "`new_layout.size()` must be smaller than or equal to `old_layout.size()`"
    );
    let old_size = old_layout.size();
    let new_size = new_layout.size();
    if new_size == 0 {
        if old_size != 0 {
            mi::free(ptr.as_ptr());
        }
        return Some(NonNull::slice_from_raw_parts(
            layout_dangling(new_layout),
            0,
        ));
    }
    let aligned_ok = ptr.as_ptr().addr() & (new_layout.align() - 1) == 0;
    if new_size == old_size && aligned_ok {
        return Some(NonNull::slice_from_raw_parts(ptr, new_size));
    }
    if aligned_ok {
        let pg = page_map::get(ptr.as_ptr());
        let usable = mi::usable_size(ptr.as_ptr());
        if !pg.is_null()
            && (*pg).magic == page::PAGE_MAGIC
            && page::realloc_is_in_place(pg, usable, new_size)
        {
            page::shrink_in_place(pg, ptr.as_ptr(), new_size, usable);
            if page::try_realloc_in_place(ptr.as_ptr(), new_size) {
                return Some(NonNull::slice_from_raw_parts(ptr, new_size));
            }
        }
    }
    if let Some(new_slice) = raw_alloc_with(new_layout, false, alloc_fn) {
        let dst = new_slice.as_ptr().cast::<u8>();
        ptr::copy_nonoverlapping(ptr.as_ptr(), dst, new_size);
        mi::free(ptr.as_ptr());
        return Some(new_slice);
    }
    // OOM fallback (e.g. saturated ArenaAlloc): shrink in-place when alignment
    // is already satisfied so shrinking never fails unnecessarily.
    if aligned_ok && page::try_realloc_in_place(ptr.as_ptr(), new_size) {
        return Some(NonNull::slice_from_raw_parts(ptr, new_size));
    }
    None
}

impl ElyMalloc {
    /// Fallible layout allocation matching [`core::alloc::Allocator::allocate`].
    #[inline]
    pub fn allocate_raw(&self, layout: Layout) -> Option<NonNull<[u8]>> {
        // SAFETY: `mi::malloc_aligned` returns null or a block aligned to `al` of at least `sz` bytes.
        unsafe { raw_alloc_with(layout, false, |sz, al| mi::malloc_aligned(sz, al)) }
    }

    /// Fallible zeroed layout allocation matching [`core::alloc::Allocator::allocate_zeroed`].
    #[inline]
    pub fn allocate_zeroed_raw(&self, layout: Layout) -> Option<NonNull<[u8]>> {
        // SAFETY: `mi::malloc_aligned` returns null or a block aligned to `al` of at least `sz` bytes.
        unsafe { raw_alloc_with(layout, true, |sz, al| mi::malloc_aligned(sz, al)) }
    }

    /// Deallocate a block obtained from [`ElyMalloc::allocate_raw`] (ZST is a no-op).
    #[inline]
    pub unsafe fn deallocate_raw(&self, ptr: NonNull<u8>, layout: Layout) {
        raw_dealloc(ptr, layout);
    }

    /// Grow an allocation from `old_layout` to `new_layout`, preserving `old_layout.size()` bytes.
    #[inline]
    pub unsafe fn grow_raw(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> Option<NonNull<[u8]>> {
        raw_grow_with(ptr, old_layout, new_layout, false, |sz, al| {
            mi::malloc_aligned(sz, al)
        })
    }

    /// Grow an allocation and zero the newly added tail `[old_layout.size()..new_layout.size()]`.
    #[inline]
    pub unsafe fn grow_zeroed_raw(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> Option<NonNull<[u8]>> {
        raw_grow_with(ptr, old_layout, new_layout, true, |sz, al| {
            mi::malloc_aligned(sz, al)
        })
    }

    /// Shrink an allocation from `old_layout` to `new_layout`, preserving `new_layout.size()` bytes.
    #[inline]
    pub unsafe fn shrink_raw(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> Option<NonNull<[u8]>> {
        raw_shrink_with(ptr, old_layout, new_layout, |sz, al| {
            mi::malloc_aligned(sz, al)
        })
    }
}

#[cfg(feature = "allocator-api")]
unsafe impl Allocator for ElyMalloc {
    #[inline]
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        self.allocate_raw(layout).ok_or(AllocError)
    }

    #[inline]
    fn allocate_zeroed(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        self.allocate_zeroed_raw(layout).ok_or(AllocError)
    }

    #[inline]
    unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
        self.deallocate_raw(ptr, layout);
    }

    #[inline]
    unsafe fn grow(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        self.grow_raw(ptr, old_layout, new_layout).ok_or(AllocError)
    }

    #[inline]
    unsafe fn grow_zeroed(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        self.grow_zeroed_raw(ptr, old_layout, new_layout)
            .ok_or(AllocError)
    }

    #[inline]
    unsafe fn shrink(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        self.shrink_raw(ptr, old_layout, new_layout)
            .ok_or(AllocError)
    }
}

/// Scoped RAII first-class [`Heap`] handle for isolated subsystem allocations.
///
/// Operations on `HeapAlloc` synchronize via the underlying `Heap`'s spinlock,
/// and deallocation is safe from any thread or CPU. Dropping `HeapAlloc` calls
/// [`heap::heap_delete`] so any forgotten allocations safely migrate to the
/// main heap without use-after-free; call [`HeapAlloc::destroy`] for bulk
/// unmapping when all allocations are known to be dead.
pub struct HeapAlloc {
    heap: NonNull<Heap>,
}

// SAFETY: `Heap` synchronizes all allocation/collect/delete paths with an
// internal IRQ-safe `SpinLock`, and `mi::free` supports remote cross-thread
// / cross-CPU frees.
unsafe impl Send for HeapAlloc {}
unsafe impl Sync for HeapAlloc {}

impl core::fmt::Debug for HeapAlloc {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("HeapAlloc")
            .field("heap", &self.heap)
            .finish()
    }
}

impl HeapAlloc {
    /// Create a fresh first-class ElyMalloc heap.
    pub fn new() -> Option<Self> {
        // SAFETY: `heap::heap_new` initializes a fresh standalone `Heap` or returns null on OOM.
        let h = unsafe { heap::heap_new() };
        NonNull::new(h).map(|heap| Self { heap })
    }

    /// Raw pointer to the underlying [`Heap`].
    #[inline]
    pub fn as_ptr(&self) -> *mut Heap {
        self.heap.as_ptr()
    }

    /// True if `ptr` belongs to a live page owned by this heap.
    ///
    /// Only inspects the page-map entry for `ptr`'s address and never
    /// dereferences `ptr`.
    #[inline]
    #[allow(clippy::not_unsafe_ptr_arg_deref)]
    pub fn contains(&self, ptr: *const u8) -> bool {
        // SAFETY: `self.heap` is a live `Heap` owned by `self`; `heap_contains` never dereferences `ptr`.
        unsafe { heap::heap_contains(self.heap.as_ptr(), ptr) }
    }

    /// Reclaim free pages in this heap (`force = true` flushes immediately).
    #[inline]
    pub fn collect(&self, force: bool) {
        // SAFETY: `self.heap` is valid for `&self` and internally spinlock-synchronized.
        unsafe { heap::heap_collect(self.heap.as_ptr(), force) }
    }

    /// Bind NUMA node preference for future pages allocated by this heap.
    #[inline]
    pub fn set_numa_affinity(&self, numa_node: i32) {
        // SAFETY: `self.heap` is valid for `&self` and internally spinlock-synchronized.
        unsafe { heap::heap_set_numa_affinity(self.heap.as_ptr(), numa_node) }
    }

    /// Configured NUMA node affinity (`-1` if unset).
    #[inline]
    pub fn numa_node(&self) -> i32 {
        // SAFETY: `self.heap` is valid for `&self`.
        unsafe { heap::heap_numa_node(self.heap.as_ptr()) }
    }

    /// Temporarily make this heap's inner theap the current thread's default
    /// for the duration of `f`, restoring the previous default via [`DropGuard`]
    /// even on unwind / early return.
    ///
    /// # Safety
    /// No other thread may concurrently mutate this heap's inner theap while
    /// it is installed as the current thread's default.
    pub unsafe fn with_default<R>(&self, f: impl FnOnce() -> R) -> R {
        let th = heap::heap_theap(self.heap.as_ptr());
        let prev = heap::theap_set_default(th);
        let _restore = DropGuard::new(prev, |old| {
            let _ = heap::theap_set_default(old);
        });
        f()
    }

    /// Fallible layout allocation from this heap.
    #[inline]
    pub fn allocate_raw(&self, layout: Layout) -> Option<NonNull<[u8]>> {
        let h = self.heap.as_ptr();
        // SAFETY: `h` is a live `Heap` owned by `self`; `heap_malloc_aligned` returns null or a valid block.
        unsafe { raw_alloc_with(layout, false, |sz, al| heap::heap_malloc_aligned(h, sz, al)) }
    }

    /// Fallible zeroed layout allocation from this heap.
    #[inline]
    pub fn allocate_zeroed_raw(&self, layout: Layout) -> Option<NonNull<[u8]>> {
        let h = self.heap.as_ptr();
        // SAFETY: `h` is a live `Heap` owned by `self`; `heap_malloc_aligned` returns null or a valid block.
        unsafe { raw_alloc_with(layout, true, |sz, al| heap::heap_malloc_aligned(h, sz, al)) }
    }

    /// Deallocate a block allocated from this heap (ZST is a no-op).
    #[inline]
    pub unsafe fn deallocate_raw(&self, ptr: NonNull<u8>, layout: Layout) {
        raw_dealloc(ptr, layout);
    }

    /// Grow an allocation within this heap.
    #[inline]
    pub unsafe fn grow_raw(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> Option<NonNull<[u8]>> {
        let h = self.heap.as_ptr();
        raw_grow_with(ptr, old_layout, new_layout, false, |sz, al| {
            heap::heap_malloc_aligned(h, sz, al)
        })
    }

    /// Grow an allocation within this heap and zero `[old_layout.size()..new_layout.size()]`.
    #[inline]
    pub unsafe fn grow_zeroed_raw(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> Option<NonNull<[u8]>> {
        let h = self.heap.as_ptr();
        raw_grow_with(ptr, old_layout, new_layout, true, |sz, al| {
            heap::heap_malloc_aligned(h, sz, al)
        })
    }

    /// Shrink an allocation within this heap.
    #[inline]
    pub unsafe fn shrink_raw(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> Option<NonNull<[u8]>> {
        let h = self.heap.as_ptr();
        raw_shrink_with(ptr, old_layout, new_layout, |sz, al| {
            heap::heap_malloc_aligned(h, sz, al)
        })
    }

    /// Bulk-unmap every page belonging to this heap and free the heap handle.
    ///
    /// # Safety
    /// Every allocation obtained from this heap must be dead and never accessed
    /// or freed afterwards.
    pub unsafe fn destroy(self) {
        let this = ManuallyDrop::new(self);
        heap::heap_destroy(this.heap.as_ptr());
    }
}

impl Drop for HeapAlloc {
    fn drop(&mut self) {
        // SAFETY: `self.heap` is owned exclusively by `self` and deleted once on drop.
        unsafe {
            heap::heap_delete(self.heap.as_ptr());
        }
    }
}

#[cfg(feature = "allocator-api")]
unsafe impl Allocator for HeapAlloc {
    #[inline]
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        self.allocate_raw(layout).ok_or(AllocError)
    }

    #[inline]
    fn allocate_zeroed(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        self.allocate_zeroed_raw(layout).ok_or(AllocError)
    }

    #[inline]
    unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
        self.deallocate_raw(ptr, layout);
    }

    #[inline]
    unsafe fn grow(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        self.grow_raw(ptr, old_layout, new_layout).ok_or(AllocError)
    }

    #[inline]
    unsafe fn grow_zeroed(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        self.grow_zeroed_raw(ptr, old_layout, new_layout)
            .ok_or(AllocError)
    }

    #[inline]
    unsafe fn shrink(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        self.shrink_raw(ptr, old_layout, new_layout)
            .ok_or(AllocError)
    }
}

/// Scoped RAII exclusive [`Arena`] + [`Heap`] handle for isolated DMA,
/// kernel-subsystem, or fixed-budget UEFI/userspace allocations.
///
/// Pages are carved strictly from the backing arena and never fall back to the
/// global OS allocator on exhaustion (`allocate` returns `None` / `Err(AllocError)`).
pub struct ArenaAlloc {
    arena: NonNull<Arena>,
    heap: NonNull<Heap>,
}

// SAFETY: `Arena::alloc` uses an atomic bump cursor, `Heap` synchronizes via
// its internal IRQ-safe `SpinLock`, and `mi::free` is thread/CPU-safe.
unsafe impl Send for ArenaAlloc {}
unsafe impl Sync for ArenaAlloc {}

impl core::fmt::Debug for ArenaAlloc {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ArenaAlloc")
            .field("arena", &self.arena)
            .field("heap", &self.heap)
            .finish()
    }
}

impl ArenaAlloc {
    /// Reserve an OS-backed exclusive arena of `size` bytes (rounded up to
    /// [`SLICE_SIZE`](crate::SLICE_SIZE)) and attach an exclusive heap.
    ///
    /// Uses [`DropGuard`] to unmap the reserved arena automatically if heap
    /// creation fails.
    pub fn reserve(size: usize, commit: bool, allow_large: bool) -> Option<Self> {
        Self::reserve_with_config(size, commit, allow_large, ArenaConfig::unlimited())
    }

    /// Reserve an OS-backed exclusive arena with an explicit [`ArenaConfig`]
    /// hard byte quota and `no_grow` policy (RT-M3).
    pub fn reserve_with_config(
        size: usize,
        commit: bool,
        allow_large: bool,
        config: ArenaConfig,
    ) -> Option<Self> {
        // SAFETY: `arena::reserve_with_config` validates `size` and returns null or a fresh owned `Arena`.
        let a = unsafe { arena::reserve_with_config(size, commit, allow_large, true, config) };
        let arena = NonNull::new(a)?;
        // SAFETY: `arena` is freshly reserved and owned; destroy it if `heap_new_in_arena` fails.
        let arena_guard = DropGuard::new(arena, |a| unsafe {
            arena::destroy_owned(a.as_ptr());
        });
        // SAFETY: `arena` is valid and live until `arena_guard` drops or is dismissed.
        let h = unsafe { heap::heap_new_in_arena(arena.as_ptr()) };
        let heap = NonNull::new(h)?;
        let arena = DropGuard::dismiss(arena_guard);
        Some(Self { arena, heap })
    }

    /// Wrap caller-owned contiguous memory `[start, start + size)` (e.g. a DMA
    /// buffer, UEFI pool, or static kernel region) as an exclusive arena.
    ///
    /// ElyMalloc never unmaps caller-managed memory. `start + size` must cover
    /// at least one [`SLICE_SIZE`](crate::SLICE_SIZE)-aligned 64 KiB slice.
    ///
    /// # Safety
    /// `[start, start + size)` must be valid, writable (or committable if
    /// `!is_committed`), exclusively available to this arena for the lifetime
    /// of all allocations taken from it.
    pub unsafe fn manage(
        start: *mut u8,
        size: usize,
        is_committed: bool,
        is_zero: bool,
        numa_node: i32,
    ) -> Option<Self> {
        Self::manage_with_config(
            start,
            size,
            is_committed,
            is_zero,
            numa_node,
            ArenaConfig::unlimited(),
        )
    }

    /// Wrap caller-owned contiguous memory as an exclusive arena with an
    /// explicit [`ArenaConfig`] hard byte quota and `no_grow` policy (RT-M3).
    ///
    /// # Safety
    /// Same safety requirements as [`ArenaAlloc::manage`].
    pub unsafe fn manage_with_config(
        start: *mut u8,
        size: usize,
        is_committed: bool,
        is_zero: bool,
        numa_node: i32,
        config: ArenaConfig,
    ) -> Option<Self> {
        let a = arena::manage_with_config(
            start,
            size,
            is_committed,
            false,
            is_zero,
            numa_node,
            true,
            config,
        );
        let arena = NonNull::new(a)?;
        let arena_guard = DropGuard::new(arena, |a| {
            arena::invalidate(a.as_ptr());
        });
        let h = heap::heap_new_in_arena(arena.as_ptr());
        let heap = NonNull::new(h)?;
        let arena = DropGuard::dismiss(arena_guard);
        Some(Self { arena, heap })
    }

    /// Raw pointer to the underlying [`Arena`].
    #[inline]
    pub fn arena_ptr(&self) -> *mut Arena {
        self.arena.as_ptr()
    }

    /// Raw pointer to the underlying exclusive [`Heap`].
    #[inline]
    pub fn heap_ptr(&self) -> *mut Heap {
        self.heap.as_ptr()
    }

    /// Active [`ArenaConfig`] (`max_bytes`, `no_grow`).
    #[inline]
    pub fn config(&self) -> ArenaConfig {
        self.quota().config()
    }

    /// Reference to the arena's atomic [`ArenaQuota`] tracker.
    #[inline]
    pub fn quota(&self) -> &ArenaQuota {
        // SAFETY: `self.arena` remains valid for `&self`.
        unsafe { &(*self.arena.as_ptr()).quota }
    }

    /// Update the `no_grow` flag (e.g. arming `no_grow = true` after init-time
    /// [`ArenaAlloc::prewarm_slabs`]).
    #[inline]
    pub fn set_no_grow(&self, no_grow: bool) {
        self.quota().set_no_grow(no_grow);
    }

    /// Snapshot per-arena telemetry (`live_bytes`, `peak_bytes`, `alloc_count`,
    /// `quota_rejections`) for Moss-RT Health Monitor.
    #[inline]
    pub fn stats(&self) -> ArenaStats {
        // SAFETY: `self.arena` remains valid for `&self`.
        unsafe { arena::stats(self.arena.as_ptr()) }
    }

    /// Reset all quota and telemetry counters to zero, returning the prior
    /// [`ArenaStats`] snapshot (RT-M6.4 audit hook).
    #[inline]
    pub fn reset_arena_stats(&self) -> ArenaStats {
        self.quota().reset_arena_stats()
    }

    /// Warm or cold partition restart hook for RT-M6.4 `RestartPartition`.
    ///
    /// Tears down every page in this partition's heap (clearing all `page_map`
    /// entries), resets the backing arena's slice bump cursor to `0` (reusing
    /// the same backing memory with zero OS `mmap`/`munmap`), and zeroes
    /// `live_bytes` so a faulting partition never leaks quota.
    ///
    /// - When `reset_telemetry == false` (warm restart): preserves cumulative
    ///   `peak_bytes`, `alloc_count`, and `quota_rejections` for Health Monitor.
    /// - When `reset_telemetry == true` (cold restart): zeroes all telemetry
    ///   counters as well.
    ///
    /// Returns the pre-restart [`ArenaStats`] snapshot.
    ///
    /// # Safety
    /// All prior allocations from this arena must be dead (e.g. faulting
    /// partition halted) and never dereferenced afterwards.
    pub unsafe fn restart_partition(&self, reset_telemetry: bool) -> ArenaStats {
        let before = self.stats();
        heap::heap_reset_in_place(self.heap.as_ptr());
        if reset_telemetry {
            let _ = self.quota().reset_arena_stats();
        }
        before
    }

    /// Total slice bytes carved so far from this arena's backing buffer.
    ///
    /// Remains constant (`0` growth) across [`ArenaAlloc::try_alloc_deterministic`]
    /// calls served from pre-warmed slabs.
    #[inline]
    pub fn backend_slice_bytes(&self) -> usize {
        // SAFETY: `self.arena` remains valid for `&self`.
        unsafe { arena::bump_offset(self.arena.as_ptr()) }
    }

    /// Exact slab byte charge (including the always-on 8-byte `MI_SECURE`
    /// `{canary, delta}` trailer) applied to [`ArenaQuota`] for `layout`, or
    /// `None` if `layout` requires a huge singleton page.
    #[inline]
    pub fn charged_size(layout: Layout) -> Option<usize> {
        if layout.size() == 0 {
            return Some(0);
        }
        heap::aligned_bin_for_layout(layout.size(), layout.align()).map(|(_, bs)| bs)
    }

    /// Pre-warm one pinned slab page per requested object size in `block_sizes`
    /// (default alignment `MAX_ALIGN_SIZE` = 16).
    ///
    /// Safe to call even when `ArenaConfig::no_grow` is `true` so hard-RT
    /// partitions can pre-populate resident slabs during initialization.
    /// Returns the number of slab pages successfully pre-warmed.
    pub fn prewarm_slabs(&self, block_sizes: &[usize]) -> usize {
        let mut total = 0usize;
        for &sz in block_sizes {
            if let Some((bin, _)) = heap::aligned_bin_for_layout(sz, crate::MAX_ALIGN_SIZE) {
                // SAFETY: `self.heap` is valid for `&self` and internally synchronized.
                total += unsafe { heap::heap_prewarm_slab_bin(self.heap.as_ptr(), bin, 1) };
            }
        }
        total
    }

    /// Pre-warm `pages` pinned slab pages for an arbitrary aligned [`Layout`].
    ///
    /// Returns the number of slab pages successfully pre-warmed.
    pub fn prewarm_slab_for_layout(&self, layout: Layout, pages: usize) -> usize {
        if layout.size() == 0 || pages == 0 {
            return 0;
        }
        let Some((bin, _)) = heap::aligned_bin_for_layout(layout.size(), layout.align()) else {
            return 0;
        };
        // SAFETY: `self.heap` is valid for `&self` and internally synchronized.
        unsafe { heap::heap_prewarm_slab_bin(self.heap.as_ptr(), bin, pages) }
    }

    /// Deterministic non-blocking O(1) allocation from pre-warmed slabs.
    ///
    /// - Never blocks on contention (`SpinLock::try_lock()`).
    /// - Atomically enforces `ArenaConfig::max_bytes` (fail-closed `None`).
    /// - Never calls the OS/page-frame backend, `arena::alloc`, `page::create`,
    ///   or cross-arena reclaim.
    /// - Preserves byte-exact `MI_SECURE` `{canary, delta}` trailers and guard
    ///   pages.
    #[inline]
    pub fn try_alloc_deterministic(&self, layout: Layout) -> Option<NonNull<[u8]>> {
        let h = self.heap.as_ptr();
        // SAFETY: `h` is a live `Heap` owned by `self`; `heap_try_alloc_deterministic` returns null or a valid block.
        unsafe {
            raw_alloc_with(layout, false, |sz, al| {
                heap::heap_try_alloc_deterministic(h, sz, al)
            })
        }
    }

    /// Deterministic non-blocking O(1) zeroed allocation from pre-warmed slabs.
    #[inline]
    pub fn try_alloc_deterministic_zeroed(&self, layout: Layout) -> Option<NonNull<[u8]>> {
        let h = self.heap.as_ptr();
        // SAFETY: `h` is a live `Heap` owned by `self`; `heap_try_alloc_deterministic` returns null or a valid block.
        unsafe {
            raw_alloc_with(layout, true, |sz, al| {
                heap::heap_try_alloc_deterministic(h, sz, al)
            })
        }
    }

    /// Deterministic non-blocking O(1) allocation returning `Result<_, AllocError>`
    /// (available with `--features allocator-api` on Rust 1.100+).
    #[cfg(feature = "allocator-api")]
    #[inline]
    pub fn try_alloc_deterministic_result(
        &self,
        layout: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        self.try_alloc_deterministic(layout).ok_or(AllocError)
    }

    /// Non-blocking O(1) local deallocation directly back to the pre-warmed
    /// slab's `local_free` list, crediting [`ArenaQuota`] immediately.
    ///
    /// Returns `true` if freed locally in O(1), or `false` if the lock was
    /// contended or the pointer needs the general [`ArenaAlloc::deallocate_raw`]
    /// path.
    #[inline]
    pub unsafe fn deallocate_deterministic(&self, ptr: NonNull<u8>, layout: Layout) -> bool {
        if layout.size() == 0 {
            return true;
        }
        heap::heap_try_free_local(self.heap.as_ptr(), ptr.as_ptr())
    }

    /// Backing slice-aligned base pointer and usable byte capacity.
    #[inline]
    pub fn area(&self) -> (*mut u8, usize) {
        let mut size = 0usize;
        let base = arena::area(self.arena.as_ptr(), &raw mut size);
        (base, size)
    }

    /// True if `ptr` lies inside this arena's backing address range.
    #[inline]
    pub fn contains(&self, ptr: *const u8) -> bool {
        arena::contains(self.arena.as_ptr(), ptr)
    }

    /// Reclaim free blocks inside the arena's heap.
    #[inline]
    pub fn collect(&self, force: bool) {
        // SAFETY: `self.heap` is valid for `&self` and internally synchronized.
        unsafe { heap::heap_collect(self.heap.as_ptr(), force) }
    }

    /// Fallible layout allocation strictly from this exclusive arena.
    #[inline]
    pub fn allocate_raw(&self, layout: Layout) -> Option<NonNull<[u8]>> {
        let h = self.heap.as_ptr();
        // SAFETY: `h` is a live `Heap` owned by `self`; `heap_malloc_aligned` returns null or a valid block.
        unsafe { raw_alloc_with(layout, false, |sz, al| heap::heap_malloc_aligned(h, sz, al)) }
    }

    /// Fallible zeroed layout allocation strictly from this exclusive arena.
    #[inline]
    pub fn allocate_zeroed_raw(&self, layout: Layout) -> Option<NonNull<[u8]>> {
        let h = self.heap.as_ptr();
        // SAFETY: `h` is a live `Heap` owned by `self`; `heap_malloc_aligned` returns null or a valid block.
        unsafe { raw_alloc_with(layout, true, |sz, al| heap::heap_malloc_aligned(h, sz, al)) }
    }

    /// Deallocate a block allocated from this arena (ZST is a no-op).
    ///
    /// Attempts the O(1) non-blocking local-free path first so freed blocks
    /// immediately return to `local_free` for deterministic reuse, falling back
    /// to [`mi::free`] when contended or for huge singleton pages.
    #[inline]
    pub unsafe fn deallocate_raw(&self, ptr: NonNull<u8>, layout: Layout) {
        if layout.size() == 0 {
            return;
        }
        if !heap::heap_try_free_local(self.heap.as_ptr(), ptr.as_ptr()) {
            mi::free(ptr.as_ptr());
        }
    }

    /// Grow an allocation strictly within this exclusive arena.
    #[inline]
    pub unsafe fn grow_raw(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> Option<NonNull<[u8]>> {
        let h = self.heap.as_ptr();
        raw_grow_with(ptr, old_layout, new_layout, false, |sz, al| {
            heap::heap_malloc_aligned(h, sz, al)
        })
    }

    /// Grow an allocation within this arena and zero `[old_layout.size()..new_layout.size()]`.
    #[inline]
    pub unsafe fn grow_zeroed_raw(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> Option<NonNull<[u8]>> {
        let h = self.heap.as_ptr();
        raw_grow_with(ptr, old_layout, new_layout, true, |sz, al| {
            heap::heap_malloc_aligned(h, sz, al)
        })
    }

    /// Shrink an allocation strictly within this exclusive arena.
    #[inline]
    pub unsafe fn shrink_raw(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> Option<NonNull<[u8]>> {
        let h = self.heap.as_ptr();
        raw_shrink_with(ptr, old_layout, new_layout, |sz, al| {
            heap::heap_malloc_aligned(h, sz, al)
        })
    }

    /// Bulk-destroy all pages in the arena heap, zero `live_bytes`, and unmap
    /// the arena if it was OS-reserved (caller-managed arenas are invalidated
    /// without unmapping).
    ///
    /// # Safety
    /// Every allocation obtained from this arena must be dead and never
    /// accessed or freed afterwards.
    pub unsafe fn destroy(self) {
        let this = ManuallyDrop::new(self);
        heap::heap_destroy(this.heap.as_ptr());
        if arena::is_valid(this.arena.as_ptr()) {
            let _ = (*this.arena.as_ptr()).quota.reset_live_bytes();
        }
        arena::destroy_owned(this.arena.as_ptr());
    }
}

impl Drop for ArenaAlloc {
    fn drop(&mut self) {
        // SAFETY: `self.heap` is owned exclusively by `self` and deleted once on drop.
        unsafe {
            heap::heap_delete(self.heap.as_ptr());
        }
    }
}

#[cfg(feature = "allocator-api")]
unsafe impl Allocator for ArenaAlloc {
    #[inline]
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        self.allocate_raw(layout).ok_or(AllocError)
    }

    #[inline]
    fn allocate_zeroed(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        self.allocate_zeroed_raw(layout).ok_or(AllocError)
    }

    #[inline]
    unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
        self.deallocate_raw(ptr, layout);
    }

    #[inline]
    unsafe fn grow(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        self.grow_raw(ptr, old_layout, new_layout).ok_or(AllocError)
    }

    #[inline]
    unsafe fn grow_zeroed(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        self.grow_zeroed_raw(ptr, old_layout, new_layout)
            .ok_or(AllocError)
    }

    #[inline]
    unsafe fn shrink(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        self.shrink_raw(ptr, old_layout, new_layout)
            .ok_or(AllocError)
    }
}

/// Partition-scoped [`ArenaAlloc`] registered in a shared [`PartitionRegistry`],
/// enforcing both its per-partition [`ArenaQuota`] and the registry's hard
/// global memory cap (`RT-M3b` / `RT-M5`).
///
/// Preserves all always-on `MI_SECURE` mitigations (exact requested slice
/// length, `{canary, delta}` trailers, guard pages) and implements
/// `core::alloc::Allocator` with `--features allocator-api`.
pub struct PartitionedArena<'a, const N: usize = DEFAULT_MAX_PARTITIONS> {
    alloc: ArenaAlloc,
    registry: &'a PartitionRegistry<N>,
    id: PartitionId,
}

impl<'a, const N: usize> PartitionedArena<'a, N> {
    /// Register an existing [`ArenaAlloc`] in `registry` using its active
    /// [`ArenaConfig`]. Returns `None` if all `N` registry slots are occupied.
    pub fn new(alloc: ArenaAlloc, registry: &'a PartitionRegistry<N>) -> Option<Self> {
        let id = registry.register(alloc.config())?;
        Some(Self {
            alloc,
            registry,
            id,
        })
    }

    /// Reserve an exclusive OS-backed arena with `config` and register it in
    /// `registry`.
    pub fn reserve_with_config(
        size: usize,
        committed: bool,
        large_pages: bool,
        config: ArenaConfig,
        registry: &'a PartitionRegistry<N>,
    ) -> Option<Self> {
        let alloc = ArenaAlloc::reserve_with_config(size, committed, large_pages, config)?;
        Self::new(alloc, registry)
    }

    /// Assigned [`PartitionId`] in the parent [`PartitionRegistry`].
    #[inline]
    pub const fn id(&self) -> PartitionId {
        self.id
    }

    /// Underlying [`ArenaAlloc`] handle.
    #[inline]
    pub const fn arena(&self) -> &ArenaAlloc {
        &self.alloc
    }

    /// Parent [`PartitionRegistry`].
    #[inline]
    pub const fn registry(&self) -> &'a PartitionRegistry<N> {
        self.registry
    }

    #[inline]
    fn quota_charge_bytes(layout: Layout) -> usize {
        if layout.size() == 0 {
            0
        } else {
            ArenaAlloc::charged_size(layout).unwrap_or(layout.size())
        }
    }

    /// Pre-warm pinned slab pages for `block_sizes`.
    #[inline]
    pub fn prewarm_slabs(&self, block_sizes: &[usize]) -> usize {
        self.alloc.prewarm_slabs(block_sizes)
    }

    /// Pre-warm `pages` pinned slab pages for `layout`.
    #[inline]
    pub fn prewarm_slab_for_layout(&self, layout: Layout, pages: usize) -> usize {
        self.alloc.prewarm_slab_for_layout(layout, pages)
    }

    /// Deterministic O(1) allocation enforcing both global and per-partition
    /// quotas before touching the pre-warmed slab.
    #[inline]
    pub fn try_alloc_deterministic(&self, layout: Layout) -> Option<NonNull<[u8]>> {
        let bytes = Self::quota_charge_bytes(layout);
        if bytes > 0 && !self.registry.try_charge(self.id, bytes) {
            return None;
        }
        match self.alloc.try_alloc_deterministic(layout) {
            Some(ptr) => Some(ptr),
            None => {
                if bytes > 0 {
                    self.registry.rollback_charge(self.id, bytes, false);
                }
                None
            }
        }
    }

    /// Deterministic O(1) zeroed allocation enforcing both global and
    /// per-partition quotas.
    #[inline]
    pub fn try_alloc_deterministic_zeroed(&self, layout: Layout) -> Option<NonNull<[u8]>> {
        let bytes = Self::quota_charge_bytes(layout);
        if bytes > 0 && !self.registry.try_charge(self.id, bytes) {
            return None;
        }
        match self.alloc.try_alloc_deterministic_zeroed(layout) {
            Some(ptr) => Some(ptr),
            None => {
                if bytes > 0 {
                    self.registry.rollback_charge(self.id, bytes, false);
                }
                None
            }
        }
    }

    /// Non-blocking O(1) local deallocation crediting both the underlying arena
    /// and the [`PartitionRegistry`].
    ///
    /// # Safety
    /// `ptr` must have been allocated from this [`PartitionedArena`] with
    /// `layout`.
    #[inline]
    pub unsafe fn deallocate_deterministic(&self, ptr: NonNull<u8>, layout: Layout) -> bool {
        let bytes = Self::quota_charge_bytes(layout);
        // SAFETY: Caller guarantees `ptr` was allocated from `self.alloc` with `layout`.
        let freed = unsafe { self.alloc.deallocate_deterministic(ptr, layout) };
        if freed && bytes > 0 {
            self.registry.release(self.id, bytes);
        }
        freed
    }

    /// Raw allocation enforcing both global and per-partition quotas.
    #[inline]
    pub fn allocate_raw(&self, layout: Layout) -> Option<NonNull<[u8]>> {
        let bytes = Self::quota_charge_bytes(layout);
        if bytes > 0 && !self.registry.try_charge(self.id, bytes) {
            return None;
        }
        match self.alloc.allocate_raw(layout) {
            Some(ptr) => Some(ptr),
            None => {
                if bytes > 0 {
                    self.registry.rollback_charge(self.id, bytes, false);
                }
                None
            }
        }
    }

    /// Raw zeroed allocation enforcing both global and per-partition quotas.
    #[inline]
    pub fn allocate_zeroed_raw(&self, layout: Layout) -> Option<NonNull<[u8]>> {
        let bytes = Self::quota_charge_bytes(layout);
        if bytes > 0 && !self.registry.try_charge(self.id, bytes) {
            return None;
        }
        match self.alloc.allocate_zeroed_raw(layout) {
            Some(ptr) => Some(ptr),
            None => {
                if bytes > 0 {
                    self.registry.rollback_charge(self.id, bytes, false);
                }
                None
            }
        }
    }

    /// Raw deallocation crediting both the underlying arena and the
    /// [`PartitionRegistry`].
    ///
    /// # Safety
    /// `ptr` must have been allocated from this [`PartitionedArena`] with
    /// `layout`.
    #[inline]
    pub unsafe fn deallocate_raw(&self, ptr: NonNull<u8>, layout: Layout) {
        let bytes = Self::quota_charge_bytes(layout);
        // SAFETY: Caller guarantees `ptr` was allocated from `self.alloc` with `layout`.
        unsafe { self.alloc.deallocate_raw(ptr, layout) };
        if bytes > 0 {
            self.registry.release(self.id, bytes);
        }
    }

    /// Warm or cold restart of this partition, resetting its heap/arena and
    /// crediting its live bytes back to the [`PartitionRegistry`] in O(1).
    ///
    /// # Safety
    /// All prior allocations from this partition must be dead and never
    /// dereferenced afterwards.
    pub unsafe fn restart_partition(&self, reset_telemetry: bool) -> ArenaStats {
        // SAFETY: Caller guarantees all prior allocations from `self.alloc` are dead.
        let arena_prev = unsafe { self.alloc.restart_partition(reset_telemetry) };
        self.registry
            .restart_partition(self.id, reset_telemetry)
            .unwrap_or(arena_prev)
    }

    /// Bulk-destroy all pages in this partition's arena heap, unregister from
    /// the [`PartitionRegistry`], and unmap the underlying arena.
    ///
    /// # Safety
    /// Every allocation obtained from this partition must be dead and never
    /// accessed or freed afterwards.
    pub unsafe fn destroy(self) {
        let this = ManuallyDrop::new(self);
        let _ = this.registry.unregister(this.id);
        // SAFETY: Caller guarantees all allocations from `this.alloc` are dead;
        // `ManuallyDrop` prevents `PartitionedArena::drop` from running after `ptr::read`.
        unsafe { ptr::read(&raw const this.alloc).destroy() };
    }
}

impl<const N: usize> Drop for PartitionedArena<'_, N> {
    fn drop(&mut self) {
        let _ = self.registry.unregister(self.id);
    }
}

#[cfg(feature = "allocator-api")]
unsafe impl<const N: usize> Allocator for PartitionedArena<'_, N> {
    #[inline]
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        self.allocate_raw(layout).ok_or(AllocError)
    }

    #[inline]
    fn allocate_zeroed(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        self.allocate_zeroed_raw(layout).ok_or(AllocError)
    }

    #[inline]
    unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
        // SAFETY: Caller upholds `Allocator::deallocate` contract for `self`.
        unsafe { self.deallocate_raw(ptr, layout) };
    }

    #[inline]
    unsafe fn grow(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        let old_b = Self::quota_charge_bytes(old_layout);
        let new_b = Self::quota_charge_bytes(new_layout);
        let extra = new_b.saturating_sub(old_b);
        if extra > 0 && !self.registry.try_charge(self.id, extra) {
            return Err(AllocError);
        }
        // SAFETY: Caller upholds `Allocator::grow` contract for `self.alloc`.
        match unsafe { self.alloc.grow_raw(ptr, old_layout, new_layout) } {
            Some(p) => {
                if old_b > new_b {
                    self.registry.release(self.id, old_b - new_b);
                }
                Ok(p)
            }
            None => {
                if extra > 0 {
                    self.registry.rollback_charge(self.id, extra, false);
                }
                Err(AllocError)
            }
        }
    }

    #[inline]
    unsafe fn grow_zeroed(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        let old_b = Self::quota_charge_bytes(old_layout);
        let new_b = Self::quota_charge_bytes(new_layout);
        let extra = new_b.saturating_sub(old_b);
        if extra > 0 && !self.registry.try_charge(self.id, extra) {
            return Err(AllocError);
        }
        // SAFETY: Caller upholds `Allocator::grow_zeroed` contract for `self.alloc`.
        match unsafe { self.alloc.grow_zeroed_raw(ptr, old_layout, new_layout) } {
            Some(p) => {
                if old_b > new_b {
                    self.registry.release(self.id, old_b - new_b);
                }
                Ok(p)
            }
            None => {
                if extra > 0 {
                    self.registry.rollback_charge(self.id, extra, false);
                }
                Err(AllocError)
            }
        }
    }

    #[inline]
    unsafe fn shrink(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        let old_b = Self::quota_charge_bytes(old_layout);
        let new_b = Self::quota_charge_bytes(new_layout);
        let extra = new_b.saturating_sub(old_b);
        if extra > 0 && !self.registry.try_charge(self.id, extra) {
            return Err(AllocError);
        }
        // SAFETY: Caller upholds `Allocator::shrink` contract for `self.alloc`.
        match unsafe { self.alloc.shrink_raw(ptr, old_layout, new_layout) } {
            Some(p) => {
                if old_b > new_b {
                    self.registry.release(self.id, old_b - new_b);
                }
                Ok(p)
            }
            None => {
                if extra > 0 {
                    self.registry.rollback_charge(self.id, extra, false);
                }
                Err(AllocError)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use core::sync::atomic::{AtomicUsize, Ordering};
    #[cfg(not(miri))]
    use std::sync::Arc;
    #[cfg(not(miri))]
    use std::thread;
    #[cfg(not(miri))]
    use std::vec::Vec;

    #[test]
    fn drop_guard_runs_on_drop_and_skips_on_dismiss() {
        let ran = AtomicUsize::new(0);
        {
            let _g = DropGuard::new(&ran, |c| {
                c.fetch_add(1, Ordering::Relaxed);
            });
        }
        assert_eq!(ran.load(Ordering::Relaxed), 1);

        let g = DropGuard::new(0x1100usize, |_| {
            ran.fetch_add(10, Ordering::Relaxed);
        });
        assert_eq!(DropGuard::dismiss(g), 0x1100);
        assert_eq!(ran.load(Ordering::Relaxed), 1);
    }

    #[cfg(not(miri))]
    #[test]
    fn elymalloc_raw_allocator_lifecycle_and_zero_tail() {
        let a = ElyMalloc;

        // ZST allocation & deallocation.
        let zst = Layout::from_size_align(0, 64).unwrap();
        let z = a.allocate_raw(zst).unwrap();
        assert_eq!(z.len(), 0);
        assert_eq!(z.as_ptr().cast::<u8>().addr() % 64, 0);
        unsafe { a.deallocate_raw(z.cast(), zst) };

        // Grow ZST -> non-ZST zeroed.
        let l1 = Layout::from_size_align(48, 32).unwrap();
        let b1 = unsafe { a.grow_zeroed_raw(z.cast(), zst, l1).unwrap() };
        assert_eq!(b1.len(), 48);
        assert_eq!(b1.as_ptr().cast::<u8>().addr() % 32, 0);
        unsafe {
            assert_eq!(mi::usable_size(b1.as_ptr().cast::<u8>()), 48);
            for i in 0..48 {
                assert_eq!(*b1.as_ptr().cast::<u8>().add(i), 0);
                *b1.as_ptr().cast::<u8>().add(i) = (i as u8).wrapping_add(1);
            }
        }

        // Grow in-place or across size classes with zeroed tail.
        let l2 = Layout::from_size_align(512, 64).unwrap();
        let b2 = unsafe { a.grow_zeroed_raw(b1.cast(), l1, l2).unwrap() };
        assert_eq!(b2.len(), 512);
        assert_eq!(b2.as_ptr().cast::<u8>().addr() % 64, 0);
        unsafe {
            let p = b2.as_ptr().cast::<u8>();
            assert_eq!(mi::usable_size(p), 512);
            for i in 0..48 {
                assert_eq!(*p.add(i), (i as u8).wrapping_add(1));
            }
            for i in 48..512 {
                assert_eq!(*p.add(i), 0, "grown tail byte {i} not zeroed");
            }
        }

        // Shrink preserving prefix & byte-exact MI_SECURE usable_size.
        let l3 = Layout::from_size_align(33, 16).unwrap();
        let b3 = unsafe { a.shrink_raw(b2.cast(), l2, l3).unwrap() };
        assert_eq!(b3.len(), 33);
        assert_eq!(b3.as_ptr().cast::<u8>().addr() % 16, 0);
        unsafe {
            let p = b3.as_ptr().cast::<u8>();
            assert_eq!(mi::usable_size(p), 33);
            for i in 0..33 {
                assert_eq!(*p.add(i), (i as u8).wrapping_add(1));
            }
            // Shrink to ZST frees underlying block.
            let b4 = a.shrink_raw(b3.cast(), l3, zst).unwrap();
            assert_eq!(b4.len(), 0);
            a.deallocate_raw(b4.cast(), zst);
        }
    }

    #[cfg(not(miri))]
    #[test]
    fn heap_alloc_scoped_multithreaded_and_destroy() {
        let heap = Arc::new(HeapAlloc::new().expect("HeapAlloc::new"));
        let layout = Layout::from_size_align(128, 32).unwrap();
        let b = heap.allocate_zeroed_raw(layout).unwrap();
        let p = b.as_ptr().cast::<u8>();
        assert!(heap.contains(p));
        assert_eq!(p.addr() % 32, 0);
        unsafe {
            assert_eq!(mi::usable_size(p), 128);
            ptr::write_bytes(p, 0x5A, 128);
            let l2 = Layout::from_size_align(384, 64).unwrap();
            let b2 = heap.grow_zeroed_raw(b.cast(), layout, l2).unwrap();
            let p2 = b2.as_ptr().cast::<u8>();
            assert!(heap.contains(p2));
            for i in 0..128 {
                assert_eq!(*p2.add(i), 0x5A);
            }
            for i in 128..384 {
                assert_eq!(*p2.add(i), 0);
            }
            heap.deallocate_raw(b2.cast(), l2);
        }

        // Cross-thread allocations + remote frees on shared `HeapAlloc`.
        let mut threads = Vec::new();
        for tid in 0..4u8 {
            let h = Arc::clone(&heap);
            threads.push(thread::spawn(move || {
                let mut live = Vec::new();
                for i in 0..32usize {
                    let l = Layout::from_size_align((i % 7 + 1) * 24, 16).unwrap();
                    let s = h.allocate_raw(l).unwrap();
                    unsafe {
                        ptr::write_bytes(s.as_ptr().cast::<u8>(), tid ^ (i as u8), l.size());
                    }
                    live.push((s, l));
                }
                for (s, l) in live {
                    unsafe { h.deallocate_raw(s.cast(), l) };
                }
            }));
        }
        for t in threads {
            t.join().unwrap();
        }
        heap.collect(true);

        // Explicit bulk destroy.
        let owned = Arc::try_unwrap(heap).expect("single owner");
        unsafe { owned.destroy() };
    }

    #[cfg(not(miri))]
    #[test]
    fn arena_alloc_exclusive_reserve_oom_and_managed_buffer() {
        // 1. OS-reserved exclusive arena with strict OOM boundary.
        let arena = ArenaAlloc::reserve(256 * 1024, true, false).expect("ArenaAlloc::reserve");
        let (base, cap) = arena.area();
        assert!(!base.is_null() && cap >= 256 * 1024);

        let l = Layout::from_size_align(64, 16).unwrap();
        let first = arena.allocate_zeroed_raw(l).unwrap();
        let fp = first.as_ptr().cast::<u8>();
        assert!(arena.contains(fp));
        unsafe {
            ptr::write_bytes(fp, 0xA5, 64);
            // Oversized grow beyond the 256 KiB exclusive arena must fail cleanly
            // without escaping to global OS mmap or corrupting `first`.
            let huge = Layout::from_size_align(512 * 1024, 16).unwrap();
            assert!(arena.grow_raw(first.cast(), l, huge).is_none());
            for i in 0..64 {
                assert_eq!(*fp.add(i), 0xA5);
            }
            // In-place shrink still succeeds.
            let smaller = Layout::from_size_align(24, 16).unwrap();
            let shrunk = arena.shrink_raw(first.cast(), l, smaller).unwrap();
            assert_eq!(shrunk.len(), 24);
            assert!(arena.contains(shrunk.as_ptr().cast::<u8>()));
            arena.deallocate_raw(shrunk.cast(), smaller);
            arena.destroy();
        }

        // 2. Caller-managed DMA-style contiguous buffer (strict provenance).
        let buf_size = 512 * 1024;
        let mapping = crate::os::Mapping::aligned(buf_size, crate::SLICE_SIZE).expect("backing");
        let managed =
            unsafe { ArenaAlloc::manage(mapping.as_ptr(), buf_size, true, true, -1).unwrap() };
        let ml = Layout::from_size_align(96, 32).unwrap();
        let mb = managed.allocate_zeroed_raw(ml).unwrap();
        let mp = mb.as_ptr().cast::<u8>();
        assert!(managed.contains(mp));
        assert!(mp.addr() >= mapping.as_ptr().addr());
        assert!(mp.addr() < mapping.as_ptr().addr() + buf_size);
        unsafe {
            managed.deallocate_raw(mb.cast(), ml);
            managed.destroy();
        }
        drop(mapping);
    }

    #[cfg(feature = "allocator-api")]
    #[cfg(not(miri))]
    #[test]
    fn std_allocator_trait_box_and_vec_in_elymalloc_heap_and_arena() {
        extern crate alloc;
        use alloc::boxed::Box;
        use alloc::vec::Vec;

        fn exercise_allocator<A: Allocator>(alloc: &A) {
            // Box::new_in
            let b = Box::new_in([0xCAFE_BABEu32; 16], alloc);
            assert_eq!(b[0], 0xCAFE_BABE);
            assert_eq!(b[15], 0xCAFE_BABE);
            drop(b);

            // Vec::new_in with fallible try_reserve, grow, and shrink_to_fit.
            let mut v: Vec<u64, &A> = Vec::new_in(alloc);
            v.try_reserve(128).expect("try_reserve");
            for i in 0..128u64 {
                v.push(i * 3 + 1);
            }
            assert_eq!(v.len(), 128);
            assert_eq!(v[127], 127 * 3 + 1);
            v.truncate(16);
            v.shrink_to_fit();
            assert_eq!(v.len(), 16);
            assert_eq!(v[15], 15 * 3 + 1);

            // Direct Allocator trait methods (allocate, allocate_zeroed, grow, grow_zeroed, shrink, deallocate).
            let l1 = Layout::from_size_align(40, 16).unwrap();
            let p1 = alloc.allocate_zeroed(l1).unwrap();
            assert_eq!(p1.len(), 40);
            unsafe {
                ptr::write_bytes(p1.as_ptr().cast::<u8>(), 0x7E, 40);
                let l2 = Layout::from_size_align(200, 32).unwrap();
                let p2 = alloc.grow_zeroed(p1.cast(), l1, l2).unwrap();
                assert_eq!(p2.len(), 200);
                for i in 0..40 {
                    assert_eq!(*p2.as_ptr().cast::<u8>().add(i), 0x7E);
                }
                for i in 40..200 {
                    assert_eq!(*p2.as_ptr().cast::<u8>().add(i), 0);
                }
                let l3 = Layout::from_size_align(32, 16).unwrap();
                let p3 = alloc.shrink(p2.cast(), l2, l3).unwrap();
                assert_eq!(p3.len(), 32);
                alloc.deallocate(p3.cast(), l3);
            }
        }

        // 1. Global ElyMalloc
        exercise_allocator(&ElyMalloc);

        // 2. Scoped HeapAlloc
        let heap = HeapAlloc::new().expect("HeapAlloc");
        exercise_allocator(&heap);
        unsafe { heap.destroy() };

        // 3. Exclusive ArenaAlloc + fallible Vec::try_reserve OOM
        let arena = ArenaAlloc::reserve(512 * 1024, true, false).expect("ArenaAlloc");
        exercise_allocator(&arena);
        let mut oom_vec: Vec<u8, &ArenaAlloc> = Vec::new_in(&arena);
        assert!(
            oom_vec.try_reserve(2 * 1024 * 1024).is_err(),
            "exclusive ArenaAlloc must fail try_reserve cleanly on OOM"
        );
        drop(oom_vec);
        unsafe { arena.destroy() };
    }

    #[cfg(not(miri))]
    #[test]
    fn arena_quota_hard_limit_peer_isolation_and_telemetry() {
        let layout = Layout::from_size_align(64, 16).unwrap();
        let charge = ArenaAlloc::charged_size(layout).expect("slab charge");
        assert!(charge >= 64 + crate::PADDING_SIZE);

        let part_a = ArenaAlloc::reserve_with_config(
            256 * 1024,
            true,
            false,
            ArenaConfig::partition(charge * 4),
        )
        .expect("partition A");
        let part_b = ArenaAlloc::reserve_with_config(
            256 * 1024,
            true,
            false,
            ArenaConfig::partition(charge * 16),
        )
        .expect("partition B");

        let mut live_a = Vec::new();
        for i in 0..4u8 {
            let b = part_a.allocate_zeroed_raw(layout).expect("within quota");
            let p = b.as_ptr().cast::<u8>();
            assert!(part_a.contains(p));
            unsafe {
                assert_eq!(mi::usable_size(p), 64);
                ptr::write_bytes(p, 0x30 + i, 64);
            }
            live_a.push(b);
        }

        let st_a = part_a.stats();
        assert_eq!(st_a.live_bytes, charge * 4);
        assert_eq!(st_a.peak_bytes, charge * 4);
        assert_eq!(st_a.alloc_count, 4);
        assert_eq!(st_a.quota_rejections, 0);

        // 5th allocation in A must fail closed without affecting A's live blocks,
        // peer partition B, or global ElyMalloc.
        assert!(part_a.allocate_raw(layout).is_none());
        assert_eq!(part_a.stats().quota_rejections, 1);
        assert_eq!(part_a.stats().live_bytes, charge * 4);

        let b_blk = part_b
            .allocate_zeroed_raw(layout)
            .expect("peer B unaffected");
        assert!(part_b.contains(b_blk.as_ptr().cast::<u8>()));
        assert_eq!(part_b.stats().live_bytes, charge);
        assert_eq!(part_b.stats().quota_rejections, 0);

        let g_blk = ElyMalloc.allocate_raw(layout).expect("global unaffected");
        unsafe { ElyMalloc.deallocate_raw(g_blk.cast(), layout) };

        // Free 2 blocks from A -> live_bytes drops while peak_bytes stays high.
        for (i, blk) in live_a.drain(0..2).enumerate() {
            unsafe {
                let p = blk.as_ptr().cast::<u8>();
                for j in 0..64 {
                    assert_eq!(*p.add(j), 0x30 + (i as u8));
                }
                part_a.deallocate_raw(blk.cast(), layout);
            }
        }
        assert_eq!(part_a.stats().live_bytes, charge * 2);
        assert_eq!(part_a.stats().peak_bytes, charge * 4);

        // Freed quota is immediately reusable.
        let r1 = part_a.allocate_raw(layout).expect("reused slot 1");
        let r2 = part_a.allocate_raw(layout).expect("reused slot 2");
        assert!(part_a.allocate_raw(layout).is_none());
        assert_eq!(part_a.stats().alloc_count, 6);
        assert_eq!(part_a.stats().quota_rejections, 2);

        unsafe {
            part_a.deallocate_raw(r1.cast(), layout);
            part_a.deallocate_raw(r2.cast(), layout);
            for blk in live_a {
                part_a.deallocate_raw(blk.cast(), layout);
            }
            part_b.deallocate_raw(b_blk.cast(), layout);
            assert_eq!(part_a.stats().live_bytes, 0);
            assert_eq!(part_b.stats().live_bytes, 0);
            part_a.destroy();
            part_b.destroy();
        }
    }

    #[cfg(not(miri))]
    #[test]
    fn arena_hard_rt_prewarm_and_deterministic_o1_zero_backend_growth() {
        let rt = ArenaAlloc::reserve_with_config(
            512 * 1024,
            true,
            false,
            ArenaConfig::hard_rt(16 * 1024),
        )
        .expect("hard-RT arena");
        assert!(rt.config().no_grow);
        assert_eq!(rt.config().max_bytes, 16 * 1024);

        let warmed = rt.prewarm_slabs(&[32, 64, 256]);
        assert_eq!(warmed, 3);
        let slices_after_prewarm = rt.backend_slice_bytes();
        assert!(slices_after_prewarm >= 3 * crate::SLICE_SIZE);

        let layouts = [
            Layout::from_size_align(32, 16).unwrap(),
            Layout::from_size_align(64, 16).unwrap(),
            Layout::from_size_align(256, 16).unwrap(),
        ];

        // 1,000 deterministic O(1) alloc/free cycles with ZERO backend slice growth.
        for iter in 0..1000usize {
            let l = layouts[iter % layouts.len()];
            let blk = if iter % 2 == 0 {
                rt.try_alloc_deterministic(l).expect("deterministic alloc")
            } else {
                let z = rt
                    .try_alloc_deterministic_zeroed(l)
                    .expect("deterministic zeroed alloc");
                unsafe {
                    let p = z.as_ptr().cast::<u8>();
                    for i in 0..l.size() {
                        assert_eq!(*p.add(i), 0);
                    }
                }
                z
            };
            let p = blk.as_ptr().cast::<u8>();
            assert!(rt.contains(p));
            assert_eq!(blk.len(), l.size());
            unsafe {
                assert_eq!(mi::usable_size(p), l.size());
                ptr::write_bytes(p, (iter & 0xFF) as u8, l.size());
                assert!(rt.deallocate_deterministic(blk.cast(), l));
            }
        }
        assert_eq!(rt.backend_slice_bytes(), slices_after_prewarm);
        assert_eq!(rt.stats().live_bytes, 0);
        assert_eq!(rt.stats().alloc_count, 1000);
        assert_eq!(rt.stats().quota_rejections, 0);

        // Un-warmed size class (1024B) must fail closed in both deterministic and
        // general no_grow paths with zero backend slice growth.
        let unwarmed = Layout::from_size_align(1024, 16).unwrap();
        assert!(rt.try_alloc_deterministic(unwarmed).is_none());
        assert!(rt.allocate_raw(unwarmed).is_none());
        assert_eq!(rt.backend_slice_bytes(), slices_after_prewarm);
        assert_eq!(rt.stats().quota_rejections, 2);

        // Cross-thread remote free credits ArenaQuota and is reclaimed in O(1)
        // via `pop_thread_free_one` without backend growth.
        struct SendPtr(*mut u8);
        unsafe impl Send for SendPtr {}
        let l64 = layouts[1];
        let remote_blk = rt.try_alloc_deterministic(l64).expect("for remote free");
        let sp = SendPtr(remote_blk.as_ptr().cast::<u8>());
        thread::spawn(move || {
            let sp = sp;
            unsafe {
                mi::free(sp.0);
            }
        })
        .join()
        .unwrap();
        assert_eq!(rt.stats().live_bytes, 0);
        let reclaimed = rt.try_alloc_deterministic(l64).expect("O(1) reclaim");
        assert_eq!(rt.backend_slice_bytes(), slices_after_prewarm);
        unsafe {
            assert!(rt.deallocate_deterministic(reclaimed.cast(), l64));
            assert_eq!(rt.stats().live_bytes, 0);
            rt.destroy();
        }
    }

    #[cfg(not(miri))]
    #[test]
    fn arena_rt_m6_partition_restart_reclaims_all_slices_and_quota() {
        let layout = Layout::from_size_align(64, 16).unwrap();
        let charge = ArenaAlloc::charged_size(layout).expect("slab charge");

        let part = ArenaAlloc::reserve_with_config(
            256 * 1024,
            true,
            false,
            ArenaConfig::hard_rt(charge * 3),
        )
        .expect("RT partition");
        assert_eq!(part.prewarm_slabs(&[64]), 1);
        assert!(part.backend_slice_bytes() >= crate::SLICE_SIZE);

        // Simulate a faulting partition that exhausts its quota and abandons all live pointers.
        let p0 = part.try_alloc_deterministic(layout).expect("slot 0");
        let _p1 = part.try_alloc_deterministic(layout).expect("slot 1");
        let _p2 = part.try_alloc_deterministic(layout).expect("slot 2");
        assert!(part.try_alloc_deterministic(layout).is_none());
        assert_eq!(part.stats().live_bytes, charge * 3);
        assert_eq!(part.stats().quota_rejections, 1);

        // Warm restart (RT-M6.4): reclaims all pages/slices + zeroes live_bytes
        // while preserving cumulative telemetry for Health Monitor.
        let before_warm = unsafe { part.restart_partition(false) };
        assert_eq!(before_warm.live_bytes, charge * 3);
        assert_eq!(part.stats().live_bytes, 0);
        assert_eq!(part.stats().peak_bytes, charge * 3);
        assert_eq!(part.stats().quota_rejections, 1);
        assert_eq!(part.backend_slice_bytes(), 0);
        // Stale pointer from before restart is ignored safely (`page_map` cleared).
        unsafe { mi::free(p0.as_ptr().cast::<u8>()) };

        // Partition immediately re-warms in the exact same backing arena and runs again.
        assert_eq!(part.prewarm_slabs(&[64]), 1);
        let q0 = part
            .try_alloc_deterministic(layout)
            .expect("post-restart 0");
        let q1 = part
            .try_alloc_deterministic(layout)
            .expect("post-restart 1");
        let q2 = part
            .try_alloc_deterministic(layout)
            .expect("post-restart 2");
        assert!(part.try_alloc_deterministic(layout).is_none());
        assert_eq!(part.stats().live_bytes, charge * 3);
        let _ = (q0, q1, q2);

        // Cold restart zeroes all telemetry counters as well.
        let before_cold = unsafe { part.restart_partition(true) };
        assert_eq!(before_cold.live_bytes, charge * 3);
        assert_eq!(part.stats(), ArenaStats::default());
        assert_eq!(part.backend_slice_bytes(), 0);
        unsafe { part.destroy() };
    }

    #[cfg(feature = "allocator-api")]
    #[cfg(not(miri))]
    #[test]
    fn arena_quota_allocator_trait_fail_closed_box_vec() {
        extern crate alloc;
        use alloc::boxed::Box;
        use alloc::vec::Vec;

        let rt =
            ArenaAlloc::reserve_with_config(512 * 1024, true, false, ArenaConfig::hard_rt(2048))
                .expect("hard-RT arena");
        assert_eq!(rt.prewarm_slabs(&[64, 512]), 2);
        let slices_before = rt.backend_slice_bytes();

        let b = Box::new_in([0xAAu8; 64], &rt);
        assert_eq!(b[0], 0xAA);
        assert_eq!(b[63], 0xAA);
        assert!(rt.stats().live_bytes > 0 && rt.stats().live_bytes <= 2048);

        let mut v: Vec<u8, &ArenaAlloc> = Vec::new_in(&rt);
        v.try_reserve(512).expect("within 2048B quota");
        v.extend_from_slice(&[0x55; 256]);
        assert!(
            v.try_reserve(4096).is_err(),
            "exceeding 2048B hard quota must return Err(TryReserveError)"
        );
        assert!(rt.stats().quota_rejections >= 1);
        assert_eq!(rt.backend_slice_bytes(), slices_before);

        let det = rt
            .try_alloc_deterministic_result(Layout::from_size_align(64, 16).unwrap())
            .expect("deterministic Allocator result");
        unsafe {
            assert!(
                rt.deallocate_deterministic(det.cast(), Layout::from_size_align(64, 16).unwrap())
            );
        }

        drop(v);
        drop(b);
        assert_eq!(rt.stats().live_bytes, 0);
        assert_eq!(rt.backend_slice_bytes(), slices_before);
        unsafe { rt.destroy() };
    }

    #[cfg(not(miri))]
    #[test]
    fn partitioned_arena_enforces_global_cap_and_restart() {
        let reg = PartitionRegistry::<4>::new(256);
        let p0 = PartitionedArena::reserve_with_config(
            256 * 1024,
            true,
            false,
            ArenaConfig::hard_rt(192),
            &reg,
        )
        .expect("partition 0");
        let p1 = PartitionedArena::reserve_with_config(
            256 * 1024,
            true,
            false,
            ArenaConfig::hard_rt(192),
            &reg,
        )
        .expect("partition 1");
        assert_eq!(p0.prewarm_slabs(&[64]), 1);
        assert_eq!(p1.prewarm_slabs(&[64]), 1);

        let l = Layout::from_size_align(64, 16).unwrap();
        let blk0 = p0.try_alloc_deterministic(l).expect("p0 blk0");
        assert_eq!(blk0.len(), 64);
        let blk1 = p1.try_alloc_deterministic(l).expect("p1 blk1");
        assert_eq!(blk1.len(), 64);

        let snap = reg.all_partition_stats();
        assert_eq!(snap.active_partitions, 2);
        assert!(snap.global.live_bytes <= 256);
        assert_eq!(
            snap.global.live_bytes,
            snap.partitions[p0.id().index()].stats.live_bytes
                + snap.partitions[p1.id().index()].stats.live_bytes
        );

        let prev0 = unsafe { p0.restart_partition(false) };
        assert!(prev0.live_bytes > 0);
        assert_eq!(reg.partition_stats(p0.id()).unwrap().stats.live_bytes, 0);
        assert_eq!(
            reg.global_stats().live_bytes,
            reg.partition_stats(p1.id()).unwrap().stats.live_bytes
        );

        unsafe {
            p0.destroy();
            p1.destroy();
        }
        assert_eq!(reg.global_stats().live_bytes, 0);
    }

    #[cfg(feature = "allocator-api")]
    #[cfg(not(miri))]
    #[test]
    fn partitioned_arena_allocator_api_box_vec() {
        extern crate alloc;
        use alloc::boxed::Box;
        use alloc::vec::Vec;

        let reg = PartitionRegistry::<4>::new(1024);
        let p0 = PartitionedArena::reserve_with_config(
            256 * 1024,
            true,
            false,
            ArenaConfig::hard_rt(1024),
            &reg,
        )
        .expect("partition 0");
        assert_eq!(p0.prewarm_slabs(&[64, 128, 256]), 3);

        let b = Box::new_in([0x5Au8; 64], &p0);
        assert_eq!(b[0], 0x5A);
        let mut v: Vec<u8, &PartitionedArena<'_, 4>> = Vec::new_in(&p0);
        v.try_reserve(128).expect("within global 1024B cap");
        v.extend_from_slice(&[0xCC; 128]);
        assert!(v.try_reserve(2048).is_err());

        drop(v);
        drop(b);
        assert_eq!(reg.global_stats().live_bytes, 0);
        unsafe { p0.destroy() };
    }
}
