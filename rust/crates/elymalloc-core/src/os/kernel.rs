//! Bare-metal kernel platform backend (`--features kernel`).
//!
//! Targets `x86_64-unknown-none` and `aarch64-unknown-none` (e.g. `Elysia`)
//! with zero external crate dependencies (`core`-only, no `std`, no `libc`).
//!
//! # Architecture
//! - **Early-boot bootstrap -> VMM transition**: before the kernel VMM/PMM is
//!   online, [`KernelMemory`] serves 4 KiB / 64 KiB allocations from a static
//!   `.bss` [`StaticPagePool`] (`EARLY_BOOT_PAGES` = 64 pages = 256 KiB). Once
//!   the kernel registers [`KernelHooks`] (either directly or via
//!   [`KernelHooks::from_vmm`] for a [`KernelVmm`] implementor), new slices
//!   come from the kernel VMM while frees/protects on early-boot pointers
//!   automatically route back to the static pool without touching the VMM.
//! - **Higher-half canonical VAs**: [`KernelHooks::va_base`] (e.g.
//!   [`X86_64_HIGHER_HALF_BASE`] = `0xFFFF_8000_0000_0000`) translates
//!   canonical higher-half kernel VAs into `[0, 2^47)` for ElyMalloc's
//!   two-level page map while rejecting lower-half foreign pointers as out of
//!   bounds.
//! - **Per-CPU `Theap` ownership**: [`KernelTls`] provides lock-free per-CPU
//!   TLS slots either via caller-supplied `GSBASE` / `TPIDR_EL1` slot hooks or
//!   a cache-line-padded (`align(64)`) per-CPU table indexed by `cpu_id`. Each
//!   CPU owns its own `Theap` (`tid = cpu_id + 1`); cross-CPU `free()` uses
//!   ElyMalloc's lock-free atomic `thread_free` remote list.
//! - **IRQ-safe metadata spinlocks**: [`KernelPlatform::irq_save`] /
//!   [`KernelPlatform::irq_restore`] wrap every `SpinLock`
//!   acquisition (and are exposed as [`IrqGuard`]) so an interrupt handler on
//!   the same CPU can never deadlock against an interrupted allocator lock.
//! - **Guard pages, entropy, panic-free OOM**: supports real unmapped/NX
//!   `PROT_NONE` guard-page hooks, hardware entropy (`RDRAND`+`RDTSC` /
//!   `CNTVCT_EL0` + caller seed), and returns `null_mut()` on OOM without
//!   panicking.

use super::mix_rng;
use super::platform::{
    BackingMemory, Platform, PlatformTls, StaticPagePool, PROT_NONE, PROT_READ, PROT_WRITE,
};
use crate::align_up;
use core::ffi::c_void;
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicPtr, AtomicUsize, Ordering};

/// Architectural base page size (4 KiB on `x86_64` and `aarch64`).
pub const KERNEL_PAGE_SIZE: usize = 4096;

/// Maximum CPUs supported by the built-in cache-line-padded per-CPU TLS table.
pub const MAX_CPUS: usize = 64;

/// Maximum TLS slots supported by [`KernelTls`] (ElyMalloc uses 5).
pub const MAX_KERNEL_TLS_KEYS: usize = 8;

/// Number of 4 KiB pages in the built-in early-boot static pool (256 KiB).
pub const EARLY_BOOT_PAGES: usize = 64;

/// Standard 48-bit `x86_64` higher-half canonical VA start (`-128 TiB`).
///
/// The entire 48-bit higher half (`0xFFFF_8000_0000_0000..=0xFFFF_FFFF_FFFF_FFFF`)
/// spans exactly `2^47` bytes, matching ElyMalloc's 47-bit two-level page map.
#[cfg(target_pointer_width = "64")]
pub const X86_64_HIGHER_HALF_BASE: usize = 0xFFFF_8000_0000_0000;

/// 47-bit higher-half window base for `aarch64` `TTBR1_EL1` kernels.
#[cfg(target_pointer_width = "64")]
pub const AARCH64_HIGHER_HALF_BASE: usize = 0xFFFF_8000_0000_0000;

const TLS_UNSET: usize = usize::MAX;

const _: () = {
    assert!(KERNEL_PAGE_SIZE.is_power_of_two() && KERNEL_PAGE_SIZE >= 4096);
    assert!(MAX_CPUS.is_power_of_two() && MAX_CPUS > 0);
    assert!(MAX_KERNEL_TLS_KEYS >= 6);
    assert!(EARLY_BOOT_PAGES * KERNEL_PAGE_SIZE >= crate::SLICE_SIZE);
};

/// Strongly typed kernel VMM/PMM/SMP adapter trait.
///
/// Implement this on a zero-sized kernel marker type (e.g. `struct ElysiaVmm;`)
/// and convert to a static hook table via [`KernelHooks::from_vmm`].
///
/// # Safety
/// - `alloc_pages` must return null on OOM (never panic) or a valid,
///   non-overlapping, `align`-aligned mapping of at least `size` bytes inside
///   `[VA_BASE, VA_BASE + (1 << VA_BITS))`, zero-initialized when committed.
/// - `cpu_id` must return a deterministic index for the currently executing CPU.
/// - `irq_save` / `irq_restore` must prevent local interrupt reentrancy on the
///   calling CPU while a metadata spinlock is held.
pub unsafe trait KernelVmm {
    /// Base virtual address subtracted from pointers before indexing the page map.
    const VA_BASE: usize = 0;
    /// Usable VA window width in bits (`32..=47`).
    const VA_BITS: usize = 47;

    /// Hardware page size in bytes (power of two >= 4096).
    #[inline]
    fn page_size() -> usize {
        KERNEL_PAGE_SIZE
    }

    /// Allocate `size` bytes aligned to `align` (typically 64 KiB `SLICE_SIZE`)
    /// with protection `prot`. Must return null on OOM without panicking.
    unsafe fn alloc_pages(size: usize, align: usize, prot: i32) -> *mut u8;

    /// Unmap `[ptr, ptr + size)` and return its backing physical frames.
    unsafe fn free_pages(ptr: *mut u8, size: usize, committed: bool);

    /// Unmap / mark `PROT_NONE` + NX with TLB invalidation for guard pages.
    #[inline]
    unsafe fn protect(_ptr: *mut u8, _size: usize) -> bool {
        true
    }

    /// Remap `[ptr, ptr + size)` as RW + NX with TLB invalidation.
    #[inline]
    unsafe fn unprotect(_ptr: *mut u8, _size: usize) -> bool {
        true
    }

    /// Commit reserved pages for read-write access.
    #[inline]
    unsafe fn commit(ptr: *mut u8, size: usize) -> bool {
        Self::unprotect(ptr, size)
    }

    /// Release physical frames backing `[ptr, ptr + size)` while keeping VA.
    #[inline]
    unsafe fn decommit(_ptr: *mut u8, _size: usize) {}

    /// Current CPU index (`0..MAX_CPUS`; e.g. from `GSBASE` or `TPIDR_EL1`).
    fn cpu_id() -> usize;

