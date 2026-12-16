//! Zero-overhead `no_std` platform and backing-memory abstractions.
//!
//! [`BackingMemory`], [`PlatformTls`], and [`Platform`] decouple the allocator
//! core from any concrete OS or libc so `elymalloc-core` compiles cleanly for
//! POSIX, Windows, WebAssembly, Kani, UEFI (`*-unknown-uefi`), and bare-metal
//! kernels (`*-unknown-none`) with zero dynamic dispatch on hot paths.
//!
//! All memory-address operations preserve strict provenance via `&raw const`,
//! `&raw mut`, [`pointer::addr`], and [`pointer::with_addr`] / [`pointer::add`].

use crate::align_up;
use crate::spin::SpinLock;
use core::cell::UnsafeCell;
use core::ffi::{c_char, c_void};
use core::marker::PhantomData;
use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicPtr, Ordering};

/// No read/write access (guard pages / uncommitted reservations).
pub const PROT_NONE: i32 = 0;
/// Readable page protection flag.
pub const PROT_READ: i32 = 1;
/// Writable page protection flag.
pub const PROT_WRITE: i32 = 2;

/// Large (2 MiB) OS page (C `MI_UNIX_LARGE_PAGE_SIZE`).
pub const LARGE_OS_PAGE_SIZE: usize = 2 * 1024 * 1024;
/// Huge (1 GiB) OS page (C `MI_HUGE_OS_PAGE_SIZE`).
pub const HUGE_OS_PAGE_SIZE: usize = 1024 * 1024 * 1024;

/// Lock-protected interior-mutable cell for `no_std` static metadata.
///
/// Replaces `static mut` with explicit raw-pointer access (`SyncCell::get`).
#[repr(transparent)]
pub(crate) struct SyncCell<T>(UnsafeCell<T>);

// SAFETY: Callers synchronize all mutable access externally (e.g. via `SpinLock`).
unsafe impl<T> Sync for SyncCell<T> {}

impl<T> SyncCell<T> {
    #[inline]
    pub const fn new(val: T) -> Self {
        Self(UnsafeCell::new(val))
    }

    #[inline]
    pub const fn get(&self) -> *mut T {
        self.0.get()
    }
}

/// Zero-overhead `no_std` backing-memory provider.
///
/// Implementors are typically zero-sized marker types (e.g. `LinuxMemory`,
/// `WasmMemory`, `FreestandingMemory`, or a UEFI/kernel page-allocator ZST)
/// so calls monomorphize with zero vtable or indirection overhead.
///
/// # Safety
/// - `page_size()` must return a non-zero power of two `>= MIN_PAGE_SIZE`.
/// - `alloc_anon` and `alloc_aligned` must return null on failure or a valid,
///   non-overlapping, page-aligned allocation of at least `size` bytes with
///   valid provenance for `[ptr, ptr + size)`. Committed read-write mappings
///   must be zero-initialized (matching `mmap(MAP_ANONYMOUS)` / `VirtualAlloc`).
/// - `alloc_aligned` must honor `align` (power of two).
/// - `free_pages`, `protect`, `unprotect`, `commit`, `decommit`, `reset`, and
///   `reuse` must be safe to call on ranges obtained from this provider.
pub unsafe trait BackingMemory {
    /// Compile-time lower bound on OS/hardware page size (power of two >= 4096).
    const MIN_PAGE_SIZE: usize = 4096;
    /// Default usable virtual-address bit width for the two-level page map.
    const DEFAULT_VA_BITS: usize = 48;
    /// Extra flag for uncommitted/no-reserve mappings (`0` if unsupported).
    const MAP_NORESERVE_FLAG: i32 = 0;
    /// True if `protect` enforces hardware guard pages (`PROT_NONE` faults).
    const SUPPORTS_GUARD_PAGES: bool = false;
    /// True if `reset` can release physical pages while keeping the VA range
    /// committed (enables huge singleton in-place tail shrink).
    const SUPPORTS_RESET: bool = false;
    /// True if `decommit` releases physical backing on purge.
    const SUPPORTS_DECOMMIT: bool = false;

    /// Runtime OS/hardware page size in bytes (power of two `>= MIN_PAGE_SIZE`).
    #[inline]
    fn page_size() -> usize {
        Self::MIN_PAGE_SIZE
    }

