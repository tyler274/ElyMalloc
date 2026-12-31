//! Public allocation entry points (`alloc.c` / `free.c` / POSIX).
//!
//! Fast path: TLS theap → size class → pop `local_free`. `free` looks up the
//! page map, checks padding, then either `push_local` (same thread) or
//! `push_thread_free`.
//!
//! During TLS key creation, [`malloc`] uses a static 256 KiB bump so libc
//! cannot recurse into us (`IN_BOOTSTRAP`). `malloc(0)` still returns a unique
//! non-null block. `realloc(p, 0)` frees `p` and returns a fresh `malloc(0)`.

use crate::bin;
use crate::heap;
use crate::mem;
use crate::os;
use crate::page::{self, PAGE_MAGIC};
use crate::page_map;
use crate::ptrx;
use crate::quarantine;
use crate::tls;
use crate::PTR_SIZE;
use core::ffi::c_char;
use core::ptr;
use core::sync::atomic::{AtomicUsize, Ordering};

const BOOT_SIZE: usize = 256 * 1024;
static mut BOOT_MEM: [u8; BOOT_SIZE] = [0; BOOT_SIZE];
static BOOT_POS: AtomicUsize = AtomicUsize::new(0);

unsafe fn bootstrap_alloc(size: usize) -> *mut u8 {
    let size = crate::align_up(size.max(1), 16);
    loop {
        let pos = BOOT_POS.load(Ordering::Relaxed);
        let aligned = crate::align_up(pos, 16);
        let new_pos = aligned.saturating_add(size);
        if new_pos > BOOT_SIZE {
            break;
        }
        if BOOT_POS
            .compare_exchange_weak(pos, new_pos, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
        {
            return (&raw mut BOOT_MEM).cast::<u8>().add(aligned);
        }
    }
    // Bump exhausted: a dedicated anonymous map (never goes through malloc).
    // `free` of these pointers is a no-op (not in the page map).
    let raw = os::Mapping::anon(size.max(os::page_size()))
        .map(|m| m.leak())
        .unwrap_or(ptr::null_mut());
    if raw.is_null() {
        os::enomem();
    }
    raw
}

/// Process init (also called from the first `malloc`).
pub fn init() {
    crate::init();
}

#[inline]
unsafe fn heap() -> *mut heap::ThreadHeap {
    tls::default_theap()
}

/// When TLS heap create is in flight or failed, still serve small allocs.
unsafe fn malloc_aligned_fallback(size: usize, align: usize) -> *mut u8 {
    let Some(align) = validate_align(align, true) else {
        return ptr::null_mut();
    };
    let total = size.saturating_add(align);
    let raw = bootstrap_alloc(total);
    if raw.is_null() {
        return ptr::null_mut();
    }
    crate::align_up(raw as usize, align) as *mut u8
}

fn checked_calloc_size(count: usize, size: usize) -> Option<usize> {
    let total = count.checked_mul(size);
    if total.is_none() {
        os::enomem();
    }
    total
}

fn checked_reallocarr_size(count: usize, size: usize) -> Option<usize> {
    let total = count.checked_mul(size);
    if total.is_none() {
        os::set_errno(os::EOVERFLOW);
    }
    total
}

fn checked_pvalloc_size(size: usize) -> Option<(usize, usize)> {
    let ps = os::page_size();
    let rounded = crate::layout::pvalloc_size(size, ps);
    if rounded.is_none() {
        os::enomem();
    }
    rounded.map(|r| (r, ps))
}

fn checked_reallocarray_size(count: usize, size: usize) -> Option<usize> {
    let total = crate::layout::reallocarray_size(count, size);
    if total.is_none() {
        os::enomem();
    }
    total
}

fn checked_posix_memalign_align(align: usize) -> bool {
    if !crate::layout::posix_memalign_align_ok(align) {
        os::einval();
        false
    } else {
        true
    }
}

fn is_aligned_at(addr: usize, align: usize, offset: usize) -> bool {
    if offset.is_multiple_of(align) {
        addr.is_multiple_of(align)
    } else {
        addr.wrapping_add(offset).is_multiple_of(align)
    }
}

fn current_heap_ptr() -> *mut heap::Heap {
    let done = tls::is_thread_done();
    // SAFETY: `heap_main()` and `default_theap()` return valid heap pointers or null.
    unsafe {
        if done {
            heap::heap_main()
        } else {
            heap::theap_get_heap(tls::default_theap())
        }
    }
}

fn validate_align(align: usize, allow_zero: bool) -> Option<usize> {
    let a = if allow_zero && align == 0 { 16 } else { align };
    if a == 0 || !a.is_power_of_two() {
        os::einval();
        None
    } else {
        Some(a)
    }
}

fn check_max_alloc(size: usize) -> bool {
    if !crate::layout::max_alloc_ok(size) {
        os::enomem();
        false
    } else {
        true
    }
}

/// `malloc`: aligned to [`crate::MAX_ALIGN_SIZE`]. Null on OOM (`ENOMEM`).
///
/// # Safety
/// The returned region is uninitialized of length `size`. The padding trailer
/// after the user size is not part of the usable range.
#[inline]
pub unsafe fn malloc(size: usize) -> *mut u8 {
    let _irq = crate::spin::IrqGuard::new();
    if tls::in_recursive_setup() {
        return bootstrap_alloc(size);
    }
    if tls::IN_BOOTSTRAP.load(Ordering::Acquire) {
        while !crate::is_init_done() {
            core::hint::spin_loop();
        }
    }
    crate::init();
    if !check_max_alloc(size) {
        return ptr::null_mut();
    }
    if tls::is_thread_done() {
        return heap::done_malloc(size);
    }
    let h = heap();
    if h.is_null() {
        return bootstrap_alloc(size);
    }
    heap::theap_malloc(h, size)
}

/// Word-size small alloc (`mi_wmalloc_small`): `wsize * size_of::<usize>()`.
pub unsafe fn wmalloc_small(wsize: usize) -> *mut u8 {
    malloc(wsize.saturating_mul(PTR_SIZE))
}

/// Zeroed word-size small alloc (`mi_wzalloc_small`).
pub unsafe fn wzalloc_small(wsize: usize) -> *mut u8 {
    let n = wsize.saturating_mul(PTR_SIZE);
    let p = malloc(n);
    if !p.is_null() {
        mem::zero_user(p, n);
    }
    p
}

/// Allocate `count * size` zeroed bytes. Returns null on overflow or failure.
///
/// ```
/// use elymalloc::{calloc, free};
///
/// // SAFETY: read only the four zeroed bytes, then release the block once.
/// unsafe {
///     let p = calloc(4, 1);
///     assert!(!p.is_null());
///     assert_eq!(core::slice::from_raw_parts(p, 4), &[0; 4]);
///     free(p);
/// }
/// ```
///
/// # Safety
/// Follow [`malloc`]'s bounds and lifetime rules. Zero bytes are not a valid
/// representation of every Rust type.
#[inline]
pub unsafe fn calloc(count: usize, size: usize) -> *mut u8 {
    let Some(total) = checked_calloc_size(count, size) else {
        return ptr::null_mut();
    };
    let p = malloc(total);
    if !p.is_null() && total != 0 {
        // Zero outside malloc's IrqGuard so large allocations do not stall IRQs.
        mem::fill(p, 0, total);
    }
    p
}

/// `realloc`: null `p` is `malloc`; `newsize == 0` frees and returns `malloc(0)`.
/// For nonzero `newsize`, failure returns null and leaves `p` live. Success
/// preserves the common prefix; newly added bytes are uninitialized.
///
/// # Safety
/// Pass null or a pointer satisfying [`free`]'s requirements. On success use
/// only the returned pointer, even if the address did not change. A zero-size
/// request consumes the original block even when the result is null.
pub unsafe fn realloc(p: *mut u8, newsize: usize) -> *mut u8 {
    let _irq = crate::spin::IrqGuard::new();
    if p.is_null() {
        return malloc(newsize);
    }
    if newsize == 0 {
        free(p);
        return malloc(0);
    }
    crate::init();
    let page = page_map::get(p);
    let usable = usable_size(p as *const u8);
    let cur_heap = current_heap_ptr();
    let same_heap = heap::heap_of(p as *const u8) == cur_heap;
    if same_heap && !page.is_null() && (*page).magic == PAGE_MAGIC {
        if page::realloc_is_in_place(page, usable, newsize) {
            page::shrink_in_place(page, p, newsize, usable);
            return p;
        }
        if newsize > usable && page::try_realloc_in_place(p, newsize) {
            return p;
        }
    }
    let q = malloc(newsize);
    if q.is_null() {
        return ptr::null_mut();
    }
    let n = usable.min(newsize);
    mem::copy(q, p, n);
    free(p);
    q
}

/// BSD `reallocf`: on failure, free the original pointer.
pub unsafe fn reallocf(p: *mut u8, newsize: usize) -> *mut u8 {
    let q = realloc(p, newsize);
    if q.is_null() && !p.is_null() && newsize != 0 {
        free(p);
    }
    q
}

/// In-place grow/shrink, or NULL if the existing block is too small.
pub unsafe fn expand(p: *mut u8, newsize: usize) -> *mut u8 {
    if p.is_null() {
        return ptr::null_mut();
    }
    if usable_size(p as *const u8) >= newsize {
        p
    } else {
        ptr::null_mut()
    }
}

/// Release a block, possibly from another thread. Null is a no-op.
///
/// # Safety
/// Pass null or the base pointer of a live ElyMalloc allocation. Ensure all
/// accesses have ended, including on other threads. Never use the block again
/// or pass it to another deallocator.
pub unsafe fn free(p: *mut u8) {
    if p.is_null() {
        return;
    }
    let _irq = crate::spin::IrqGuard::new();
    crate::init();
    if quarantine::contains(p) {
        os::eagain();
        return;
    }
    let page = page_map::get(p);
    if page.is_null() {
        return;
    }
    if (*page).magic != PAGE_MAGIC || !page::contains(page, p) {
        return;
    }
    if !(*page).is_guarded() && !page::is_block_start(page, p) {
        return;
    }
    crate::profile::on_free(p);
    let Some(user) = page::check_free_and_user(page, p) else {
        return;
    };
    if quarantine::zero_on_free() && user != 0 {
        mem::fill(p, 0, user);
    }
    let usable = page::stat_size(page);
    crate::stats::malloc_sub(usable);
    let owner = (*page).heap.load(core::sync::atomic::Ordering::Acquire);
    if !owner.is_null() {
        (*owner).stats.sub_malloc(usable);
    }
    let arena = (*page).arena;
    if !arena.is_null() && crate::arena::is_valid(arena) {
        (*arena).quota.release(usable);
    }
    if (*page).capacity == 1 {
        heap::unlink_huge(owner, page);
        page::destroy(page);
        return;
    }
    // Avoid constructing the 1 KiB `quarantine::Insert<32>` stack frame on the
    // default fast path when quarantine is disabled.
    if quarantine::cap_bytes() == 0 {
        recycle_block(page, p, owner);
        return;
    }
    free_quarantine_slow(page, p, user, owner);
}

#[cold]
unsafe fn free_quarantine_slow(
    page: *mut page::Page,
    p: *mut u8,
    user: usize,
    owner: *mut heap::ThreadHeap,
) {
    match quarantine::push(p, user) {
        quarantine::Insert::Duplicate => {
            os::eagain();
        }
        quarantine::Insert::Bypass => recycle_block(page, p, owner),
        quarantine::Insert::BypassWith { evicted, n } => {
            recycle_slots(&evicted[..n]);
            recycle_block(page, p, owner);
        }
        quarantine::Insert::Held { evicted, n } => {
            recycle_slots(&evicted[..n]);
        }
    }
}

unsafe fn recycle_slots(slots: &[quarantine::Slot]) {
    for s in slots {
        if s.ptr == 0 {
            continue;
        }
        let p = s.ptr as *mut u8;
        let page = page_map::get(p);
        if page.is_null() || (*page).magic != PAGE_MAGIC {
            continue;
        }
        let owner = (*page).heap.load(core::sync::atomic::Ordering::Acquire);
        recycle_block(page, p, owner);
    }
}

#[inline]
unsafe fn recycle_block(page: *mut page::Page, p: *mut u8, owner: *mut heap::ThreadHeap) {
    let h = tls::default_theap();
    if owner == h && !h.is_null() {
        page::push_local(page, p);
        heap::maybe_retire(h, page);
    } else {
        let th = tls::thread_heap();
        if owner == th && !th.is_null() {
            page::push_local(page, p);
            heap::maybe_retire(th, page);
        } else {
            page::push_thread_free(page, p);
        }
    }
}

/// Recycle every delayed-free block on this thread (collect / thread exit).
pub(crate) unsafe fn flush_quarantine() {
    let _irq = crate::spin::IrqGuard::new();
    let mut buf = [quarantine::Slot { ptr: 0, size: 0 }; 32];
    let n = quarantine::drain(&mut buf);
    recycle_slots(&buf[..n]);
}

/// Byte-precise user size from the padding trailer (`mi_usable_size`).
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub fn usable_size(p: *const u8) -> usize {
    unsafe {
        if p.is_null() {
            return 0;
        }
        crate::init();
        let page = page_map::get(p);
        if page.is_null() || (*page).magic != PAGE_MAGIC {
            return 0;
        }
        page::usable_size(page, p)
    }
}

/// Allocated block size (`mi_allocated_size`).
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub fn allocated_size(p: *const u8) -> usize {
    unsafe {
        if p.is_null() {
            return 0;
        }
        crate::init();
        let page = page_map::get(p);
        if page.is_null() || (*page).magic != PAGE_MAGIC {
            return 0;
        }
        page::allocated_size(page, p)
    }
}

/// Size class that would be used for `size` (`mi_good_size`).
pub fn good_size(size: usize) -> usize {
    crate::init();
    bin::good_size(size)
}

/// `mi_malloc_aligned`: `align` must be a power of two. `align == 0` is treated
/// as 16 (`nothrow` `operator new` / LLVM `BumpPtrAllocator` have used 0).
pub unsafe fn malloc_aligned(size: usize, align: usize) -> *mut u8 {
    let _irq = crate::spin::IrqGuard::new();
    let Some(align) = validate_align(align, true) else {
        return ptr::null_mut();
    };
    if tls::in_recursive_setup() {
        return malloc_aligned_fallback(size, align);
    }
    crate::init();
    if !check_max_alloc(size) {
        return ptr::null_mut();
    }
    if tls::is_thread_done() {
        return heap::done_malloc_aligned(size, align);
    }
    let h = heap();
    if h.is_null() {
        return malloc_aligned_fallback(size, align);
    }
    heap::theap_malloc_aligned(h, size, align)
}

/// `posix_memalign`: `align` must be a power of two ≥ pointer size.
pub unsafe fn posix_memalign(out: *mut *mut u8, align: usize, size: usize) -> i32 {
    if out.is_null() {
        return os::EINVAL;
    }
    if !checked_posix_memalign_align(align) {
        return os::EINVAL;
    }
    let p = malloc_aligned(size, align);
    if p.is_null() {
        os::enomem();
        return os::ENOMEM;
    }
    *out = p;
    0
}

/// `memalign`: same as [`malloc_aligned`].
pub unsafe fn memalign(align: usize, size: usize) -> *mut u8 {
    malloc_aligned(size, align)
}

/// C17 (DR 460) `aligned_alloc`: `align` must be a non-zero power of two;
/// `size` need not be a multiple of `align` (matches glibc, musl, C mimalloc,
/// and GNU coreutils `dd bs=24`).
pub unsafe fn aligned_alloc(align: usize, size: usize) -> *mut u8 {
    let Some(align) = validate_align(align, false) else {
        return ptr::null_mut();
    };
    malloc_aligned(size, align)
}

/// Page-aligned (`valloc`) / rounded up to a page (`pvalloc`).
pub unsafe fn valloc(size: usize) -> *mut u8 {
    malloc_aligned(size, os::page_size())
}

pub unsafe fn pvalloc(size: usize) -> *mut u8 {
    let Some((rounded, ps)) = checked_pvalloc_size(size) else {
        return ptr::null_mut();
    };
    malloc_aligned(rounded, ps)
}

/// `reallocarray`: `ENOMEM` if `count * size` overflows.
pub unsafe fn reallocarray(p: *mut u8, count: usize, size: usize) -> *mut u8 {
    let Some(total) = checked_reallocarray_size(count, size) else {
        return ptr::null_mut();
    };
    realloc(p, total)
}

/// `reallocarr`: writes the new pointer back through `p`.
/// Zero count or size frees `*p` and sets `*p = NULL`; overflow returns `EOVERFLOW`
/// leaving `*p` untouched (NetBSD / mimalloc v3.7.2).
pub unsafe fn reallocarr(p: *mut *mut u8, count: usize, size: usize) -> i32 {
    if p.is_null() {
        os::einval();
        return os::EINVAL;
    }
    if count == 0 || size == 0 {
        free(*p);
        *p = ptr::null_mut();
        return 0;
    }
    let Some(total) = checked_reallocarr_size(count, size) else {
        return os::EOVERFLOW;
    };
    let q = realloc(*p, total);
    if q.is_null() {
        return os::ENOMEM;
    }
    *p = q;
    0
}

/// Heap copy of a C string, including the NUL.
pub unsafe fn strdup(s: *const c_char) -> *mut c_char {
    if s.is_null() {
        return ptr::null_mut();
    }
    let n = libc_strlen(s);
    let p = malloc(n + 1) as *mut c_char;
    if p.is_null() {
        return ptr::null_mut();
    }
    ptr::copy_nonoverlapping(s, p, n + 1);
    p
}

pub unsafe fn strndup(s: *const c_char, n: usize) -> *mut c_char {
    if s.is_null() {
        return ptr::null_mut();
    }
    let mut len = 0usize;
    while len < n && *s.add(len) != 0 {
        len += 1;
    }
    let p = malloc(len + 1) as *mut c_char;
    if p.is_null() {
        return ptr::null_mut();
    }
    ptr::copy_nonoverlapping(s, p, len);
    *p.add(len) = 0;
    p
}

unsafe fn libc_strlen(s: *const c_char) -> usize {
    let mut n = 0usize;
    while *s.add(n) != 0 {
        n += 1;
    }
    n
}

/// `mi_collect` on the default theap.
pub unsafe fn collect(force: bool) {
    let _irq = crate::spin::IrqGuard::new();
    crate::init();
    let h = tls::default_theap();
    heap::collect_heap(h, force);
}

/// C `MI_SMALL_SIZE_MAX` (128 words).
pub const SMALL_SIZE_MAX: usize = 128 * PTR_SIZE;

/// Size-hinted free. Reports `EINVAL` if `size` is larger than the usable
/// size (C debug `mi_free_size`), then still frees. Guarded blocks skip the
/// size checks (C: a sampled guard may over-size a small request).
pub unsafe fn free_size(p: *mut u8, size: usize) {
    if p.is_null() {
        return;
    }
    let _irq = crate::spin::IrqGuard::new();
    crate::init();
    let page = page_map::get(p);
    if page.is_null() || (*page).magic != PAGE_MAGIC {
        return;
    }
    let guarded = (*page).is_guarded();
    let usable = page::usable_size(page, p);
    if !guarded && size > usable {
        os::einval();
        free(p);
        return;
    }
    if !guarded
        && size <= SMALL_SIZE_MAX
        && (*page).block_size > good_size(SMALL_SIZE_MAX).saturating_add(crate::PADDING_SIZE)
    {
        os::einval();
        free(p);
        return;
    }
    free(p);
}

/// Like [`free_size`], also `EINVAL` if `p` is not `alignment`-aligned.
pub unsafe fn free_size_aligned(p: *mut u8, size: usize, alignment: usize) {
    if !p.is_null() && alignment != 0 && !ptrx::addr_mut(p).is_multiple_of(alignment) {
        os::einval();
    }
    free_size(p, size);
}

/// `mi_collect_reduce`: this rewrite force-collects every heap.
pub unsafe fn collect_reduce(_target_thread_owned: usize) {
    let _irq = crate::spin::IrqGuard::new();
    heap::collect_all(true);
}

/// `mi_malloc_aligned` with a non-zero `offset` (`(p + offset) % align == 0`).
pub unsafe fn malloc_aligned_at(size: usize, align: usize, offset: usize) -> *mut u8 {
    let _irq = crate::spin::IrqGuard::new();
    crate::init();
    let Some(align) = validate_align(align, false) else {
        return ptr::null_mut();
    };
    if offset.is_multiple_of(align) {
        return malloc_aligned(size, align);
    }
    if tls::is_thread_done() {
        return heap::done_malloc_aligned_at(size, align, offset);
    }
    let h = heap();
    if h.is_null() {
        return ptr::null_mut();
    }
    heap::theap_malloc_aligned_at(h, size, align, offset)
}

/// Zeroing realloc with explicit `oldsize` (`mi_rezalloc_sized`): copies
/// `min(oldsize, usable, newsize)` bytes and zeros `[copy..new_usable)`.
pub unsafe fn rezalloc_sized(p: *mut u8, oldsize: usize, newsize: usize) -> *mut u8 {
    let _irq = crate::spin::IrqGuard::new();
    if p.is_null() {
        return calloc(1, newsize);
    }
    let usable = usable_size(p as *const u8);
    let old = oldsize.min(usable);
    let page = page_map::get(p);
    let cur_heap = current_heap_ptr();
    let same_heap = heap::heap_of(p as *const u8) == cur_heap;
    if same_heap && !page.is_null() && (*page).magic == PAGE_MAGIC {
        if page::realloc_is_in_place(page, usable, newsize) {
            if newsize > old && usable > old {
                mem::fill(p.add(old), 0, usable - old);
            }
            page::shrink_in_place(page, p, newsize, usable);
            return p;
        }
        if newsize > usable && page::try_realloc_in_place(p, newsize) {
            let new_usable = usable_size(p as *const u8);
            if new_usable > old {
                mem::fill(p.add(old), 0, new_usable - old);
            }
            return p;
        }
    }
    let q = malloc(newsize);
    if q.is_null() {
        return ptr::null_mut();
    }
    let copy_size = old.min(newsize);
    if copy_size != 0 {
        mem::copy(q, p, copy_size);
    }
    let new_usable = usable_size(q as *const u8);
    if new_usable > copy_size {
        mem::fill(q.add(copy_size), 0, new_usable - copy_size);
    }
    free(p);
    q
}

/// Zeroing realloc (`mi_rezalloc`, deprecated compat signature).
pub unsafe fn rezalloc(p: *mut u8, newsize: usize) -> *mut u8 {
    rezalloc_sized(p, usize::MAX, newsize)
}

/// Aligned zeroing realloc with explicit `oldsize` (`mi_rezalloc_aligned_sized`).
pub unsafe fn rezalloc_aligned_sized(
    p: *mut u8,
    oldsize: usize,
    newsize: usize,
    align: usize,
) -> *mut u8 {
    rezalloc_aligned_at_sized(p, oldsize, newsize, align, 0)
}

pub unsafe fn rezalloc_aligned(p: *mut u8, newsize: usize, align: usize) -> *mut u8 {
    rezalloc_aligned_at_sized(p, usize::MAX, newsize, align, 0)
}

pub unsafe fn rezalloc_aligned_at_sized(
    p: *mut u8,
    oldsize: usize,
    newsize: usize,
    align: usize,
    offset: usize,
) -> *mut u8 {
    let _irq = crate::spin::IrqGuard::new();
    let Some(align) = validate_align(align, false) else {
        return ptr::null_mut();
    };
    if p.is_null() {
        let q = malloc_aligned_at(newsize, align, offset);
        if !q.is_null() {
            let u = usable_size(q as *const u8);
            if u != 0 {
                mem::fill(q, 0, u);
            }
        }
        return q;
    }
    let usable = usable_size(p as *const u8);
    let old = oldsize.min(usable);
    let aligned_ok = is_aligned_at(ptrx::addr_mut(p), align, offset);
    let page = page_map::get(p);
    let cur_heap = current_heap_ptr();
    let same_heap = heap::heap_of(p as *const u8) == cur_heap;
    if same_heap
        && aligned_ok
        && !page.is_null()
        && (*page).magic == PAGE_MAGIC
        && page::realloc_is_in_place(page, usable, newsize)
    {
        if newsize > old && usable > old {
            mem::fill(p.add(old), 0, usable - old);
        }
        page::shrink_in_place(page, p, newsize, usable);
        return p;
    }
    let q = malloc_aligned_at(newsize, align, offset);
    if q.is_null() {
        return ptr::null_mut();
    }
    let copy_size = old.min(newsize);
    if copy_size != 0 {
        mem::copy(q, p, copy_size);
    }
    let new_usable = usable_size(q as *const u8);
    if new_usable > copy_size {
        mem::fill(q.add(copy_size), 0, new_usable - copy_size);
    }
    free(p);
    q
}

pub unsafe fn rezalloc_aligned_at(
    p: *mut u8,
    newsize: usize,
    align: usize,
    offset: usize,
) -> *mut u8 {
    rezalloc_aligned_at_sized(p, usize::MAX, newsize, align, offset)
}

/// `mi_uzalloc`: like zalloc, also writes the usable size if non-null.
pub unsafe fn uzalloc(size: usize, block_size: *mut usize) -> *mut u8 {
    let p = calloc(1, size);
    if !p.is_null() && !block_size.is_null() {
        *block_size = usable_size(p as *const u8);
    }
    p
}

/// `mi_umalloc`: like malloc, also writes the usable size if non-null.
pub unsafe fn umalloc(size: usize, block_size: *mut usize) -> *mut u8 {
    let p = malloc(size);
    if !p.is_null() && !block_size.is_null() {
        *block_size = usable_size(p as *const u8);
    }
    p
}

/// `mi_realloc_aligned`: aligned realloc honoring shrink heuristic, heap
/// ownership, and realignment from offset-allocated pointers.
pub unsafe fn realloc_aligned(p: *mut u8, newsize: usize, align: usize) -> *mut u8 {
    let _irq = crate::spin::IrqGuard::new();
    let Some(align) = validate_align(align, true) else {
        return ptr::null_mut();
    };
    if p.is_null() {
        return malloc_aligned(newsize, align);
    }
    if newsize == 0 {
        free(p);
        return malloc_aligned(0, align);
    }
    crate::init();
    let page = page_map::get(p);
    let usable = usable_size(p as *const u8);
    let cur_heap = current_heap_ptr();
    let same_heap = heap::heap_of(p as *const u8) == cur_heap;
    let aligned_ok = ptrx::addr_mut(p).is_multiple_of(align);
    if same_heap && aligned_ok && !page.is_null() && (*page).magic == PAGE_MAGIC {
        if page::realloc_is_in_place(page, usable, newsize) {
            page::shrink_in_place(page, p, newsize, usable);
            return p;
        }
        if newsize > usable && page::try_realloc_in_place(p, newsize) {
            return p;
        }
    }
    let q = malloc_aligned(newsize, align);
    if q.is_null() {
        return ptr::null_mut();
    }
    let n = usable.min(newsize);
    if n != 0 {
        mem::copy(q, p, n);
    }
    free(p);
    q
}

/// `mi_urealloc`: reports previous and new usable sizes.
pub unsafe fn urealloc(p: *mut u8, newsize: usize, pre: *mut usize, post: *mut usize) -> *mut u8 {
    if p.is_null() {
        let q = malloc(newsize);
        let sz = if q.is_null() {
            0
        } else {
            usable_size(q as *const u8)
        };
        if !pre.is_null() {
            *pre = 0;
        }
        if !post.is_null() {
            *post = sz;
        }
        return q;
    }
    crate::init();
    let page = page_map::get(p);
    if page.is_null()
        || (*page).magic != PAGE_MAGIC
        || (!(*page).is_guarded() && !page::is_block_start(page, p))
        || ((*page).is_guarded() && !page::contains(page, p))
    {
        if !pre.is_null() {
            *pre = 0;
        }
        if !post.is_null() {
            *post = 0;
        }
        return ptr::null_mut();
    }
    let old = page::usable_size(page, p);
    if !pre.is_null() {
        *pre = old;
    }
    let q = realloc(p, newsize);
    if !post.is_null() {
        *post = if q.is_null() {
            0
        } else {
            usable_size(q as *const u8)
        };
    }
    q
}

/// `mi_urealloc_aligned`: aligned realloc reporting previous and new usable sizes.
pub unsafe fn urealloc_aligned(
    p: *mut u8,
    newsize: usize,
    align: usize,
    pre: *mut usize,
    post: *mut usize,
) -> *mut u8 {
    if p.is_null() {
        let q = malloc_aligned(newsize, align);
        let sz = if q.is_null() {
            0
        } else {
            usable_size(q as *const u8)
        };
        if !pre.is_null() {
            *pre = 0;
        }
        if !post.is_null() {
            *post = sz;
        }
        return q;
    }
    crate::init();
    let page = page_map::get(p);
    if page.is_null()
        || (*page).magic != PAGE_MAGIC
        || (!(*page).is_guarded() && !page::is_block_start(page, p))
        || ((*page).is_guarded() && !page::contains(page, p))
    {
        if !pre.is_null() {
            *pre = 0;
        }
        if !post.is_null() {
            *post = 0;
        }
        return ptr::null_mut();
    }
    let old = page::usable_size(page, p);
    if !pre.is_null() {
        *pre = old;
    }
    let q = realloc_aligned(p, newsize, align);
    if !post.is_null() {
        *post = if q.is_null() {
            0
        } else {
            usable_size(q as *const u8)
        };
    }
    q
}

/// `mi_ufree`: writes usable size then frees.
pub unsafe fn ufree(p: *mut u8, block_size: *mut usize) {
    let sz = usable_size(p as *const u8);
    if !block_size.is_null() {
        *block_size = sz;
    }
    free(p);
}

/// `realpath` that `malloc`s the result when `resolved` is null.
pub unsafe fn realpath(fname: *const c_char, resolved: *mut c_char) -> *mut c_char {
    const PATH_MAX: usize = 4096;
    if fname.is_null() {
        os::einval();
        return ptr::null_mut();
    }
    let mut buf = [0 as c_char; PATH_MAX];
    match os::realpath(fname, resolved, &mut buf) {
        Some(r) if !resolved.is_null() => r,
        Some(r) if !r.is_null() => strdup(buf.as_ptr()),
        Some(_) => ptr::null_mut(),
        None => {
            os::einval();
            ptr::null_mut()
        }
    }
}

/// `mi_reserve_os_memory`: create an owned arena of at least `size` bytes.
pub unsafe fn reserve_os_memory(size: usize, commit: bool, allow_large: bool) -> i32 {
    reserve_os_memory_ex(size, commit, allow_large, false, ptr::null_mut())
}

pub unsafe fn reserve_os_memory_ex(
    size: usize,
    commit: bool,
    allow_large: bool,
    exclusive: bool,
    arena_id: *mut *mut crate::arena::Arena,
) -> i32 {
    crate::init();
    if size == 0 {
        if !arena_id.is_null() {
            *arena_id = ptr::null_mut();
        }
        return 0;
    }
    let a = crate::arena::reserve(size, commit, allow_large, exclusive);
    if a.is_null() {
        return os::ENOMEM;
    }
    if !arena_id.is_null() {
        *arena_id = a;
    }
    0
}

/// `mi_manage_os_memory_ex`: wrap an existing mapping as an arena (not owned).
#[allow(clippy::too_many_arguments)]
pub unsafe fn manage_os_memory_ex(
    start: *mut u8,
    size: usize,
    is_committed: bool,
    is_pinned: bool,
    is_zero: bool,
    numa_node: i32,
    exclusive: bool,
    arena_id: *mut *mut crate::arena::Arena,
) -> bool {
    crate::init();
    let a = crate::arena::manage(
        start,
        size,
        is_committed,
        is_pinned,
        is_zero,
        numa_node,
        exclusive,
    );
    if a.is_null() {
        return false;
    }
    if !arena_id.is_null() {
        *arena_id = a;
    }
    true
}

/// Packed version matching [`crate::MI_MALLOC_VERSION`].
pub const VERSION: i32 = crate::MI_MALLOC_VERSION;