    /// Save local IRQ flags and disable interrupts on the current CPU.
    #[inline]
    fn irq_save() -> usize {
        native_irq_save()
    }

    /// Restore local IRQ flags returned by `irq_save`.
    #[inline]
    unsafe fn irq_restore(flags: usize) {
        native_irq_restore(flags);
    }

    /// Optional hardware entropy mixed into the allocator PRNG.
    #[inline]
    fn entropy_seed() -> u64 {
        hw_entropy()
    }

    /// Optional monotonic milliseconds (offset by +1, or `0` if unavailable).
    #[inline]
    fn now_ms() -> u64 {
        0
    }

    /// Yield/pause during spinlock contention.
    #[inline]
    fn yield_now() {
        core::hint::spin_loop();
    }
}

/// Caller-supplied kernel hook table registered once when VMM/PMM is online.
pub struct KernelHooks {
    /// Hardware page size in bytes (power of two >= 4096).
    pub page_size: fn() -> usize,
    /// Base VA of the kernel heap window subtracted by [`KernelMemory::page_map_key`].
    pub va_base: usize,
    /// Usable VA window width in bits (`32..=47`).
    pub va_bits: usize,
    /// Allocate 64 KiB-aligned (or page-aligned) kernel slice backed by physical frames.
    pub alloc_pages: unsafe fn(size: usize, align: usize, prot: i32) -> *mut u8,
    /// Unmap kernel VA range and free backing physical frames.
    pub free_pages: unsafe fn(ptr: *mut u8, size: usize, committed: bool),
    /// Unmap / mark `PROT_NONE` + NX (guard page).
    pub protect: Option<unsafe fn(ptr: *mut u8, size: usize) -> bool>,
    /// Remap RW + NX (unguard page).
    pub unprotect: Option<unsafe fn(ptr: *mut u8, size: usize) -> bool>,
    /// Commit reserved range for RW access.
    pub commit: Option<unsafe fn(ptr: *mut u8, size: usize) -> bool>,
    /// Decommit physical frames while retaining VA range.
    pub decommit: Option<unsafe fn(ptr: *mut u8, size: usize)>,
    /// Current CPU index (`0..MAX_CPUS`; e.g. `GSBASE` on `x86_64`, `TPIDR_EL1` on `aarch64`).
    pub cpu_id: fn() -> usize,
    /// Optional direct per-CPU TLS slot reader (`key` in `0..MAX_KERNEL_TLS_KEYS`).
    pub per_cpu_slot_get: Option<unsafe fn(key: usize) -> *mut c_void>,
    /// Optional direct per-CPU TLS slot writer (`key` in `0..MAX_KERNEL_TLS_KEYS`).
    pub per_cpu_slot_set: Option<unsafe fn(key: usize, val: *mut c_void)>,
    /// Save and disable local IRQs before taking an allocator metadata spinlock.
    pub irq_save: Option<fn() -> usize>,
    /// Restore local IRQ state previously returned by `irq_save`.
    pub irq_restore: Option<unsafe fn(flags: usize)>,
    /// Optional kernel hardware entropy source.
    pub entropy_seed: Option<fn() -> u64>,
    /// Optional monotonic clock in ms (offset by +1, or `0` if unavailable).
    pub now_ms: Option<fn() -> u64>,
    /// Optional pause/yield callback for spin-wait loops.
    pub yield_now: Option<fn()>,
    /// Optional fatal corruption abort handler (must not return or allocate).
    pub abort: Option<fn() -> !>,
}

impl KernelHooks {
    /// Construct a [`KernelHooks`] table from a zero-sized [`KernelVmm`] type.
    pub const fn from_vmm<V: KernelVmm>() -> Self {
        Self {
            page_size: V::page_size,
            va_base: V::VA_BASE,
            va_bits: V::VA_BITS,
            alloc_pages: V::alloc_pages,
            free_pages: V::free_pages,
            protect: Some(V::protect),
            unprotect: Some(V::unprotect),
            commit: Some(V::commit),
            decommit: Some(V::decommit),
            cpu_id: V::cpu_id,
            per_cpu_slot_get: None,
            per_cpu_slot_set: None,
            irq_save: Some(V::irq_save),
            irq_restore: Some(V::irq_restore),
            entropy_seed: Some(V::entropy_seed),
            now_ms: Some(V::now_ms),
            yield_now: Some(V::yield_now),
            abort: None,
        }
    }
}

/// Cache-line-padded per-CPU TLS slot array to prevent false sharing across CPUs.
#[repr(C, align(64))]
struct CpuTlsSlots {
    slots: [AtomicPtr<c_void>; MAX_KERNEL_TLS_KEYS],
}

impl CpuTlsSlots {
    const fn new() -> Self {
        Self {
            slots: [const { AtomicPtr::new(ptr::null_mut()) }; MAX_KERNEL_TLS_KEYS],
        }
    }
}

static HOOKS_CLAIMED: AtomicBool = AtomicBool::new(false);
static HOOKS: AtomicPtr<KernelHooks> = AtomicPtr::new(ptr::null_mut());
static VA_BASE: AtomicUsize = AtomicUsize::new(0);
static VA_WINDOW: AtomicUsize = AtomicUsize::new((1usize << 47) - 1);
static ERRNO: AtomicI32 = AtomicI32::new(0);
static TLS_NEXT: AtomicUsize = AtomicUsize::new(0);
static PER_CPU_TLS: [CpuTlsSlots; MAX_CPUS] = [const { CpuTlsSlots::new() }; MAX_CPUS];

/// Static `.bss` page pool backing early-boot allocations prior to VMM bring-up.
static EARLY_POOL: StaticPagePool<EARLY_BOOT_PAGES, KERNEL_PAGE_SIZE> = StaticPagePool::new();

/// Install the kernel VMM/PMM/SMP hooks once the kernel virtual memory manager
/// is ready, transitioning seamlessly from the early-boot static pool to full
/// sharded kernel slices.
///
/// Publishes `VA_BASE` and `VA_WINDOW` strictly *before* the `Release` store
/// to `HOOKS` so SMP APs spinning on [`is_vmm_ready`] (`Acquire`) are
/// guaranteed to observe the finalized VA window.
///
/// Returns `true` if installed, or `false` if hooks were already registered.
pub fn install_hooks(hooks: &'static KernelHooks) -> bool {
    if HOOKS_CLAIMED
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return false;
    }
    VA_BASE.store(hooks.va_base, Ordering::Relaxed);
    let bits = hooks.va_bits.clamp(32, 47);
    let window = if bits >= usize::BITS as usize {
        usize::MAX
    } else {
        (1usize << bits) - 1
    };
    VA_WINDOW.store(window, Ordering::Relaxed);

    let extra_seed = hooks.entropy_seed.map(|f| f()).unwrap_or(0);
    mix_rng(splitmix64(
        hw_entropy() ^ extra_seed ^ (hooks.va_base as u64) ^ ((hooks.cpu_id)() as u64),
    ));

    let raw = (&raw const *hooks).cast_mut();
    HOOKS.store(raw, Ordering::Release);
    true
}