    /// Usable virtual-address bit width (in `32..=57`).
    #[inline]
    fn va_bits() -> usize {
        Self::DEFAULT_VA_BITS
    }

    /// Translate a raw address into a 0-based key for the two-level page map.
    ///
    /// User-space and identity-mapped platforms use the address verbatim;
    /// higher-half kernels subtract `va_base` so canonical kernel VAs fit
    /// cleanly inside the 47-bit page map while lower-half foreign addresses
    /// map out of bounds.
    #[inline]
    fn page_map_key(addr: usize) -> usize {
        addr
    }

    /// Allocate `size` bytes of anonymous read-write memory (null on OOM).
    unsafe fn alloc_anon(size: usize) -> *mut u8;

    /// Allocate `size` bytes aligned to `align` with protection `prot` and `extra_flags`.
    unsafe fn alloc_aligned(size: usize, align: usize, prot: i32, extra_flags: i32) -> *mut u8;

    /// Unmap / release a region previously obtained from this `BackingMemory`.
    unsafe fn free_pages(ptr: *mut u8, size: usize, committed: bool);

    /// Mark `[ptr, ptr + size)` inaccessible (`PROT_NONE` / `PAGE_NOACCESS`).
    #[inline]
    unsafe fn protect(_ptr: *mut u8, _size: usize) -> bool {
        true
    }

    /// Restore read-write permissions on `[ptr, ptr + size)`.
    #[inline]
    unsafe fn unprotect(_ptr: *mut u8, _size: usize) -> bool {
        true
    }

    /// Commit a previously reserved (uncommitted) region for read-write use.
    #[inline]
    unsafe fn commit(ptr: *mut u8, size: usize) -> bool {
        Self::unprotect(ptr, size)
    }

    /// Decommit / discard physical pages backing `[ptr, ptr + size)`.
    #[inline]
    unsafe fn decommit(_ptr: *mut u8, _size: usize) {}

    /// Advise that `[ptr, ptr + size)` is unused while keeping it committed.
    #[inline]
    unsafe fn reset(_ptr: *mut u8, _size: usize) {}

    /// Advise that previously decommitted pages are about to be reused.
    #[inline]
    unsafe fn reuse(_ptr: *mut u8, _size: usize) {}

    /// Optional explicit large/huge OS page allocation (2 MiB / 1 GiB).
    #[inline]
    unsafe fn alloc_large(_size: usize, _huge_1g: bool, _large_only: bool) -> *mut u8 {
        ptr::null_mut()
    }

    /// Optional transparent huge-page hint (`MADV_HUGEPAGE`).
    #[inline]
    unsafe fn advise_hugepage(_ptr: *mut u8, _size: usize) -> bool {
        false
    }

    /// Optional preferred NUMA node binding.
    #[inline]
    unsafe fn bind_numa_preferred(_ptr: *mut u8, _size: usize, _node: i32) -> bool {
        false
    }

    /// Number of available NUMA nodes (at least 1).
    #[inline]
    fn numa_node_count() -> usize {
        1
    }
}

/// Zero-overhead per-thread (or per-CPU / single-thread) raw pointer slot.
///
/// Implementations must not depend on `std` and must remain safe to initialize
/// while `tls::IN_BOOTSTRAP` routes nested allocations to the static bump.
pub trait PlatformTls: Sync {
    /// Const-initializable empty slot state for `static` declarations.
    const UNINIT: Self;

    /// True once the slot is initialized and ready for `get`/`set`.
    fn is_ready(&self) -> bool;

    /// Lazily create the underlying TLS key, optionally registering `dtor`.
    fn ensure(&self, dtor: Option<unsafe extern "C" fn(*mut c_void)>);

    /// Read the current thread/CPU's pointer value (null if unset or not ready).
    unsafe fn get(&self) -> *mut c_void;

    /// Write the current thread/CPU's pointer value.
    unsafe fn set(&self, p: *mut c_void);

    /// Typed read helper.
    #[inline]
    unsafe fn get_non_null<T>(&self) -> Option<NonNull<T>> {
        NonNull::new(self.get().cast())
    }

    /// Typed write helper (`None` stores null).
    #[inline]
    unsafe fn set_non_null<T>(&self, p: Option<NonNull<T>>) {
        self.set(p.map(|n| n.as_ptr().cast()).unwrap_or(ptr::null_mut()));
    }

    /// Underlying OS key identifier (for diagnostics/proofs; `0` if N/A).
    #[inline]
    fn raw_key(&self) -> usize {
        0
    }
}

/// Lock-free single-slot TLS for single-threaded targets (`wasm32`, UEFI,
/// single-core bare-metal).
pub struct SingleThreadTls {
    ptr: AtomicPtr<c_void>,
}

impl SingleThreadTls {
    /// Const constructor for static single-thread TLS slots.
    pub const fn new() -> Self {
        Self {
            ptr: AtomicPtr::new(ptr::null_mut()),
        }
    }
}

impl Default for SingleThreadTls {
    fn default() -> Self {
        Self::new()
    }
}

impl PlatformTls for SingleThreadTls {
    const UNINIT: Self = Self::new();

    #[inline]
    fn is_ready(&self) -> bool {
        true
    }

    #[inline]
    fn ensure(&self, _dtor: Option<unsafe extern "C" fn(*mut c_void)>) {}

    #[inline]
    unsafe fn get(&self) -> *mut c_void {
        self.ptr.load(Ordering::Acquire)
    }

    #[inline]
    unsafe fn set(&self, p: *mut c_void) {
        self.ptr.store(p, Ordering::Release);
    }
}

/// Zero-overhead `no_std` platform abstraction combining [`BackingMemory`],
/// [`PlatformTls`], thread identity, monotonic clock, error reporting, and
/// optional POSIX/Windows hooks.
///
/// # Safety
/// - `thread_id()` must return a non-zero identifier (`0` is reserved as the
///   "no owner" sentinel for bootstrap and thread-heap creation locks).
/// - `abort()` must never return and must not allocate.
pub unsafe trait Platform {
    /// Backing page/region provider for this platform.
    type Memory: BackingMemory;
    /// Per-thread / per-CPU / single-thread TLS slot for this platform.
    type Tls: PlatformTls;

    /// True if concurrent threads may execute on this platform.
    const HAS_THREADS: bool = true;
    /// True if POSIX `fork()` quiescing is supported.
    const HAS_FORK: bool = false;
    /// True if `MIMALLOC_*` environment variables are supported.
    const HAS_ENV: bool = false;
    /// Default value for `mi_option_allow_thp` (`2` = FULL on Linux, `0` elsewhere).
    const DEFAULT_ALLOW_THP: i64 = 0;

    /// One-time platform initialization (page size, VA limit, RNG seeding).
    fn init();

    /// Non-zero identifier for the current thread or CPU.
    fn thread_id() -> u32;

    /// Yield execution during spin-lock contention.
    #[inline]
    fn yield_now() {
        core::hint::spin_loop();
    }

    /// Terminate immediately without allocating.
    fn abort() -> !;

    /// Monotonic clock in milliseconds, offset by +1 so a working clock never
    /// reads `0`. Returns `0` when no monotonic clock is available (making
    /// delayed purges execute immediately).
    #[inline]
    fn now_ms() -> u64 {
        0
    }

    /// Record the last allocator error code (thread-local `errno` or atomic cell).
    fn set_errno(err: i32);

    /// True when running with elevated privileges (setuid/setgid).
    #[inline]
    fn is_elevated() -> bool {
        false
    }

    /// Look up a NUL-terminated environment variable name and invoke `f` with
    /// its raw value bytes (excluding trailing NUL) if present.
    #[inline]
    unsafe fn with_env(_key_nul: &[u8], _f: impl FnOnce(&[u8])) {}

    /// Platform `realpath` implementation; returns `None` when unsupported
    /// (caller reports `EINVAL` and returns null).
    #[inline]
    unsafe fn realpath(
        _fname: *const c_char,
        _resolved: *mut c_char,
        _buf: &mut [c_char],
    ) -> Option<*mut c_char> {
        None
    }

    /// Acquire platform-internal locks before `fork()`.
    #[inline]
    fn fork_lock() {}

    /// Release platform-internal locks after `fork()` (parent or child).
    #[inline]
    unsafe fn force_unlock() {}