/// Return the installed [`KernelHooks`], or `None` while still in early boot.
#[inline]
pub fn hooks() -> Option<&'static KernelHooks> {
    let p = HOOKS.load(Ordering::Acquire);
    if p.is_null() {
        None
    } else {
        // SAFETY: `HOOKS` is only ever populated from `&'static KernelHooks`.
        Some(unsafe { &*p })
    }
}

/// True once [`install_hooks`] has transitioned the allocator from the
/// early-boot static pool to the kernel VMM.
#[inline]
pub fn is_vmm_ready() -> bool {
    !HOOKS.load(Ordering::Acquire).is_null()
}

/// True if `p` belongs to the built-in early-boot [`StaticPagePool`].
#[inline]
pub fn early_pool_contains(p: *const u8) -> bool {
    EARLY_POOL.contains(p)
}

/// Inspect tracked protection of an early-boot page, or `None` if unmapped / not in early pool.
#[inline]
pub fn early_pool_prot(p: *const u8) -> Option<i32> {
    EARLY_POOL.page_prot(p)
}

/// Current zero-based CPU identifier (`0..MAX_CPUS`).
#[inline]
pub fn current_cpu_id() -> usize {
    hooks().map(|h| (h.cpu_id)()).unwrap_or(0) % MAX_CPUS
}

/// Read the kernel errno cell (diagnostics / tests).
#[inline]
pub fn last_errno() -> i32 {
    ERRNO.load(Ordering::Relaxed)
}

/// RAII IRQ-save/restore guard wrapping critical sections on the current CPU.
///
/// Calls [`KernelPlatform::irq_save`] on creation and
/// [`KernelPlatform::irq_restore`] on drop.
pub struct IrqGuard {
    flags: usize,
}

impl IrqGuard {
    /// Save local IRQ state and disable interrupts until this guard drops.
    #[inline]
    pub fn new() -> Self {
        Self {
            flags: KernelPlatform::irq_save(),
        }
    }

    /// Raw saved interrupt flags value.
    #[inline]
    pub fn saved_flags(&self) -> usize {
        self.flags
    }
}

impl Default for IrqGuard {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for IrqGuard {
    #[inline]
    fn drop(&mut self) {
        // SAFETY: `self.flags` was saved by `KernelPlatform::irq_save()` when
        // creating this guard and is restored once on drop.
        unsafe {
            KernelPlatform::irq_restore(self.flags);
        }
    }
}

#[inline]
fn splitmix64(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn hw_entropy() -> u64 {
    crate::hw::hardware_entropy_u64()
}

#[inline]
fn native_irq_save() -> usize {
    #[cfg(all(target_os = "none", target_arch = "x86_64"))]
    // SAFETY: Running in ring-0 bare-metal kernel (`target_os = "none"`); saves
    // RFLAGS and disables maskable interrupts with `cli`.
    unsafe {
        let flags: usize;
        core::arch::asm!(
            "pushfq",
            "pop {flags}",
            "cli",
            flags = out(reg) flags,
            options(nomem),
        );
        flags
    }
    #[cfg(all(target_os = "none", target_arch = "aarch64"))]
    // SAFETY: Running in EL1 bare-metal kernel (`target_os = "none"`); saves
    // DAIF and masks IRQs.
    unsafe {
        let daif: usize;
        core::arch::asm!(
            "mrs {daif}, daif",
            "msr daifset, #2",
            daif = out(reg) daif,
            options(nomem, nostack),
        );
        daif
    }
    #[cfg(not(all(
        target_os = "none",
        any(target_arch = "x86_64", target_arch = "aarch64")
    )))]
    {
        0
    }
}

#[inline]
unsafe fn native_irq_restore(flags: usize) {
    #[cfg(all(target_os = "none", target_arch = "x86_64"))]
    {
        if (flags & (1usize << 9)) != 0 {
            core::arch::asm!("sti", options(nomem, nostack));
        }
    }
    #[cfg(all(target_os = "none", target_arch = "aarch64"))]
    {
        core::arch::asm!(
            "msr daif, {daif}",
            daif = in(reg) flags,
            options(nomem, nostack),
        );
    }
    #[cfg(not(all(
        target_os = "none",
        any(target_arch = "x86_64", target_arch = "aarch64")
    )))]
    {
        let _ = flags;
    }
}