    /// Register `pthread_atfork` callbacks if supported by the platform.
    #[inline]
    fn register_atfork(
        _prepare: unsafe extern "C" fn(),
        _parent: unsafe extern "C" fn(),
        _child: unsafe extern "C" fn(),
    ) {
    }

    /// Save current local IRQ state and disable interrupts before acquiring an
    /// allocator metadata spinlock (no-op returning `0` on user-space platforms).
    #[inline]
    fn irq_save() -> usize {
        0
    }

    /// Restore the local IRQ state previously returned by [`Platform::irq_save`].
    #[inline]
    unsafe fn irq_restore(_flags: usize) {}
}

/// Owned anonymous mapping parameterized over a [`BackingMemory`] provider.
///
/// `Drop` unmaps via `M::free_pages` unless [`MappedRegion::leak`] transfers
/// ownership to the page map / arena / metadata bump. Zero size overhead over
/// a raw `(NonNull<u8>, usize, bool, bool)` handle.
pub struct MappedRegion<M: BackingMemory> {
    ptr: NonNull<u8>,
    len: usize,
    committed: bool,
    leaked: bool,
    _marker: PhantomData<M>,
}

impl<M: BackingMemory> MappedRegion<M> {
    /// Reserve+commit `size` bytes (rounded up by `M`).
    pub fn anon(size: usize) -> Option<Self> {
        if size == 0 {
            return None;
        }
        // SAFETY: `size > 0`; `M::alloc_anon` returns null or a mapped region of `size` bytes.
        let p = unsafe { M::alloc_anon(size) };
        NonNull::new(p).map(|ptr| Self {
            ptr,
            len: size,
            committed: true,
            leaked: false,
            _marker: PhantomData,
        })
    }

    /// Allocate `size` bytes aligned to `align` (both powers of two / page multiples).
    pub fn aligned(size: usize, align: usize) -> Option<Self> {
        if size == 0 || align == 0 {
            return None;
        }
        // SAFETY: `size > 0` and `align > 0`; `M::alloc_aligned` validates alignment and returns null or a valid mapping.
        let p = unsafe { M::alloc_aligned(size, align, PROT_READ | PROT_WRITE, 0) };
        NonNull::new(p).map(|ptr| Self {
            ptr,
            len: size,
            committed: true,
            leaked: false,
            _marker: PhantomData,
        })
    }

    /// Aligned mapping with explicit protection flags and extra backend flags.
    pub fn aligned_prot(size: usize, align: usize, prot: i32, extra_flags: i32) -> Option<Self> {
        if size == 0 || align == 0 {
            return None;
        }
        // SAFETY: `size > 0` and `align > 0`; `M::alloc_aligned` returns null or a valid mapping with `prot`.
        let p = unsafe { M::alloc_aligned(size, align, prot, extra_flags) };
        NonNull::new(p).map(|ptr| Self {
            ptr,
            len: size,
            committed: (prot & (PROT_READ | PROT_WRITE)) != 0,
            leaked: false,
            _marker: PhantomData,
        })
    }

    #[inline]
    pub fn as_ptr(&self) -> *mut u8 {
        self.ptr.as_ptr()
    }

    #[inline]
    #[allow(dead_code)]
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline]
    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Transfer ownership to the caller, suppressing `Drop::drop`.
    pub fn leak(mut self) -> *mut u8 {
        self.leaked = true;
        self.ptr.as_ptr()
    }
}

impl<M: BackingMemory> Drop for MappedRegion<M> {
    fn drop(&mut self) {
        if !self.leaked {
            // SAFETY: `self.ptr` and `self.len` came from `M::alloc_*` and have
            // not been leaked or previously freed.
            unsafe {
                M::free_pages(self.ptr.as_ptr(), self.len, self.committed);
            }
        }
    }
}

/// Process-wide TLS slot parameterized over [`PlatformTls`].
pub struct PlatformTlsSlot<T: PlatformTls>(T);

impl<T: PlatformTls> Default for PlatformTlsSlot<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: PlatformTls> PlatformTlsSlot<T> {
    /// Const constructor for `static` TLS slots.
    pub const fn new() -> Self {
        Self(T::UNINIT)
    }

    #[inline]
    pub fn is_ready(&self) -> bool {
        self.0.is_ready()
    }

    #[inline]
    pub fn ensure(&self, dtor: Option<unsafe extern "C" fn(*mut c_void)>) {
        self.0.ensure(dtor);
    }

    #[inline]
    pub unsafe fn get(&self) -> *mut c_void {
        self.0.get()
    }

    #[inline]
    pub unsafe fn get_non_null<U>(&self) -> Option<NonNull<U>> {
        self.0.get_non_null()
    }

    #[inline]
    pub unsafe fn set(&self, p: *mut c_void) {
        self.0.set(p);
    }

    #[inline]
    pub unsafe fn set_non_null<U>(&self, p: Option<NonNull<U>>) {
        self.0.set_non_null(p);
    }

    #[inline]
    #[allow(dead_code)]
    pub fn raw_key(&self) -> usize {
        self.0.raw_key()
    }
}

/// Page-aligned backing storage for [`StaticPagePool`].
#[repr(C, align(4096))]
struct PageStorage<const PAGES: usize, const PAGE_SIZE: usize>([[u8; PAGE_SIZE]; PAGES]);

struct PoolState<const PAGES: usize> {
    mapped: [bool; PAGES],
    prot: [i32; PAGES],
}

/// Const-generic `no_std` page-granularity static backing pool.
///
/// Useful for freestanding (`*-unknown-uefi`, `*-unknown-none`) bootstrap
/// regions and deterministic host testing of custom [`BackingMemory`]
/// implementations. Tracks per-page mapped state and protection flags with
/// strict provenance (all returned pointers derive directly from the pool's
/// `UnsafeCell` base via `pointer::add`).
pub struct StaticPagePool<const PAGES: usize, const PAGE_SIZE: usize = 4096> {
    lock: SpinLock,
    storage: SyncCell<PageStorage<PAGES, PAGE_SIZE>>,
    state: SyncCell<PoolState<PAGES>>,
}

impl<const PAGES: usize, const PAGE_SIZE: usize> Default for StaticPagePool<PAGES, PAGE_SIZE> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const PAGES: usize, const PAGE_SIZE: usize> StaticPagePool<PAGES, PAGE_SIZE> {
    /// Const constructor with compile-time geometry assertions.
    pub const fn new() -> Self {
        const {
            assert!(PAGES > 0, "StaticPagePool requires at least one page");
            assert!(
                PAGE_SIZE >= 4096 && PAGE_SIZE.is_power_of_two(),
                "StaticPagePool PAGE_SIZE must be a power of two >= 4096"
            );
        }
        Self {
            lock: SpinLock::new(),
            storage: SyncCell::new(PageStorage([[0u8; PAGE_SIZE]; PAGES])),
            state: SyncCell::new(PoolState {
                mapped: [false; PAGES],
                prot: [PROT_NONE; PAGES],
            }),
        }
    }

    /// Total capacity in bytes.
    #[inline]
    pub const fn capacity_bytes(&self) -> usize {
        PAGES * PAGE_SIZE
    }

    /// Base raw pointer with full provenance over the pool's backing pages.
    #[inline]
    fn base_ptr(&self) -> *mut u8 {
        self.storage.get().cast::<u8>()
    }

    /// True if `p` falls inside this pool's backing storage.
    #[inline]
    pub fn contains(&self, p: *const u8) -> bool {
        self.page_index(p).is_some()
    }

    /// Locate the page index for `p`, if `p` falls inside this pool.
    fn page_index(&self, p: *const u8) -> Option<usize> {
        let base = self.base_ptr().addr();
        let addr = p.addr();
        let off = addr.checked_sub(base)?;
        if off >= PAGES * PAGE_SIZE {
            return None;
        }
        Some(off / PAGE_SIZE)
    }