fn hardware_trap() -> ! {
    #[cfg(target_arch = "x86_64")]
    // SAFETY: `ud2` is the architectural x86_64 trap instruction for fatal aborts.
    unsafe {
        core::arch::asm!("ud2", options(noreturn, nomem, nostack));
    }
    #[cfg(target_arch = "aarch64")]
    // SAFETY: `brk #1` is the architectural AArch64 trap instruction for fatal aborts.
    unsafe {
        core::arch::asm!("brk #1", options(noreturn, nomem, nostack));
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    loop {
        core::hint::spin_loop();
    }
}

/// Zero-sized kernel [`BackingMemory`] implementation with early-boot static
/// pool fallback and higher-half VA support.
pub struct KernelMemory;

unsafe impl BackingMemory for KernelMemory {
    const MIN_PAGE_SIZE: usize = KERNEL_PAGE_SIZE;
    const DEFAULT_VA_BITS: usize = 47;
    const MAP_NORESERVE_FLAG: i32 = 0;
    const SUPPORTS_GUARD_PAGES: bool = true;
    const SUPPORTS_RESET: bool = false;
    const SUPPORTS_DECOMMIT: bool = true;

    #[inline]
    fn page_size() -> usize {
        hooks()
            .map(|h| (h.page_size)().max(Self::MIN_PAGE_SIZE))
            .unwrap_or(Self::MIN_PAGE_SIZE)
    }

    #[inline]
    fn va_bits() -> usize {
        hooks()
            .map(|h| h.va_bits.clamp(32, 47))
            .unwrap_or(Self::DEFAULT_VA_BITS)
    }

    #[inline]
    fn page_map_key(addr: usize) -> usize {
        let base = VA_BASE.load(Ordering::Acquire);
        if base == 0 {
            addr
        } else {
            // Reject addresses below `va_base` (e.g. lower-half user pointers)
            // by returning `usize::MAX`, which maps past `L1_SIZE`.
            addr.checked_sub(base).unwrap_or(usize::MAX)
        }
    }

    unsafe fn alloc_anon(size: usize) -> *mut u8 {
        Self::alloc_aligned(size, Self::page_size(), PROT_READ | PROT_WRITE, 0)
    }

    unsafe fn alloc_aligned(size: usize, align: usize, prot: i32, _extra_flags: i32) -> *mut u8 {
        if size == 0 || align == 0 || !align.is_power_of_two() {
            return ptr::null_mut();
        }
        let ps = Self::page_size();
        let size = align_up(size, ps);
        let align = align.max(ps);
        let committed = (prot & (PROT_READ | PROT_WRITE)) != 0;

        // Early boot: serve from static `.bss` pool before VMM hooks are installed.
        let Some(h) = hooks() else {
            let p = EARLY_POOL.alloc_aligned(size, align, prot);
            if !p.is_null() {
                crate::stats::mmap_map(size, committed);
            }
            return p;
        };

        // VMM online: allocate 64 KiB-aligned / page-aligned slice from kernel VMM.
        let p = (h.alloc_pages)(size, align, prot);
        if p.is_null() {
            return ptr::null_mut();
        }

        // Verify the returned range sits inside `[va_base, va_base + window]`.
        let key_start = Self::page_map_key(p.addr());
        let window = VA_WINDOW.load(Ordering::Acquire);
        let key_last = key_start.saturating_add(size.saturating_sub(1));
        if key_start > window || key_last > window || (p.addr() & (align - 1)) != 0 {
            (h.free_pages)(p, size, committed);
            return ptr::null_mut();
        }

        crate::stats::mmap_map(size, committed);
        p
    }

    unsafe fn free_pages(p: *mut u8, size: usize, committed: bool) {
        if p.is_null() || size == 0 {
            return;
        }
        let size = align_up(size, Self::page_size());
        crate::stats::mmap_unmap(size, committed);

        // Always route early-boot pointers back to `EARLY_POOL`, even after VMM bring-up.
        if EARLY_POOL.contains(p) {
            EARLY_POOL.free_pages(p, size);
            return;
        }
        if let Some(h) = hooks() {
            (h.free_pages)(p, size, committed);
        }
    }

    unsafe fn protect(p: *mut u8, size: usize) -> bool {
        if p.is_null() || size == 0 {
            return true;
        }
        if EARLY_POOL.contains(p) {
            return EARLY_POOL.set_prot(p, size, PROT_NONE);
        }
        match hooks().and_then(|h| h.protect) {
            Some(f) => f(p, size),
            None => true,
        }
    }

    unsafe fn unprotect(p: *mut u8, size: usize) -> bool {
        if p.is_null() || size == 0 {
            return true;
        }
        if EARLY_POOL.contains(p) {
            return EARLY_POOL.set_prot(p, size, PROT_READ | PROT_WRITE);
        }
        match hooks().and_then(|h| h.unprotect) {
            Some(f) => f(p, size),
            None => true,
        }
    }

    unsafe fn commit(p: *mut u8, size: usize) -> bool {
        if p.is_null() || size == 0 {
            return true;
        }
        if EARLY_POOL.contains(p) {
            return EARLY_POOL.set_prot(p, size, PROT_READ | PROT_WRITE);
        }
        match hooks().and_then(|h| h.commit) {
            Some(f) => f(p, size),
            None => Self::unprotect(p, size),
        }
    }

    unsafe fn decommit(p: *mut u8, size: usize) {
        if p.is_null() || size == 0 || EARLY_POOL.contains(p) {
            return;
        }
        if let Some(f) = hooks().and_then(|h| h.decommit) {
            f(p, size);
        }
    }
}

/// Lock-free per-CPU [`PlatformTls`] slot for SMP kernels.
///
/// Dispatches to caller-supplied `GSBASE` / `TPIDR_EL1` slot hooks when
/// configured, or falls back to a cache-line-padded per-CPU atomic table
/// indexed by [`current_cpu_id`]. Never allocates.
pub struct KernelTls {
    key: AtomicUsize,
}

impl KernelTls {
    /// Const constructor for static kernel TLS slots.
    pub const fn new() -> Self {
        Self {
            key: AtomicUsize::new(TLS_UNSET),
        }
    }
}

impl Default for KernelTls {
    fn default() -> Self {
        Self::new()
    }
}

impl PlatformTls for KernelTls {
    const UNINIT: Self = Self::new();

    #[inline]
    fn is_ready(&self) -> bool {
        self.key.load(Ordering::Acquire) != TLS_UNSET
    }

    fn ensure(&self, _dtor: Option<unsafe extern "C" fn(*mut c_void)>) {
        if self.is_ready() {
            return;
        }
        let k = TLS_NEXT.fetch_add(1, Ordering::AcqRel);
        if k >= MAX_KERNEL_TLS_KEYS {
            KernelPlatform::abort();
        }
        let _ = self
            .key
            .compare_exchange(TLS_UNSET, k, Ordering::AcqRel, Ordering::Acquire);
    }

    #[inline]
    unsafe fn get(&self) -> *mut c_void {
        let k = self.key.load(Ordering::Acquire);
        if k == TLS_UNSET || k >= MAX_KERNEL_TLS_KEYS {
            return ptr::null_mut();
        }
        if let Some(f) = hooks().and_then(|h| h.per_cpu_slot_get) {
            return f(k);
        }
        PER_CPU_TLS[current_cpu_id()].slots[k].load(Ordering::Acquire)
    }

    #[inline]
    unsafe fn set(&self, p: *mut c_void) {
        let k = self.key.load(Ordering::Acquire);
        if k == TLS_UNSET || k >= MAX_KERNEL_TLS_KEYS {
            return;
        }
        if let Some(f) = hooks().and_then(|h| h.per_cpu_slot_set) {
            f(k, p);
            return;
        }
        PER_CPU_TLS[current_cpu_id()].slots[k].store(p, Ordering::Release);
    }

    #[inline]
    fn raw_key(&self) -> usize {
        self.key.load(Ordering::Acquire)
    }
}

/// Zero-sized bare-metal SMP kernel [`Platform`] implementation.
pub struct KernelPlatform;

unsafe impl Platform for KernelPlatform {
    type Memory = KernelMemory;
    type Tls = KernelTls;

    const HAS_THREADS: bool = true;
    const HAS_FORK: bool = false;
    const HAS_ENV: bool = false;
    const DEFAULT_ALLOW_THP: i64 = 0;

    fn init() {
        let extra = hooks()
            .and_then(|h| h.entropy_seed)
            .map(|f| f())
            .unwrap_or(0);
        let seed = splitmix64(
            hw_entropy()
                ^ extra
                ^ (Self::thread_id() as u64).wrapping_mul(0xA076_1D64_78BD_642F)
                ^ (KernelMemory::page_size() as u64),
        );
        mix_rng(seed);
    }

    /// Non-zero owner ID (`cpu_id + 1`) so each CPU owns its own `Theap` and
    /// cross-CPU frees hit the lock-free remote `thread_free` list.
    #[inline]
    fn thread_id() -> u32 {
        (current_cpu_id() as u32).saturating_add(1)
    }

    #[inline]
    fn yield_now() {
        if let Some(f) = hooks().and_then(|h| h.yield_now) {
            f();
        } else {
            core::hint::spin_loop();
        }
    }

    fn abort() -> ! {
        if let Some(f) = hooks().and_then(|h| h.abort) {
            f();
        }
        hardware_trap()
    }

    #[inline]
    fn now_ms() -> u64 {
        hooks().and_then(|h| h.now_ms).map(|f| f()).unwrap_or(0)
    }

    #[inline]
    fn set_errno(err: i32) {
        ERRNO.store(err, Ordering::Relaxed);
    }

    #[inline]
    fn irq_save() -> usize {
        if let Some(f) = hooks().and_then(|h| h.irq_save) {
            f()
        } else {
            native_irq_save()
        }
    }

    #[inline]
    unsafe fn irq_restore(flags: usize) {
        if let Some(f) = hooks().and_then(|h| h.irq_restore) {
            f(flags);
        } else {
            native_irq_restore(flags);
        }
    }
}

#[cfg(all(test, not(target_os = "none")))]
pub(super) fn irq_hook_active_for_test() -> bool {
    TRACK_IRQ_DISPATCH.load(Ordering::Acquire)
}

#[cfg(all(test, not(target_os = "none")))]
static TRACK_IRQ_DISPATCH: AtomicBool = AtomicBool::new(false);

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    #[cfg(not(miri))]
    use crate::alloc as mi;
    #[cfg(not(miri))]
    use crate::hooks as mi_hooks;
    use crate::layout;
    use crate::os::platform::PlatformTlsSlot;
    use crate::{SLICE_SHIFT, SLICE_SIZE};
    use std::cell::Cell;
    #[cfg(not(miri))]
    use std::sync::mpsc;
    #[cfg(not(miri))]
    use std::thread;
    #[cfg(not(miri))]
    use std::vec::Vec;
    // Host tests run with RUST_TEST_THREADS=1; reset kernel statics cleanly per test.
    fn reset_kernel_state_for_test() {
        HOOKS.store(ptr::null_mut(), Ordering::SeqCst);
        HOOKS_CLAIMED.store(false, Ordering::SeqCst);
        VA_BASE.store(0, Ordering::SeqCst);
        VA_WINDOW.store((1usize << 47) - 1, Ordering::SeqCst);
        ERRNO.store(0, Ordering::SeqCst);
        TLS_NEXT.store(0, Ordering::SeqCst);
        for cpu in &PER_CPU_TLS {
            for slot in &cpu.slots {
                slot.store(ptr::null_mut(), Ordering::SeqCst);
            }
        }
    }

    std::thread_local! {
        static SIM_CPU_ID: Cell<usize> = const { Cell::new(0) };
        static SIM_IRQ_DEPTH: Cell<usize> = const { Cell::new(0) };
        static SIM_CUSTOM_SLOTS: Cell<[*mut c_void; MAX_KERNEL_TLS_KEYS]> =
            const { Cell::new([ptr::null_mut(); MAX_KERNEL_TLS_KEYS]) };
    }

    static VMM_POOL: StaticPagePool<128, KERNEL_PAGE_SIZE> = StaticPagePool::new();
    static VMM_ALLOC_CALLS: AtomicUsize = AtomicUsize::new(0);
    static VMM_FREE_CALLS: AtomicUsize = AtomicUsize::new(0);
    static VMM_PROTECT_CALLS: AtomicUsize = AtomicUsize::new(0);
    static VMM_UNPROTECT_CALLS: AtomicUsize = AtomicUsize::new(0);
    static VMM_FORCE_OOM: AtomicBool = AtomicBool::new(false);
    static IRQ_SAVE_CALLS: AtomicUsize = AtomicUsize::new(0);
    static IRQ_RESTORE_CALLS: AtomicUsize = AtomicUsize::new(0);

    struct MockKernelVmm;

    unsafe impl KernelVmm for MockKernelVmm {
        const VA_BASE: usize = 0;
        const VA_BITS: usize = 47;

        unsafe fn alloc_pages(size: usize, align: usize, prot: i32) -> *mut u8 {
            VMM_ALLOC_CALLS.fetch_add(1, Ordering::SeqCst);
            if VMM_FORCE_OOM.load(Ordering::Acquire) {
                return ptr::null_mut();
            }
            VMM_POOL.alloc_aligned(size, align, prot)
        }

        unsafe fn free_pages(ptr: *mut u8, size: usize, _committed: bool) {
            VMM_FREE_CALLS.fetch_add(1, Ordering::SeqCst);
            VMM_POOL.free_pages(ptr, size);
        }

        unsafe fn protect(ptr: *mut u8, size: usize) -> bool {
            VMM_PROTECT_CALLS.fetch_add(1, Ordering::SeqCst);
            VMM_POOL.set_prot(ptr, size, PROT_NONE)
        }

        unsafe fn unprotect(ptr: *mut u8, size: usize) -> bool {
            VMM_UNPROTECT_CALLS.fetch_add(1, Ordering::SeqCst);
            VMM_POOL.set_prot(ptr, size, PROT_READ | PROT_WRITE)
        }

        fn cpu_id() -> usize {
            SIM_CPU_ID.with(|c| c.get())
        }

        fn irq_save() -> usize {
            IRQ_SAVE_CALLS.fetch_add(1, Ordering::SeqCst);
            SIM_IRQ_DEPTH.with(|d| {
                let prev = d.get();
                d.set(prev + 1);
                prev
            })
        }

        unsafe fn irq_restore(flags: usize) {
            IRQ_RESTORE_CALLS.fetch_add(1, Ordering::SeqCst);
            SIM_IRQ_DEPTH.with(|d| {
                assert_eq!(d.get(), flags + 1, "unbalanced IRQ restore");
                d.set(flags);
            });
        }

        fn entropy_seed() -> u64 {
            0x0123_4567_89AB_CDEF
        }

        fn now_ms() -> u64 {
            42
        }
    }

    static MOCK_VMM_HOOKS: KernelHooks = KernelHooks::from_vmm::<MockKernelVmm>();

    unsafe fn sim_custom_slot_get(key: usize) -> *mut c_void {
        SIM_CUSTOM_SLOTS.with(|s| s.get()[key])
    }

    unsafe fn sim_custom_slot_set(key: usize, val: *mut c_void) {
        SIM_CUSTOM_SLOTS.with(|s| {
            let mut arr = s.get();
            arr[key] = val;
            s.set(arr);
        });
    }

    static MOCK_CUSTOM_TLS_HOOKS: KernelHooks = KernelHooks {
        per_cpu_slot_get: Some(sim_custom_slot_get),
        per_cpu_slot_set: Some(sim_custom_slot_set),
        ..KernelHooks::from_vmm::<MockKernelVmm>()
    };

    #[test]
    fn kernel_early_boot_to_vmm_transition_and_oom() {
        reset_kernel_state_for_test();
        VMM_ALLOC_CALLS.store(0, Ordering::SeqCst);
        VMM_FREE_CALLS.store(0, Ordering::SeqCst);
        VMM_PROTECT_CALLS.store(0, Ordering::SeqCst);
        VMM_UNPROTECT_CALLS.store(0, Ordering::SeqCst);
        VMM_FORCE_OOM.store(false, Ordering::SeqCst);

        assert!(!is_vmm_ready());
        assert_eq!(KernelPlatform::thread_id(), 1);

        // Phase 0 (early boot): 64 KiB slice served from static EARLY_POOL.
        let early_slice = unsafe {
            KernelMemory::alloc_aligned(SLICE_SIZE, SLICE_SIZE, PROT_READ | PROT_WRITE, 0)
        };
        assert!(!early_slice.is_null());
        assert_eq!(early_slice.addr() & (SLICE_SIZE - 1), 0);
        assert!(early_pool_contains(early_slice));
        assert_eq!(VMM_ALLOC_CALLS.load(Ordering::SeqCst), 0);

        // Guard page on early slice stays in EARLY_POOL.
        unsafe {
            assert!(KernelMemory::protect(early_slice, KERNEL_PAGE_SIZE));
            assert_eq!(early_pool_prot(early_slice), Some(PROT_NONE));
            assert!(KernelMemory::unprotect(early_slice, KERNEL_PAGE_SIZE));
            assert_eq!(early_pool_prot(early_slice), Some(PROT_READ | PROT_WRITE));
        }

        // Transition to kernel VMM.
        assert!(install_hooks(&MOCK_VMM_HOOKS));
        assert!(!install_hooks(&MOCK_VMM_HOOKS));
        assert!(is_vmm_ready());
        assert_eq!(KernelPlatform::now_ms(), 42);

        // Phase 1 (VMM online): new 64 KiB slice comes from VMM hooks.
        let vmm_slice = unsafe {
            KernelMemory::alloc_aligned(SLICE_SIZE, SLICE_SIZE, PROT_READ | PROT_WRITE, 0)
        };
        assert!(!vmm_slice.is_null());
        assert_eq!(vmm_slice.addr() & (SLICE_SIZE - 1), 0);
        assert!(!early_pool_contains(vmm_slice));
        assert_eq!(VMM_ALLOC_CALLS.load(Ordering::SeqCst), 1);

        // Guard page on VMM slice invokes VMM protect/unprotect hooks.
        unsafe {
            assert!(KernelMemory::protect(vmm_slice, KERNEL_PAGE_SIZE));
            assert_eq!(VMM_POOL.page_prot(vmm_slice), Some(PROT_NONE));
            assert!(KernelMemory::unprotect(vmm_slice, KERNEL_PAGE_SIZE));
            assert_eq!(VMM_POOL.page_prot(vmm_slice), Some(PROT_READ | PROT_WRITE));
        }
        assert_eq!(VMM_PROTECT_CALLS.load(Ordering::SeqCst), 1);
        assert_eq!(VMM_UNPROTECT_CALLS.load(Ordering::SeqCst), 1);

        // Panic-free OOM returns null_mut().
        VMM_FORCE_OOM.store(true, Ordering::Release);
        let oom = unsafe { KernelMemory::alloc_anon(KERNEL_PAGE_SIZE) };
        assert!(oom.is_null());
        VMM_FORCE_OOM.store(false, Ordering::Release);

        // Freeing early slice routes back to EARLY_POOL, NEVER to VMM free_pages!
        let frees_before = VMM_FREE_CALLS.load(Ordering::SeqCst);
        unsafe {
            KernelMemory::free_pages(early_slice, SLICE_SIZE, true);
        }
        assert_eq!(VMM_FREE_CALLS.load(Ordering::SeqCst), frees_before);
        assert_eq!(early_pool_prot(early_slice), None);

        // Freeing VMM slice routes to VMM free_pages.
        unsafe {
            KernelMemory::free_pages(vmm_slice, SLICE_SIZE, true);
        }
        assert_eq!(VMM_FREE_CALLS.load(Ordering::SeqCst), frees_before + 1);
        assert_eq!(VMM_POOL.page_prot(vmm_slice), None);

        reset_kernel_state_for_test();
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn kernel_higher_half_page_map_key_translation() {
        reset_kernel_state_for_test();
        VA_BASE.store(X86_64_HIGHER_HALF_BASE, Ordering::Release);

        let l1_limit = 1usize << layout::PAGE_MAP_L1_BITS;

        // Higher-half PAGE_OFFSET and kernel .bss addresses fit cleanly inside 47-bit page map.
        for va in [
            0xFFFF_8000_0000_0000usize,
            0xFFFF_8000_0010_0000usize,
            0xFFFF_FFFF_8010_0000usize,
            0xFFFF_FFFF_FFFF_0000usize,
        ] {
            let key = KernelMemory::page_map_key(va);
            let (l1, _l2) = layout::page_map_split(key, SLICE_SHIFT, layout::PAGE_MAP_L2_BITS);
            assert!(
                l1 < l1_limit,
                "higher-half VA {va:#x} exceeded L1 bounds: l1={l1}"
            );
        }

        // Lower-half user/foreign addresses map out of bounds (rejected cleanly by page_map::get).
        for foreign in [
            0usize,
            0x0000_0000_0040_0000usize,
            0x0000_7FFF_FFFF_F000usize,
        ] {
            let key = KernelMemory::page_map_key(foreign);
            let (l1, _l2) = layout::page_map_split(key, SLICE_SHIFT, layout::PAGE_MAP_L2_BITS);
            assert!(
                l1 >= l1_limit,
                "lower-half foreign VA {foreign:#x} must map past L1 bounds"
            );
        }

        reset_kernel_state_for_test();
    }

    #[test]
    fn kernel_per_cpu_tls_and_irq_guard_reentrancy() {
        reset_kernel_state_for_test();
        IRQ_SAVE_CALLS.store(0, Ordering::SeqCst);
        IRQ_RESTORE_CALLS.store(0, Ordering::SeqCst);
        assert!(install_hooks(&MOCK_VMM_HOOKS));

        // Test built-in cache-line-padded per-CPU TLS table across 4 simulated CPUs.
        let slot: PlatformTlsSlot<KernelTls> = PlatformTlsSlot::new();
        slot.ensure(None);
        assert!(slot.is_ready());

        for cpu in 0..4usize {
            SIM_CPU_ID.with(|c| c.set(cpu));
            assert_eq!(KernelPlatform::thread_id(), (cpu + 1) as u32);
            let marker = ptr::without_provenance_mut::<c_void>((cpu + 1) * 0x1000);
            unsafe {
                slot.set(marker);
                assert_eq!(slot.get(), marker);
            }
        }
        // Re-verify isolation across CPUs.
        for cpu in 0..4usize {
            SIM_CPU_ID.with(|c| c.set(cpu));
            let expected = ptr::without_provenance_mut::<c_void>((cpu + 1) * 0x1000);
            unsafe {
                assert_eq!(slot.get(), expected);
            }
        }

        // Test nested IrqGuard save/restore discipline (prevents same-CPU ISR deadlock).
        SIM_IRQ_DEPTH.with(|d| assert_eq!(d.get(), 0));
        {
            let g1 = IrqGuard::new();
            assert_eq!(g1.saved_flags(), 0);
            SIM_IRQ_DEPTH.with(|d| assert_eq!(d.get(), 1));
            {
                let g2 = IrqGuard::new();
                assert_eq!(g2.saved_flags(), 1);
                SIM_IRQ_DEPTH.with(|d| assert_eq!(d.get(), 2));
            }
            SIM_IRQ_DEPTH.with(|d| assert_eq!(d.get(), 1));
        }
        SIM_IRQ_DEPTH.with(|d| assert_eq!(d.get(), 0));
        assert_eq!(IRQ_SAVE_CALLS.load(Ordering::SeqCst), 2);
        assert_eq!(IRQ_RESTORE_CALLS.load(Ordering::SeqCst), 2);

        // Test custom per-CPU slot accessor hooks (GSBASE / TPIDR_EL1 style).
        reset_kernel_state_for_test();
        assert!(install_hooks(&MOCK_CUSTOM_TLS_HOOKS));
        let custom_slot: PlatformTlsSlot<KernelTls> = PlatformTlsSlot::new();
        custom_slot.ensure(None);
        let p = ptr::without_provenance_mut::<c_void>(0xCAFE_0000);
        unsafe {
            custom_slot.set(p);
            assert_eq!(custom_slot.get(), p);
        }

        reset_kernel_state_for_test();
    }

    #[cfg(not(miri))]
    #[test]
    fn kernel_multicpu_cross_cpu_free_guards_canaries_and_irq_stress() {
        reset_kernel_state_for_test();
        VMM_FORCE_OOM.store(false, Ordering::SeqCst);
        VMM_PROTECT_CALLS.store(0, Ordering::SeqCst);
        VMM_UNPROTECT_CALLS.store(0, Ordering::SeqCst);
        assert!(install_hooks(&MOCK_VMM_HOOKS));
        KernelPlatform::init();

        // 1. Concurrent 4-CPU stress: each simulated CPU has isolated KernelTls,
        //    takes IrqGuard critical sections, exercises VMM slice alloc/guard/free,
        //    and hands off live ElyMalloc blocks to a neighbor CPU for lock-free
        //    cross-CPU remote free().
        const CPUS: usize = 4;
        const ITEMS_PER_CPU: usize = 128;

        let mut txs = Vec::with_capacity(CPUS);
        let mut rxs = Vec::with_capacity(CPUS);
        for _ in 0..CPUS {
            let (tx, rx) = mpsc::channel::<(core::sync::atomic::AtomicPtr<u8>, u8)>();
            txs.push(tx);
            rxs.push(rx);
        }

        let shared_slot = &PER_CPU_TLS;
        let _ = shared_slot;

        let mut handles = Vec::with_capacity(CPUS);
        for cpu in 0..CPUS {
            let tx = txs[(cpu + 1) % CPUS].clone();
            let rx = rxs.remove(0);
            handles.push(thread::spawn(move || {
                SIM_CPU_ID.with(|c| c.set(cpu));
                assert_eq!(KernelPlatform::thread_id(), (cpu + 1) as u32);

                // Exercise KernelMemory guard-page protect/unprotect under IrqGuard.
                {
                    let _irq = IrqGuard::new();
                    SIM_IRQ_DEPTH.with(|d| assert!(d.get() >= 1));
                    let slice = unsafe {
                        KernelMemory::alloc_aligned(
                            SLICE_SIZE,
                            SLICE_SIZE,
                            PROT_READ | PROT_WRITE,
                            0,
                        )
                    };
                    if !slice.is_null() {
                        unsafe {
                            assert!(KernelMemory::protect(slice, KERNEL_PAGE_SIZE));
                            assert_eq!(VMM_POOL.page_prot(slice), Some(PROT_NONE));
                            assert!(KernelMemory::unprotect(slice, KERNEL_PAGE_SIZE));
                            KernelMemory::free_pages(slice, SLICE_SIZE, true);
                        }
                    }
                }
                SIM_IRQ_DEPTH.with(|d| assert_eq!(d.get(), 0));

                // Allocate blocks on this CPU and send to neighbor CPU for remote free.
                for i in 0..ITEMS_PER_CPU {
                    let _irq = IrqGuard::new();
                    let sz = ((i * 19 + cpu * 7) % 240) + 1;
                    let tag = ((cpu * 53 + i) & 0xFF) as u8;
                    unsafe {
                        let p = mi::malloc(sz);
                        assert!(!p.is_null());
                        assert_eq!(mi::usable_size(p), sz);
                        ptr::write_bytes(p, tag, sz);
                        tx.send((core::sync::atomic::AtomicPtr::new(p), tag))
                            .unwrap();
                    }
                }
                drop(tx);

                // Receive blocks allocated on previous CPU and free them remotely.
                let mut freed = 0usize;
                for (p, tag) in rx {
                    let _irq = IrqGuard::new();
                    let p = p.into_inner();
                    unsafe {
                        assert_eq!(*p, tag);
                        mi::free(p);
                    }
                    freed += 1;
                }
                assert_eq!(freed, ITEMS_PER_CPU);
            }));
        }
        drop(txs);
        for h in handles {
            h.join().unwrap();
        }
        assert!(VMM_PROTECT_CALLS.load(Ordering::SeqCst) >= CPUS);
        assert!(VMM_UNPROTECT_CALLS.load(Ordering::SeqCst) >= CPUS);

        // 2. Verify MI_SECURE canary overflow (EFAULT) & double-free (EAGAIN) inside
        //    an isolated heap so intentionally un-recycled corrupted blocks do not
        //    pollute global abandoned pages seen by subsequent tests.
        static LAST_ERR: AtomicI32 = AtomicI32::new(0);
        unsafe extern "C" fn capture_err(err: i32, _arg: *mut c_void) {
            LAST_ERR.store(err, Ordering::SeqCst);
        }
        mi_hooks::register_error(capture_err as *mut c_void, ptr::null_mut());

        unsafe {
            let h = crate::heap_new();
            assert!(!h.is_null());

            LAST_ERR.store(0, Ordering::SeqCst);
            let p = crate::heap_malloc(h, 33);
            assert!(!p.is_null());
            *p.add(33) ^= 0xFF;
            mi::free(p);
            assert_eq!(LAST_ERR.load(Ordering::SeqCst), crate::os::EFAULT);

            LAST_ERR.store(0, Ordering::SeqCst);
            let q = crate::heap_malloc(h, 48);
            assert!(!q.is_null());
            mi::free(q);
            mi::free(q);
            assert_eq!(LAST_ERR.load(Ordering::SeqCst), crate::os::EAGAIN);

            crate::heap_destroy(h);
            crate::collect_all(true);
        }
        mi_hooks::register_error(ptr::null_mut(), ptr::null_mut());

        reset_kernel_state_for_test();
    }

    #[cfg(not(miri))]
    #[test]
    fn kernel_theap_entrypoints_hold_irq_guard_and_restore() {
        use core::alloc::{GlobalAlloc, Layout};

        static TRACK_VMM_IRQ: AtomicBool = AtomicBool::new(false);
        static MIN_IRQ_DEPTH_IN_VMM: AtomicUsize = AtomicUsize::new(usize::MAX);
        static VMM_IRQ_CHECK_CALLS: AtomicUsize = AtomicUsize::new(0);

        struct IrqTrackingVmm;
        // SAFETY: Delegates directly to `MockKernelVmm` while asserting IRQs
        // stay masked across allocator-initiated VMM calls and nesting works.
        unsafe impl KernelVmm for IrqTrackingVmm {
            const VA_BASE: usize = 0;
            const VA_BITS: usize = 47;
            unsafe fn alloc_pages(size: usize, align: usize, prot: i32) -> *mut u8 {
                if TRACK_VMM_IRQ.load(Ordering::Acquire) {
                    let depth = SIM_IRQ_DEPTH.with(|d| d.get());
                    MIN_IRQ_DEPTH_IN_VMM.fetch_min(depth, Ordering::SeqCst);
                    VMM_IRQ_CHECK_CALLS.fetch_add(1, Ordering::SeqCst);
                    let _nested = crate::spin::IrqGuard::new();
                    assert_eq!(SIM_IRQ_DEPTH.with(|d| d.get()), depth + 1);
                }
                MockKernelVmm::alloc_pages(size, align, prot)
            }
            unsafe fn free_pages(ptr: *mut u8, size: usize, committed: bool) {
                if TRACK_VMM_IRQ.load(Ordering::Acquire) {
                    let depth = SIM_IRQ_DEPTH.with(|d| d.get());
                    MIN_IRQ_DEPTH_IN_VMM.fetch_min(depth, Ordering::SeqCst);
                    VMM_IRQ_CHECK_CALLS.fetch_add(1, Ordering::SeqCst);
                }
                MockKernelVmm::free_pages(ptr, size, committed);
            }
            fn cpu_id() -> usize {
                MockKernelVmm::cpu_id()
            }
            fn irq_save() -> usize {
                MockKernelVmm::irq_save()
            }
            unsafe fn irq_restore(flags: usize) {
                MockKernelVmm::irq_restore(flags);
            }
        }
        static TRACK_HOOKS: KernelHooks = KernelHooks::from_vmm::<IrqTrackingVmm>();

        fn check_irq_balanced(
            prev_save: usize,
            prev_restore: usize,
            label: &str,
        ) -> (usize, usize) {
            let saves = IRQ_SAVE_CALLS.load(Ordering::SeqCst);
            let restores = IRQ_RESTORE_CALLS.load(Ordering::SeqCst);
            assert!(saves > prev_save, "{label}: expected irq_save to run");
            assert_eq!(
                saves - prev_save,
                restores - prev_restore,
                "{label}: unbalanced irq_save/irq_restore"
            );
            assert_eq!(
                SIM_IRQ_DEPTH.with(|d| d.get()),
                0,
                "{label}: leaked IRQ mask"
            );
            (saves, restores)
        }

        struct TestResetGuard;
        impl Drop for TestResetGuard {
            fn drop(&mut self) {
                TRACK_VMM_IRQ.store(false, Ordering::Release);
                TRACK_IRQ_DISPATCH.store(false, Ordering::Release);
                reset_kernel_state_for_test();
            }
        }

        reset_kernel_state_for_test();
        let _reset = TestResetGuard;
        SIM_CPU_ID.with(|c| c.set(0));
        SIM_IRQ_DEPTH.with(|d| d.set(0));
        IRQ_SAVE_CALLS.store(0, Ordering::SeqCst);
        IRQ_RESTORE_CALLS.store(0, Ordering::SeqCst);
        MIN_IRQ_DEPTH_IN_VMM.store(usize::MAX, Ordering::SeqCst);
        VMM_IRQ_CHECK_CALLS.store(0, Ordering::SeqCst);
        TRACK_VMM_IRQ.store(true, Ordering::Release);
        TRACK_IRQ_DISPATCH.store(true, Ordering::Release);
        assert!(install_hooks(&TRACK_HOOKS));

        let a = crate::global::ElyMalloc;
        let (mut s, mut r) = (0, 0);
        // SAFETY: Valid layouts and live pointers freed exactly once.
        unsafe {
            let l1 = Layout::from_size_align(64, 16).unwrap();
            let p1 = a.alloc(l1);
            assert!(!p1.is_null());
            (s, r) = check_irq_balanced(s, r, "GlobalAlloc::alloc");

            let p2 = a.alloc_zeroed(l1);
            assert!(!p2.is_null());
            (s, r) = check_irq_balanced(s, r, "GlobalAlloc::alloc_zeroed");

            let p1 = a.realloc(p1, l1, 128);
            assert!(!p1.is_null());
            (s, r) = check_irq_balanced(s, r, "GlobalAlloc::realloc(<=16)");

            let l_big = Layout::from_size_align(96, 64).unwrap();
            let p3 = a.alloc(l_big);
            assert!(!p3.is_null());
            let p3 = a.realloc(p3, l_big, 512);
            assert!(!p3.is_null());
            (s, r) = check_irq_balanced(s, r, "GlobalAlloc::realloc(>16)");

            a.dealloc(p3, Layout::from_size_align(512, 64).unwrap());
            a.dealloc(p2, l1);
            a.dealloc(p1, Layout::from_size_align(128, 16).unwrap());
            (s, r) = check_irq_balanced(s, r, "GlobalAlloc::dealloc");

            let q1 = mi::malloc(48);
            assert!(!q1.is_null());
            (s, r) = check_irq_balanced(s, r, "alloc::malloc");
            let q2 = mi::malloc_aligned(80, 64);
            assert!(!q2.is_null());
            (s, r) = check_irq_balanced(s, r, "alloc::malloc_aligned");
            let q3 = mi::calloc(4, 16);
            assert!(!q3.is_null());
            (s, r) = check_irq_balanced(s, r, "alloc::calloc");
            let q1 = mi::realloc(q1, 160);
            assert!(!q1.is_null());
            (s, r) = check_irq_balanced(s, r, "alloc::realloc");
            mi::free(q1);
            (s, r) = check_irq_balanced(s, r, "alloc::free");
            mi::free_size(q2, 80);
            (s, r) = check_irq_balanced(s, r, "alloc::free_size");
            mi::free_size_aligned(q3, 64, 16);
            (s, r) = check_irq_balanced(s, r, "alloc::free_size_aligned");
            mi::collect(true);
            (s, r) = check_irq_balanced(s, r, "alloc::collect");

            let th = crate::tls::default_theap();
            assert!(!th.is_null());
            let t1 = crate::heap::theap_malloc(th, 32);
            assert!(!t1.is_null());
            (s, r) = check_irq_balanced(s, r, "heap::theap_malloc");
            let t2 = crate::heap::theap_malloc_aligned(th, 48, 64);
            assert!(!t2.is_null());
            (s, r) = check_irq_balanced(s, r, "heap::theap_malloc_aligned");
            mi::free(t1);
            mi::free(t2);
            crate::heap::theap_collect(th, true);
            (s, r) = check_irq_balanced(s, r, "heap::theap_collect");

            // Also verify nested IrqGuard across KernelMemory VMM hooks directly.
            let _outer = crate::spin::IrqGuard::new();
            let slice =
                KernelMemory::alloc_aligned(SLICE_SIZE, SLICE_SIZE, PROT_READ | PROT_WRITE, 0);
            assert!(!slice.is_null());
            KernelMemory::free_pages(slice, SLICE_SIZE, true);
            drop(_outer);
            let _ = check_irq_balanced(s, r, "KernelMemory under IrqGuard");
        }
        assert!(
            VMM_IRQ_CHECK_CALLS.load(Ordering::SeqCst) >= 2,
            "expected VMM alloc+free calls"
        );
        assert!(
            MIN_IRQ_DEPTH_IN_VMM.load(Ordering::SeqCst) >= 1,
            "VMM hook invoked with IRQs enabled"
        );
    }
}