    /// Allocate `size` bytes aligned to `align` with initial `prot`.
    pub fn alloc_aligned(&self, size: usize, align: usize, prot: i32) -> *mut u8 {
        if size == 0 || align == 0 || !align.is_power_of_two() {
            return ptr::null_mut();
        }
        let size = align_up(size, PAGE_SIZE);
        let align = align.max(PAGE_SIZE);
        let need = size / PAGE_SIZE;
        if need == 0 || need > PAGES {
            return ptr::null_mut();
        }
        let _g = self.lock.lock();
        let base = self.base_ptr();
        let base_addr = base.addr();
        // SAFETY: `self.lock` serializes all accesses to `self.state`; page
        // indices `i..i+need` are bounds-checked against `PAGES`.
        unsafe {
            let st = self.state.get();
            let mut i = 0usize;
            while i + need <= PAGES {
                let page_addr = base_addr.wrapping_add(i * PAGE_SIZE);
                if page_addr & (align - 1) != 0 {
                    i += 1;
                    continue;
                }
                let mut ok = true;
                let mut j = 0usize;
                while j < need {
                    if (*st).mapped[i + j] {
                        ok = false;
                        break;
                    }
                    j += 1;
                }
                if ok {
                    let mut k = 0usize;
                    while k < need {
                        (*st).mapped[i + k] = true;
                        (*st).prot[i + k] = prot;
                        k += 1;
                    }
                    let out = base.add(i * PAGE_SIZE);
                    if (prot & (PROT_READ | PROT_WRITE)) != 0 {
                        ptr::write_bytes(out, 0, size);
                    }
                    return out;
                }
                i += j + 1;
            }
        }
        ptr::null_mut()
    }

    /// Release `[p, p + size)` back to the pool.
    pub unsafe fn free_pages(&self, p: *mut u8, size: usize) {
        if p.is_null() || size == 0 {
            return;
        }
        let Some(start) = self.page_index(p) else {
            return;
        };
        let npages = align_up(size, PAGE_SIZE) / PAGE_SIZE;
        if start.saturating_add(npages) > PAGES {
            return;
        }
        let _g = self.lock.lock();
        let st = self.state.get();
        let mut k = 0usize;
        while k < npages {
            (*st).mapped[start + k] = false;
            (*st).prot[start + k] = PROT_NONE;
            k += 1;
        }
    }

    /// Update tracked page protection flags for `[p, p + size)`.
    pub unsafe fn set_prot(&self, p: *mut u8, size: usize, prot: i32) -> bool {
        if p.is_null() || size == 0 {
            return true;
        }
        let Some(start) = self.page_index(p) else {
            return false;
        };
        let npages = align_up(size, PAGE_SIZE) / PAGE_SIZE;
        if start.saturating_add(npages) > PAGES {
            return false;
        }
        let _g = self.lock.lock();
        let st = self.state.get();
        let mut k = 0usize;
        while k < npages {
            if !(*st).mapped[start + k] {
                return false;
            }
            k += 1;
        }
        k = 0;
        while k < npages {
            (*st).prot[start + k] = prot;
            k += 1;
        }
        true
    }

    /// Inspect tracked protection of the page containing `p`, or `None` if unmapped.
    pub fn page_prot(&self, p: *const u8) -> Option<i32> {
        let idx = self.page_index(p)?;
        let _g = self.lock.lock();
        // SAFETY: `self.lock` guards `self.state`, and `page_index` verified `idx < PAGES`.
        unsafe {
            let st = self.state.get();
            if (*st).mapped[idx] {
                Some((*st).prot[idx])
            } else {
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static TEST_POOL: StaticPagePool<16, 4096> = StaticPagePool::new();

    struct TestStaticMemory;

    unsafe impl BackingMemory for TestStaticMemory {
        const MIN_PAGE_SIZE: usize = 4096;
        const DEFAULT_VA_BITS: usize = 48;
        const SUPPORTS_GUARD_PAGES: bool = true;

        unsafe fn alloc_anon(size: usize) -> *mut u8 {
            TEST_POOL.alloc_aligned(size, 4096, PROT_READ | PROT_WRITE)
        }

        unsafe fn alloc_aligned(
            size: usize,
            align: usize,
            prot: i32,
            _extra_flags: i32,
        ) -> *mut u8 {
            TEST_POOL.alloc_aligned(size, align, prot)
        }

        unsafe fn free_pages(ptr: *mut u8, size: usize, _committed: bool) {
            TEST_POOL.free_pages(ptr, size);
        }

        unsafe fn protect(ptr: *mut u8, size: usize) -> bool {
            TEST_POOL.set_prot(ptr, size, PROT_NONE)
        }

        unsafe fn unprotect(ptr: *mut u8, size: usize) -> bool {
            TEST_POOL.set_prot(ptr, size, PROT_READ | PROT_WRITE)
        }
    }

    #[test]
    fn static_page_pool_alloc_align_protect_and_reuse() {
        let pool: StaticPagePool<16, 4096> = StaticPagePool::new();
        assert_eq!(pool.capacity_bytes(), 16 * 4096);

        let p = pool.alloc_aligned(4096, 4096, PROT_READ | PROT_WRITE);
        assert!(!p.is_null());
        assert_eq!(p.addr() % 4096, 0);
        assert_eq!(pool.page_prot(p), Some(PROT_READ | PROT_WRITE));

        let q = pool.alloc_aligned(8192, 8192, PROT_READ | PROT_WRITE);
        assert!(!q.is_null());
        assert_eq!(q.addr() % 8192, 0);

        unsafe {
            assert!(pool.set_prot(q, 4096, PROT_NONE));
            assert_eq!(pool.page_prot(q), Some(PROT_NONE));
            assert_eq!(pool.page_prot(q.add(4096)), Some(PROT_READ | PROT_WRITE));
            assert!(pool.set_prot(q, 4096, PROT_READ | PROT_WRITE));
            assert_eq!(pool.page_prot(q), Some(PROT_READ | PROT_WRITE));

            // Exceeding capacity fails with null.
            assert!(pool
                .alloc_aligned(17 * 4096, 4096, PROT_READ | PROT_WRITE)
                .is_null());

            pool.free_pages(p, 4096);
            assert_eq!(pool.page_prot(p), None);
            pool.free_pages(q, 8192);
            assert_eq!(pool.page_prot(q), None);
        }

        // Full capacity is available again after free.
        let all = pool.alloc_aligned(16 * 4096, 4096, PROT_READ | PROT_WRITE);
        assert!(!all.is_null());
        unsafe {
            pool.free_pages(all, 16 * 4096);
        }
    }

    #[test]
    fn mapped_region_zero_overhead_drop_and_leak() {
        assert_eq!(
            core::mem::size_of::<MappedRegion<TestStaticMemory>>(),
            core::mem::size_of::<crate::os::Mapping>()
        );
        let ptr_before_drop;
        {
            let m = MappedRegion::<TestStaticMemory>::anon(4096).expect("static anon map");
            ptr_before_drop = m.as_ptr();
            assert_eq!(m.len(), 4096);
            assert_eq!(
                TEST_POOL.page_prot(ptr_before_drop),
                Some(PROT_READ | PROT_WRITE)
            );
            unsafe {
                *ptr_before_drop = 0xDE;
                assert_eq!(*ptr_before_drop, 0xDE);
            }
        }
        assert_eq!(TEST_POOL.page_prot(ptr_before_drop), None);

        let m2 = MappedRegion::<TestStaticMemory>::aligned_prot(8192, 8192, PROT_NONE, 0)
            .expect("static aligned prot map");
        let leaked = m2.leak();
        assert_eq!(leaked.addr() % 8192, 0);
        assert_eq!(TEST_POOL.page_prot(leaked), Some(PROT_NONE));
        unsafe {
            assert!(TestStaticMemory::unprotect(leaked, 8192));
            assert_eq!(TEST_POOL.page_prot(leaked), Some(PROT_READ | PROT_WRITE));
            TestStaticMemory::free_pages(leaked, 8192, true);
        }
        assert_eq!(TEST_POOL.page_prot(leaked), None);
    }

    #[test]
    fn single_thread_tls_roundtrip() {
        let slot: PlatformTlsSlot<SingleThreadTls> = PlatformTlsSlot::new();
        assert!(slot.is_ready());
        slot.ensure(None);
        let mut val = 42u64;
        let ptr = NonNull::new(&raw mut val).unwrap();
        unsafe {
            assert!(slot.get_non_null::<u64>().is_none());
            slot.set_non_null(Some(ptr));
            assert_eq!(slot.get_non_null::<u64>(), Some(ptr));
            assert_eq!(*slot.get_non_null::<u64>().unwrap().as_ptr(), 42);
            slot.set_non_null::<u64>(None);
            assert!(slot.get_non_null::<u64>().is_none());
        }
    }
}
