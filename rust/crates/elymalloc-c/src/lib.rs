//! C ABI and libc malloc override (`cdylib` / `staticlib`).
//!
//! Thin `extern "C"` wrappers around [`elymalloc_core`]. Exports both `mi_*`
//! names (C `include/mimalloc.h`) and the standard allocator symbols so
//! `libmimalloc.so` / `libmimalloc-secure.so` works with `LD_PRELOAD` or as
//! NixOS `environment.memoryAllocator.provider = "mimalloc"`.
//!
//! `--features secure` sets SONAME `libmimalloc-secure.so.3` (C `-DMI_SECURE`).
//! Mitigations in the core are always on; the feature only changes the soname.
//! Install both SONAMEs so a program that `DT_NEEDED` the secure name (nixpkgs
//! mold) binds this rewrite instead of C mimalloc.
//!
//! C++ `operator new`/`delete` (`cxx_new_delete`) are strong `T` symbols,
//! matching C mimalloc's archive - not only `mimalloc-new-delete.h`.
//!
//! The glibc cdylib `DT_NEEDED`s `libc.so.6` and registers teardown with
//! `__cxa_atexit` (not `atexit`, which is `libc_nonshared` and shows up as
//! unversioned `U atexit`).
//!
//! # Invariants (ABI)
//!
//! - `malloc` / `mi_malloc` return 16-aligned pointers or null (`ENOMEM`).
//! - `free(NULL)` is a no-op; foreign pointers are ignored (not undefined).
//! - `mi_usable_size` is the user request size from the padding trailer.
//! - Heap/theap/arena/subproc pointers are the core types, `#[repr(C)]`.
//!
//! # Safety
//!
//! Every `mi_*` / libc export is `unsafe` C ABI. Pointers passed to `free` /
//! `realloc` must be from this allocator or null. Size/alignment arguments
//! follow POSIX and `include/mimalloc.h`.

#![cfg_attr(not(any(test, kani)), no_std)]
#![allow(non_snake_case)]

#[forbid(unsafe_code)]
mod cabi_guards;

use core::ffi::c_void;
use core::sync::atomic::{AtomicPtr, Ordering};
use elymalloc_core::alloc as mi;

// no_std MSVC cdylibs do not pull in the CRT; `strlen` / `_errno` live in ucrt.
#[cfg(all(windows, target_env = "msvc"))]
#[link(name = "ucrt")]
extern "C" {}

#[cfg(not(any(test, kani)))]
#[panic_handler]
fn panic(_info: &core::panic::PanicInfo<'_>) -> ! {
    elymalloc_core_abort()
}

/// Debug cdylibs still reference this even with `panic = abort`; LTO strips it in release.
#[cfg(not(any(test, kani)))]
#[no_mangle]
pub extern "C" fn rust_eh_personality() {}

fn elymalloc_core_abort() -> ! {
    elymalloc_core::abort()
}

unsafe fn set_errno(code: i32) {
    #[cfg(target_os = "linux")]
    {
        *libc::__errno_location() = code;
    }
    #[cfg(target_os = "macos")]
    {
        *libc::__error() = code;
    }
    #[cfg(windows)]
    {
        unsafe extern "C" {
            fn _errno() -> *mut i32;
        }
        *_errno() = code;
    }
}

unsafe fn set_enomem() {
    set_errno(libc::ENOMEM);
}

#[inline]
unsafe fn report_enomem() {
    set_errno(libc::ENOMEM);
    elymalloc_core::report_error(libc::ENOMEM);
}

#[inline]
unsafe fn report_einval() {
    set_errno(libc::EINVAL);
    elymalloc_core::report_error(libc::EINVAL);
}

#[inline]
fn pvoid(p: *mut u8) -> *mut c_void {
    p as *mut c_void
}

#[inline]
fn pu8(p: *mut c_void) -> *mut u8 {
    p as *mut u8
}

type OutputFun = unsafe extern "C" fn(*const libc::c_char, *mut c_void);

static OUT_FN: AtomicPtr<()> = AtomicPtr::new(core::ptr::null_mut());
static OUT_ARG: AtomicPtr<c_void> = AtomicPtr::new(core::ptr::null_mut());

unsafe fn emit_cstr(out: *mut c_void, arg: *mut c_void, msg: *const libc::c_char) {
    let (f, a) = if out.is_null() {
        (
            OUT_FN.load(Ordering::Acquire),
            OUT_ARG.load(Ordering::Acquire),
        )
    } else {
        (out as *mut (), arg)
    };
    if f.is_null() {
        let n = libc::strlen(msg);
        #[cfg(windows)]
        libc::write(2, msg as *const c_void, n as u32);
        #[cfg(not(windows))]
        libc::write(2, msg as *const c_void, n);
    } else {
        let cb: OutputFun = core::mem::transmute(f);
        cb(msg, a);
    }
}

// ---------------------------------------------------------------------------
// mimalloc-prefixed API (`include/mimalloc.h`)
// Each function is a C ABI trampoline into `elymalloc_core`.
// ---------------------------------------------------------------------------

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_malloc(size: usize) -> *mut c_void {
    pvoid(mi::malloc(size))
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_calloc(count: usize, size: usize) -> *mut c_void {
    if cabi_guards::checked_calloc_size(count, size).is_none() {
        report_enomem();
        return core::ptr::null_mut();
    }
    pvoid(mi::calloc(count, size))
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_realloc(p: *mut c_void, newsize: usize) -> *mut c_void {
    if !p.is_null() && !cabi_guards::is_plausible_ptr_addr(p as usize) {
        report_einval();
        return core::ptr::null_mut();
    }
    if newsize == usize::MAX {
        report_enomem();
        return core::ptr::null_mut();
    }
    pvoid(mi::realloc(pu8(p), newsize))
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_reallocf(p: *mut c_void, newsize: usize) -> *mut c_void {
    if !p.is_null() && !cabi_guards::is_plausible_ptr_addr(p as usize) {
        report_einval();
        return core::ptr::null_mut();
    }
    if newsize == usize::MAX {
        if !p.is_null() {
            mi::free(pu8(p));
        }
        report_enomem();
        return core::ptr::null_mut();
    }
    pvoid(mi::reallocf(pu8(p), newsize))
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_free(p: *mut c_void) {
    if !cabi_guards::is_plausible_ptr_addr(p as usize) {
        return;
    }
    mi::free(pu8(p));
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_expand(p: *mut c_void, newsize: usize) -> *mut c_void {
    pvoid(mi::expand(pu8(p), newsize))
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_malloc_small(size: usize) -> *mut c_void {
    mi_malloc(size)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_zalloc_small(size: usize) -> *mut c_void {
    mi_zalloc(size)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_wmalloc_small(wsize: usize) -> *mut c_void {
    pvoid(mi::wmalloc_small(wsize))
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_wzalloc_small(wsize: usize) -> *mut c_void {
    pvoid(mi::wzalloc_small(wsize))
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_zalloc(size: usize) -> *mut c_void {
    pvoid(mi::calloc(1, size))
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_mallocn(count: usize, size: usize) -> *mut c_void {
    let Some(total) = count.checked_mul(size) else {
        return core::ptr::null_mut();
    };
    mi_malloc(total)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_usable_size(p: *const c_void) -> usize {
    if !cabi_guards::is_plausible_ptr_addr(p as usize) {
        return 0;
    }
    mi::usable_size(p as *const u8)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_allocated_size(p: *const c_void) -> usize {
    mi::allocated_size(p as *const u8)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_good_size(size: usize) -> usize {
    mi::good_size(size)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_free_size(p: *mut c_void, size: usize) {
    mi::free_size(pu8(p), size);
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_free_sized(p: *mut c_void, size: usize) {
    mi::free_size(pu8(p), size);
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_free_sized_aligned(p: *mut c_void, size: usize, alignment: usize) {
    mi::free_size_aligned(pu8(p), size, alignment);
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_free_aligned_sized(p: *mut c_void, alignment: usize, size: usize) {
    mi::free_size_aligned(pu8(p), size, alignment);
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_free_small(p: *mut c_void) {
    mi_free(p);
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_free_small_nonnull(p: *mut c_void) {
    mi_free(p);
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_free_small_local(p: *mut c_void) {
    mi_free(p);
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_free_small_local_nonnull(p: *mut c_void) {
    mi_free(p);
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_malloc_aligned(size: usize, alignment: usize) -> *mut c_void {
    let eff = if alignment == 0 { 16 } else { alignment };
    if !cabi_guards::is_valid_cabi_alignment(eff) {
        report_einval();
        return core::ptr::null_mut();
    }
    if size == usize::MAX {
        report_enomem();
        return core::ptr::null_mut();
    }
    pvoid(mi::malloc_aligned(size, eff))
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_zalloc_aligned(size: usize, alignment: usize) -> *mut c_void {
    let eff = if alignment == 0 { 16 } else { alignment };
    if !cabi_guards::is_valid_cabi_alignment(eff) {
        report_einval();
        return core::ptr::null_mut();
    }
    if size == usize::MAX {
        report_enomem();
        return core::ptr::null_mut();
    }
    let p = mi::malloc_aligned(size, eff);
    if !p.is_null() {
        core::ptr::write_bytes(p, 0, size);
    }
    pvoid(p)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_calloc_aligned(
    count: usize,
    size: usize,
    alignment: usize,
) -> *mut c_void {
    let Some(total) = cabi_guards::checked_calloc_size(count, size) else {
        report_enomem();
        return core::ptr::null_mut();
    };
    mi_zalloc_aligned(total, alignment)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_realloc_aligned(
    p: *mut c_void,
    newsize: usize,
    alignment: usize,
) -> *mut c_void {
    let eff = if alignment == 0 { 16 } else { alignment };
    if !cabi_guards::is_valid_cabi_alignment(eff) {
        report_einval();
        return core::ptr::null_mut();
    }
    if newsize == usize::MAX {
        report_enomem();
        return core::ptr::null_mut();
    }
    if !p.is_null() && !cabi_guards::is_plausible_ptr_addr(p as usize) {
        report_einval();
        return core::ptr::null_mut();
    }
    pvoid(mi::realloc_aligned(pu8(p), newsize, eff))
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_strdup(s: *const libc::c_char) -> *mut libc::c_char {
    mi::strdup(s)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_strndup(s: *const libc::c_char, n: usize) -> *mut libc::c_char {
    mi::strndup(s, n)
}

#[no_mangle]
pub unsafe extern "C" fn mi_version() -> i32 {
    mi::VERSION
}

/// Returns the packed ElyMalloc C ABI version (`major*10000 + minor*100 + patch`).
///
/// Exported unconditionally (including under `preload-only`) so runtime probes
/// can read the active allocator ABI version without requiring full `mi_*` exports.
#[no_mangle]
pub extern "C" fn elymalloc_abi_version() -> i32 {
    mi::VERSION
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_collect(force: bool) {
    mi::collect(force);
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_process_init() {
    elymalloc_core::init();
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_process_done() {
    if elymalloc_core::mi_options::is_enabled(1) || elymalloc_core::mi_options::is_enabled(2) {
        // show_stats or verbose
        mi_stats_print_out(core::ptr::null_mut(), core::ptr::null_mut());
    }
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_thread_init() {
    elymalloc_core::init();
    elymalloc_core::thread_init();
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_thread_done() {
    elymalloc_core::thread_done();
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_cfree(p: *mut c_void) -> bool {
    if p.is_null() {
        return true;
    }
    if mi::usable_size(p as *const u8) == 0 {
        return false;
    }
    mi::free(pu8(p));
    true
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_malloc_size(p: *const c_void) -> usize {
    mi::usable_size(p as *const u8)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_malloc_usable_size(p: *const c_void) -> usize {
    mi::usable_size(p as *const u8)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_malloc_good_size(size: usize) -> usize {
    mi::good_size(size)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_posix_memalign(
    p: *mut *mut c_void,
    alignment: usize,
    size: usize,
) -> i32 {
    // POSIX: do not modify `*p` on error (EINVAL / ENOMEM).
    if p.is_null() {
        return libc::EINVAL;
    }
    if !cabi_guards::is_valid_posix_memalign(alignment) {
        report_einval();
        return libc::EINVAL;
    }
    if size == usize::MAX {
        report_enomem();
        return libc::ENOMEM;
    }
    let mut q: *mut u8 = core::ptr::null_mut();
    let rc = mi::posix_memalign(&mut q, alignment, size);
    if rc == 0 {
        *p = q as *mut c_void;
    }
    rc
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_memalign(alignment: usize, size: usize) -> *mut c_void {
    pvoid(mi::memalign(alignment, size))
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_valloc(size: usize) -> *mut c_void {
    pvoid(mi::valloc(size))
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_pvalloc(size: usize) -> *mut c_void {
    pvoid(mi::pvalloc(size))
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_aligned_alloc(alignment: usize, size: usize) -> *mut c_void {
    if !cabi_guards::is_valid_cabi_alignment(alignment) {
        report_einval();
        return core::ptr::null_mut();
    }
    if size == usize::MAX {
        report_enomem();
        return core::ptr::null_mut();
    }
    pvoid(mi::aligned_alloc(alignment, size))
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_reallocarray(p: *mut c_void, count: usize, size: usize) -> *mut c_void {
    pvoid(mi::reallocarray(pu8(p), count, size))
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_reallocarr(ptrp: *mut *mut c_void, count: usize, size: usize) -> i32 {
    mi::reallocarr(ptrp as *mut *mut u8, count, size)
}

const TRY_NEW_MAX: i32 = 4;

type NewHandler = unsafe extern "C" fn();
#[allow(dead_code)]
type GetNewHandler = unsafe extern "C" fn() -> Option<NewHandler>;

unsafe fn cxx_get_new_handler() -> Option<NewHandler> {
    #[cfg(unix)]
    {
        let p = libc::dlsym(libc::RTLD_DEFAULT, c"_ZSt15get_new_handlerv".as_ptr());
        if p.is_null() {
            return None;
        }
        let getter: GetNewHandler = core::mem::transmute(p);
        getter()
    }
    #[cfg(not(unix))]
    None
}

/// No `new_handler`: throwing `operator new` must raise `std::bad_alloc`
/// (libstdc++ / libc++ helper), not exit. Plain C callers without a C++
/// runtime still abort.
unsafe fn cxx_throw_bad_alloc() -> ! {
    #[cfg(unix)]
    for name in [
        b"_ZSt17__throw_bad_allocv\0".as_slice(),
        b"_ZNSt3__117__throw_bad_allocEv\0".as_slice(),
    ] {
        let p = libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr() as *const libc::c_char);
        if !p.is_null() {
            let throw: NewHandler = core::mem::transmute(p);
            throw();
        }
    }
    elymalloc_core_abort()
}

unsafe fn try_new_handler(nothrow: bool) -> bool {
    // A handler may throw `bad_alloc`, which must not escape a `nothrow`
    // (noexcept) `operator new` and Rust cannot catch it, so `nothrow`
    // returns null without calling the handler (glibc/jemalloc behaviour;
    // C mimalloc's C++ build catches the throw instead).
    if nothrow {
        return false;
    }
    match cxx_get_new_handler() {
        None => cxx_throw_bad_alloc(),
        Some(h) => {
            h();
            true
        }
    }
}

unsafe fn try_malloc(size: usize, nothrow: bool) -> *mut c_void {
    let mut p = mi_malloc(size);
    if !p.is_null() {
        return p;
    }
    for _ in 0..TRY_NEW_MAX {
        if !try_new_handler(nothrow) {
            break;
        }
        p = mi_malloc(size);
        if !p.is_null() {
            return p;
        }
    }
    p
}

unsafe fn try_malloc_aligned(size: usize, alignment: usize, nothrow: bool) -> *mut c_void {
    let mut p = mi_malloc_aligned(size, alignment);
    if !p.is_null() {
        return p;
    }
    for _ in 0..TRY_NEW_MAX {
        if !try_new_handler(nothrow) {
            break;
        }
        p = mi_malloc_aligned(size, alignment);
        if !p.is_null() {
            return p;
        }
    }
    p
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_new(size: usize) -> *mut c_void {
    let p = try_malloc(size, false);
    if p.is_null() {
        elymalloc_core_abort();
    }
    p
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_new_nothrow(size: usize) -> *mut c_void {
    try_malloc(size, true)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_new_aligned(size: usize, alignment: usize) -> *mut c_void {
    let p = try_malloc_aligned(size, alignment, false);
    if p.is_null() {
        elymalloc_core_abort();
    }
    p
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_new_aligned_nothrow(size: usize, alignment: usize) -> *mut c_void {
    try_malloc_aligned(size, alignment, true)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_new_n(count: usize, size: usize) -> *mut c_void {
    let Some(total) = count.checked_mul(size) else {
        try_new_handler(false);
        return core::ptr::null_mut();
    };
    mi_new(total)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_heap_alloc_new(
    heap: *mut elymalloc_core::Heap,
    size: usize,
) -> *mut c_void {
    let mut p = mi_heap_malloc(heap, size);
    if !p.is_null() {
        return p;
    }
    for _ in 0..TRY_NEW_MAX {
        if !try_new_handler(false) {
            break;
        }
        p = mi_heap_malloc(heap, size);
        if !p.is_null() {
            return p;
        }
    }
    if p.is_null() {
        elymalloc_core_abort();
    }
    p
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_heap_alloc_new_n(
    heap: *mut elymalloc_core::Heap,
    count: usize,
    size: usize,
) -> *mut c_void {
    let Some(total) = count.checked_mul(size) else {
        try_new_handler(false);
        return core::ptr::null_mut();
    };
    mi_heap_alloc_new(heap, total)
}

/// C `mi_theap_try_new`: retry through the C++ new-handler (v3.5.3).
unsafe fn theap_try_new(
    theap: *mut elymalloc_core::Theap,
    size: usize,
    nothrow: bool,
) -> *mut c_void {
    for _ in 0..TRY_NEW_MAX {
        if !try_new_handler(nothrow) {
            break;
        }
        if size > elymalloc_core::MAX_ALLOC {
            return core::ptr::null_mut();
        }
        let p = mi_theap_malloc(theap, size);
        if !p.is_null() {
            return p;
        }
    }
    core::ptr::null_mut()
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_theap_alloc_new(
    theap: *mut elymalloc_core::Theap,
    size: usize,
) -> *mut c_void {
    let p = mi_theap_malloc(theap, size);
    if !p.is_null() {
        return p;
    }
    let p = theap_try_new(theap, size, false);
    if p.is_null() {
        elymalloc_core_abort();
    }
    p
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_theap_alloc_new_n(
    theap: *mut elymalloc_core::Theap,
    count: usize,
    size: usize,
) -> *mut c_void {
    let Some(total) = count.checked_mul(size) else {
        try_new_handler(false);
        return core::ptr::null_mut();
    };
    mi_theap_alloc_new(theap, total)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_theap_alloc_new_nothrow(
    theap: *mut elymalloc_core::Theap,
    size: usize,
) -> *mut c_void {
    let p = mi_theap_malloc(theap, size);
    if !p.is_null() {
        return p;
    }
    theap_try_new(theap, size, true)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_new_realloc(p: *mut c_void, newsize: usize) -> *mut c_void {
    let mut q = mi_realloc(p, newsize);
    if !q.is_null() || (p.is_null() && newsize == 0) {
        return q;
    }
    for _ in 0..TRY_NEW_MAX {
        if !try_new_handler(false) {
            break;
        }
        q = mi_realloc(p, newsize);
        if !q.is_null() {
            return q;
        }
    }
    if q.is_null() {
        elymalloc_core_abort();
    }
    q
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_new_reallocn(p: *mut c_void, count: usize, size: usize) -> *mut c_void {
    let Some(total) = count.checked_mul(size) else {
        try_new_handler(false);
        return core::ptr::null_mut();
    };
    mi_new_realloc(p, total)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_malloc_aligned_at(
    size: usize,
    alignment: usize,
    offset: usize,
) -> *mut c_void {
    pvoid(mi::malloc_aligned_at(size, alignment, offset))
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_zalloc_aligned_at(
    size: usize,
    alignment: usize,
    offset: usize,
) -> *mut c_void {
    let p = mi::malloc_aligned_at(size, alignment, offset);
    if !p.is_null() {
        core::ptr::write_bytes(p, 0, size);
    }
    pvoid(p)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_rezalloc_sized(
    p: *mut c_void,
    oldsize: usize,
    newsize: usize,
) -> *mut c_void {
    pvoid(mi::rezalloc_sized(pu8(p), oldsize, newsize))
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_recalloc_sized(
    p: *mut c_void,
    oldcount: usize,
    newcount: usize,
    size: usize,
) -> *mut c_void {
    let Some(total) = newcount.checked_mul(size) else {
        return core::ptr::null_mut();
    };
    let oldtotal = oldcount.saturating_mul(size);
    mi_rezalloc_sized(p, oldtotal, total)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_rezalloc_aligned_sized(
    p: *mut c_void,
    oldsize: usize,
    newsize: usize,
    alignment: usize,
) -> *mut c_void {
    pvoid(mi::rezalloc_aligned_sized(
        pu8(p),
        oldsize,
        newsize,
        alignment,
    ))
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_rezalloc_aligned_at_sized(
    p: *mut c_void,
    oldsize: usize,
    newsize: usize,
    alignment: usize,
    offset: usize,
) -> *mut c_void {
    pvoid(mi::rezalloc_aligned_at_sized(
        pu8(p),
        oldsize,
        newsize,
        alignment,
        offset,
    ))
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_recalloc_aligned_sized(
    p: *mut c_void,
    oldcount: usize,
    newcount: usize,
    size: usize,
    alignment: usize,
) -> *mut c_void {
    let Some(total) = newcount.checked_mul(size) else {
        return core::ptr::null_mut();
    };
    let oldtotal = oldcount.saturating_mul(size);
    mi_rezalloc_aligned_sized(p, oldtotal, total, alignment)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_recalloc_aligned_at_sized(
    p: *mut c_void,
    oldcount: usize,
    newcount: usize,
    size: usize,
    alignment: usize,
    offset: usize,
) -> *mut c_void {
    let Some(total) = newcount.checked_mul(size) else {
        return core::ptr::null_mut();
    };
    let oldtotal = oldcount.saturating_mul(size);
    mi_rezalloc_aligned_at_sized(p, oldtotal, total, alignment, offset)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_rezalloc(p: *mut c_void, newsize: usize) -> *mut c_void {
    pvoid(mi::rezalloc(pu8(p), newsize))
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_recalloc(p: *mut c_void, newcount: usize, size: usize) -> *mut c_void {
    let Some(total) = newcount.checked_mul(size) else {
        return core::ptr::null_mut();
    };
    mi_rezalloc(p, total)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_rezalloc_aligned(
    p: *mut c_void,
    newsize: usize,
    alignment: usize,
) -> *mut c_void {
    pvoid(mi::rezalloc_aligned(pu8(p), newsize, alignment))
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_rezalloc_aligned_at(
    p: *mut c_void,
    newsize: usize,
    alignment: usize,
    offset: usize,
) -> *mut c_void {
    pvoid(mi::rezalloc_aligned_at(pu8(p), newsize, alignment, offset))
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_recalloc_aligned(
    p: *mut c_void,
    newcount: usize,
    size: usize,
    alignment: usize,
) -> *mut c_void {
    let Some(total) = newcount.checked_mul(size) else {
        return core::ptr::null_mut();
    };
    mi_rezalloc_aligned(p, total, alignment)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_recalloc_aligned_at(
    p: *mut c_void,
    newcount: usize,
    size: usize,
    alignment: usize,
    offset: usize,
) -> *mut c_void {
    let Some(total) = newcount.checked_mul(size) else {
        return core::ptr::null_mut();
    };
    mi_rezalloc_aligned_at(p, total, alignment, offset)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_umalloc(size: usize, block_size: *mut usize) -> *mut c_void {
    pvoid(mi::umalloc(size, block_size))
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_uzalloc(size: usize, block_size: *mut usize) -> *mut c_void {
    pvoid(mi::uzalloc(size, block_size))
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_ucalloc(
    count: usize,
    size: usize,
    block_size: *mut usize,
) -> *mut c_void {
    let Some(total) = count.checked_mul(size) else {
        return core::ptr::null_mut();
    };
    let p = mi::umalloc(total, block_size);
    if !p.is_null() {
        core::ptr::write_bytes(p, 0, total);
    }
    pvoid(p)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_urealloc(
    p: *mut c_void,
    newsize: usize,
    pre: *mut usize,
    post: *mut usize,
) -> *mut c_void {
    pvoid(mi::urealloc(pu8(p), newsize, pre, post))
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_urealloc_aligned(
    p: *mut c_void,
    newsize: usize,
    alignment: usize,
    pre: *mut usize,
    post: *mut usize,
) -> *mut c_void {
    pvoid(mi::urealloc_aligned(pu8(p), newsize, alignment, pre, post))
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_ufree(p: *mut c_void, block_size: *mut usize) {
    mi::ufree(pu8(p), block_size);
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_realpath(
    fname: *const libc::c_char,
    resolved_name: *mut libc::c_char,
) -> *mut libc::c_char {
    mi::realpath(fname, resolved_name)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_reserve_os_memory(size: usize, commit: bool, allow_large: bool) -> i32 {
    mi::reserve_os_memory(size, commit, allow_large)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_heap_new() -> *mut elymalloc_core::Heap {
    elymalloc_core::heap_new()
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_heap_new_qsbr() -> *mut elymalloc_core::Heap {
    elymalloc_core::report_error(elymalloc_core::ENOSYS);
    core::ptr::null_mut()
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_heap_delete(heap: *mut elymalloc_core::Heap) {
    elymalloc_core::heap_delete(heap);
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_heap_destroy(heap: *mut elymalloc_core::Heap) {
    elymalloc_core::heap_destroy(heap);
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_thread_heap_release(heap: *mut elymalloc_core::Heap) {
    elymalloc_core::thread_heap_release(heap);
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_heap_set_debug_fill_preserve(
    heap: *mut elymalloc_core::Heap,
    preserve: usize,
) {
    elymalloc_core::heap_set_debug_fill_preserve(heap, preserve);
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_heap_collect(heap: *mut elymalloc_core::Heap, force: bool) {
    elymalloc_core::heap_collect(heap, force);
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_heap_malloc(
    heap: *mut elymalloc_core::Heap,
    size: usize,
) -> *mut c_void {
    pvoid(elymalloc_core::heap_malloc(heap, size))
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_heap_zalloc(
    heap: *mut elymalloc_core::Heap,
    size: usize,
) -> *mut c_void {
    let p = elymalloc_core::heap_malloc(heap, size);
    if !p.is_null() {
        core::ptr::write_bytes(p, 0, size);
    }
    pvoid(p)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_heap_calloc(
    heap: *mut elymalloc_core::Heap,
    count: usize,
    size: usize,
) -> *mut c_void {
    let Some(total) = count.checked_mul(size) else {
        return core::ptr::null_mut();
    };
    mi_heap_zalloc(heap, total)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_heap_malloc_aligned(
    heap: *mut elymalloc_core::Heap,
    size: usize,
    alignment: usize,
) -> *mut c_void {
    pvoid(elymalloc_core::heap_malloc_aligned(heap, size, alignment))
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_heap_malloc_aligned_at(
    heap: *mut elymalloc_core::Heap,
    size: usize,
    alignment: usize,
    offset: usize,
) -> *mut c_void {
    pvoid(elymalloc_core::heap_malloc_aligned_at(
        heap, size, alignment, offset,
    ))
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_heap_realloc(
    heap: *mut elymalloc_core::Heap,
    p: *mut c_void,
    newsize: usize,
) -> *mut c_void {
    if p.is_null() {
        return mi_heap_malloc(heap, newsize);
    }
    let old = mi::usable_size(p as *const u8);
    if old >= newsize {
        return p;
    }
    let q = elymalloc_core::heap_malloc(heap, newsize);
    if q.is_null() {
        return core::ptr::null_mut();
    }
    core::ptr::copy_nonoverlapping(p as *const u8, q, old.min(newsize));
    mi::free(pu8(p));
    pvoid(q)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_heap_malloc_small(
    heap: *mut elymalloc_core::Heap,
    size: usize,
) -> *mut c_void {
    mi_heap_malloc(heap, size)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_heap_zalloc_small(
    heap: *mut elymalloc_core::Heap,
    size: usize,
) -> *mut c_void {
    mi_heap_zalloc(heap, size)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_heap_mallocn(
    heap: *mut elymalloc_core::Heap,
    count: usize,
    size: usize,
) -> *mut c_void {
    mi_heap_calloc(heap, count, size)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_heap_main() -> *mut elymalloc_core::Heap {
    elymalloc_core::heap_main()
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_heap_of(p: *const c_void) -> *mut elymalloc_core::Heap {
    elymalloc_core::heap_of(p as *const u8)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_heap_contains(
    heap: *const elymalloc_core::Heap,
    p: *const c_void,
) -> bool {
    elymalloc_core::heap_contains(heap, p as *const u8)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_any_heap_contains(p: *const c_void) -> bool {
    elymalloc_core::any_heap_contains(p as *const u8)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_check_owned(p: *const c_void) -> bool {
    mi_any_heap_contains(p)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_heap_set_numa_affinity(
    heap: *mut elymalloc_core::Heap,
    numa_node: i32,
) {
    elymalloc_core::heap_set_numa_affinity(heap, numa_node);
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_heap_theap(
    heap: *mut elymalloc_core::Heap,
) -> *mut elymalloc_core::Theap {
    elymalloc_core::heap_theap(heap)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_heap_get_theap(
    heap: *mut elymalloc_core::Heap,
) -> *mut elymalloc_core::Theap {
    elymalloc_core::heap_theap(heap)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_theap_get_heap(
    theap: *const elymalloc_core::Theap,
) -> *mut elymalloc_core::Heap {
    elymalloc_core::theap_get_heap(theap)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_theap_delete(theap: *mut elymalloc_core::Theap) {
    elymalloc_core::theap_delete(theap);
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_theap_quiescent_abandon(theap: *mut elymalloc_core::Theap) {
    elymalloc_core::theap_quiescent_abandon(theap);
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_thread_id_of(p: *const c_void) -> usize {
    elymalloc_core::thread_id_of(p as *const u8)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_theap_get_default() -> *mut elymalloc_core::Theap {
    elymalloc_core::theap_get_default()
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_theap_set_default(
    theap: *mut elymalloc_core::Theap,
) -> *mut elymalloc_core::Theap {
    elymalloc_core::theap_set_default(theap)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_theap_collect(theap: *mut elymalloc_core::Theap, force: bool) {
    elymalloc_core::theap_collect(theap, force);
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_theap_malloc(
    theap: *mut elymalloc_core::Theap,
    size: usize,
) -> *mut c_void {
    pvoid(elymalloc_core::theap_malloc(theap, size))
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_theap_zalloc(
    theap: *mut elymalloc_core::Theap,
    size: usize,
) -> *mut c_void {
    let p = elymalloc_core::theap_malloc(theap, size);
    if !p.is_null() {
        core::ptr::write_bytes(p, 0, size);
    }
    pvoid(p)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_theap_calloc(
    theap: *mut elymalloc_core::Theap,
    count: usize,
    size: usize,
) -> *mut c_void {
    let Some(total) = count.checked_mul(size) else {
        return core::ptr::null_mut();
    };
    mi_theap_zalloc(theap, total)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_theap_malloc_small(
    theap: *mut elymalloc_core::Theap,
    size: usize,
) -> *mut c_void {
    mi_theap_malloc(theap, size)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_theap_zalloc_small(
    theap: *mut elymalloc_core::Theap,
    size: usize,
) -> *mut c_void {
    mi_theap_zalloc(theap, size)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_theap_wmalloc_small(
    theap: *mut elymalloc_core::Theap,
    wsize: usize,
) -> *mut c_void {
    pvoid(elymalloc_core::theap_wmalloc_small(theap, wsize))
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_theap_wzalloc_small(
    theap: *mut elymalloc_core::Theap,
    wsize: usize,
) -> *mut c_void {
    pvoid(elymalloc_core::theap_wzalloc_small(theap, wsize))
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_theap_malloc_aligned(
    theap: *mut elymalloc_core::Theap,
    size: usize,
    alignment: usize,
) -> *mut c_void {
    pvoid(elymalloc_core::theap_malloc_aligned(theap, size, alignment))
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_theap_zalloc_aligned(
    theap: *mut elymalloc_core::Theap,
    size: usize,
    alignment: usize,
) -> *mut c_void {
    let p = elymalloc_core::theap_malloc_aligned(theap, size, alignment);
    if !p.is_null() {
        core::ptr::write_bytes(p, 0, size);
    }
    pvoid(p)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_theap_realloc(
    theap: *mut elymalloc_core::Theap,
    p: *mut c_void,
    newsize: usize,
) -> *mut c_void {
    if p.is_null() {
        return mi_theap_malloc(theap, newsize);
    }
    let old = mi::usable_size(p as *const u8);
    if old >= newsize {
        return p;
    }
    let q = elymalloc_core::theap_malloc(theap, newsize);
    if q.is_null() {
        return core::ptr::null_mut();
    }
    core::ptr::copy_nonoverlapping(p as *const u8, q, old.min(newsize));
    mi::free(pu8(p));
    pvoid(q)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_theap_rezalloc_sized(
    theap: *mut elymalloc_core::Theap,
    p: *mut c_void,
    oldsize: usize,
    newsize: usize,
) -> *mut c_void {
    if p.is_null() {
        return mi_theap_zalloc(theap, newsize);
    }
    let usable = mi::usable_size(p as *const u8);
    let old = oldsize.min(usable);
    let q = elymalloc_core::theap_malloc(theap, newsize);
    if q.is_null() {
        return core::ptr::null_mut();
    }
    let copy_size = old.min(newsize);
    if copy_size != 0 {
        core::ptr::copy_nonoverlapping(p as *const u8, q, copy_size);
    }
    let new_usable = mi::usable_size(q as *const u8);
    if new_usable > copy_size {
        core::ptr::write_bytes(q.add(copy_size), 0, new_usable - copy_size);
    }
    mi::free(pu8(p));
    pvoid(q)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_theap_rezalloc(
    theap: *mut elymalloc_core::Theap,
    p: *mut c_void,
    newsize: usize,
) -> *mut c_void {
    mi_theap_rezalloc_sized(theap, p, usize::MAX, newsize)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_theap_realloc_aligned(
    theap: *mut elymalloc_core::Theap,
    p: *mut c_void,
    newsize: usize,
    alignment: usize,
) -> *mut c_void {
    if p.is_null() {
        return mi_theap_malloc_aligned(theap, newsize, alignment);
    }
    let old = mi::usable_size(p as *const u8);
    let q = elymalloc_core::theap_malloc_aligned(theap, newsize, alignment);
    if q.is_null() {
        return core::ptr::null_mut();
    }
    let copy_size = old.min(newsize);
    if copy_size != 0 {
        core::ptr::copy_nonoverlapping(p as *const u8, q, copy_size);
    }
    mi::free(pu8(p));
    pvoid(q)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_theap_rezalloc_aligned_sized(
    theap: *mut elymalloc_core::Theap,
    p: *mut c_void,
    oldsize: usize,
    newsize: usize,
    alignment: usize,
) -> *mut c_void {
    if p.is_null() {
        return mi_theap_zalloc_aligned(theap, newsize, alignment);
    }
    let usable = mi::usable_size(p as *const u8);
    let old = oldsize.min(usable);
    let q = elymalloc_core::theap_malloc_aligned(theap, newsize, alignment);
    if q.is_null() {
        return core::ptr::null_mut();
    }
    let copy_size = old.min(newsize);
    if copy_size != 0 {
        core::ptr::copy_nonoverlapping(p as *const u8, q, copy_size);
    }
    let new_usable = mi::usable_size(q as *const u8);
    if new_usable > copy_size {
        core::ptr::write_bytes(q.add(copy_size), 0, new_usable - copy_size);
    }
    mi::free(pu8(p));
    pvoid(q)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_theap_rezalloc_aligned(
    theap: *mut elymalloc_core::Theap,
    p: *mut c_void,
    newsize: usize,
    alignment: usize,
) -> *mut c_void {
    mi_theap_rezalloc_aligned_sized(theap, p, usize::MAX, newsize, alignment)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_theap_guarded_set_sample_rate(
    theap: *mut elymalloc_core::Theap,
    sample_rate: usize,
    seed: usize,
) {
    elymalloc_core::theap_guarded_set_sample_rate(theap, sample_rate, seed);
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_theap_guarded_set_size_bound(
    theap: *mut elymalloc_core::Theap,
    min: usize,
    max: usize,
) {
    elymalloc_core::theap_guarded_set_size_bound(theap, min, max);
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_reserve_os_memory_ex(
    size: usize,
    commit: bool,
    allow_large: bool,
    exclusive: bool,
    arena_id: *mut *mut c_void,
) -> i32 {
    let mut a: *mut elymalloc_core::Arena = core::ptr::null_mut();
    let rc = mi::reserve_os_memory_ex(size, commit, allow_large, exclusive, &mut a);
    if !arena_id.is_null() && rc == 0 {
        *arena_id = a as *mut c_void;
    }
    rc
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_heap_new_in_arena(arena_id: *mut c_void) -> *mut elymalloc_core::Heap {
    elymalloc_core::heap_new_in_arena(arena_id as *mut elymalloc_core::Arena)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_arena_area(arena_id: *mut c_void, size: *mut usize) -> *mut c_void {
    elymalloc_core::mi_arena::area(arena_id as *const elymalloc_core::Arena, size) as *mut c_void
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_arena_contains(arena_id: *mut c_void, p: *const c_void) -> bool {
    elymalloc_core::mi_arena::contains(arena_id as *const elymalloc_core::Arena, p as *const u8)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_arena_min_alignment() -> usize {
    elymalloc_core::mi_arena::ARENA_MIN_ALIGN
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_arena_max_object_size() -> usize {
    elymalloc_core::LARGE_MAX_OBJ_SIZE
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_is_redirected() -> bool {
    false
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_heap_visit_blocks(
    heap: *mut elymalloc_core::Heap,
    visit_blocks: bool,
    visitor: Option<elymalloc_core::BlockVisitFun>,
    arg: *mut c_void,
) -> bool {
    elymalloc_core::heap_visit_blocks(heap, visit_blocks, visitor, arg)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_heap_visit_abandoned_blocks(
    heap: *mut elymalloc_core::Heap,
    visit_blocks: bool,
    visitor: Option<elymalloc_core::BlockVisitFun>,
    arg: *mut c_void,
) -> bool {
    elymalloc_core::heap_visit_abandoned_blocks(heap, visit_blocks, visitor, arg)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_theap_visit_blocks(
    theap: *const elymalloc_core::Theap,
    visit_blocks: bool,
    visitor: Option<elymalloc_core::BlockVisitFun>,
    arg: *mut c_void,
) -> bool {
    elymalloc_core::theap_visit_blocks(
        theap as *mut elymalloc_core::Theap,
        visit_blocks,
        visitor,
        arg,
    )
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_manage_os_memory(
    start: *mut c_void,
    size: usize,
    is_committed: bool,
    is_pinned: bool,
    is_zero: bool,
    numa_node: i32,
) -> bool {
    mi_manage_os_memory_ex(
        start,
        size,
        is_committed,
        is_pinned,
        is_zero,
        numa_node,
        false,
        core::ptr::null_mut(),
    )
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_manage_os_memory_ex(
    start: *mut c_void,
    size: usize,
    is_committed: bool,
    is_pinned: bool,
    is_zero: bool,
    numa_node: i32,
    exclusive: bool,
    arena_id: *mut *mut c_void,
) -> bool {
    let mut a: *mut elymalloc_core::Arena = core::ptr::null_mut();
    let ok = mi::manage_os_memory_ex(
        start as *mut u8,
        size,
        is_committed,
        is_pinned,
        is_zero,
        numa_node,
        exclusive,
        &mut a,
    );
    if ok && !arena_id.is_null() {
        *arena_id = a as *mut c_void;
    }
    ok
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_subproc_main() -> elymalloc_core::SubprocId {
    elymalloc_core::mi_subproc::main()
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_subproc_current() -> elymalloc_core::SubprocId {
    elymalloc_core::mi_subproc::current()
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_subproc_new() -> elymalloc_core::SubprocId {
    elymalloc_core::mi_subproc::new()
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_subproc_destroy(subproc: elymalloc_core::SubprocId) {
    elymalloc_core::mi_subproc::destroy(subproc);
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_subproc_add_current_thread(subproc: elymalloc_core::SubprocId) {
    elymalloc_core::mi_subproc::add_current_thread(subproc);
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_subproc_visit_heaps(
    subproc: elymalloc_core::SubprocId,
    visitor: Option<elymalloc_core::mi_subproc::HeapVisitFun>,
    arg: *mut c_void,
) -> bool {
    elymalloc_core::mi_subproc::visit_heaps(subproc, visitor, arg)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_reserve_huge_os_pages_at(
    pages: usize,
    numa_node: i32,
    timeout_msecs: usize,
) -> i32 {
    mi_reserve_huge_os_pages_at_ex(
        pages,
        numa_node,
        timeout_msecs,
        false,
        core::ptr::null_mut(),
    )
}

/// C: split `pages` evenly over `numa_nodes` (0 = detected node count).
#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_reserve_huge_os_pages_interleave(
    pages: usize,
    numa_nodes: usize,
    timeout_msecs: usize,
) -> i32 {
    elymalloc_core::mi_arena::reserve_huge_os_pages_interleave(pages, numa_nodes, timeout_msecs)
}

/// C: real 1 GiB (or 2 MiB fallback) hugetlb pages bound to `numa_node`;
/// `ENOMEM` when the OS has none configured (no silent normal-page fallback).
#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_reserve_huge_os_pages_at_ex(
    pages: usize,
    numa_node: i32,
    timeout_msecs: usize,
    exclusive: bool,
    arena_id: *mut *mut c_void,
) -> i32 {
    if !arena_id.is_null() {
        *arena_id = core::ptr::null_mut();
    }
    match elymalloc_core::mi_arena::reserve_huge_os_pages_at(
        pages,
        numa_node,
        timeout_msecs,
        exclusive,
    ) {
        Ok(a) => {
            if !arena_id.is_null() {
                *arena_id = a as *mut c_void;
            }
            0
        }
        Err(e) => e,
    }
}

/// Deprecated C API: interleave over all nodes, `max_secs` as the timeout.
#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_reserve_huge_os_pages(
    pages: usize,
    max_secs: f64,
    pages_reserved: *mut usize,
) -> i32 {
    if !pages_reserved.is_null() {
        *pages_reserved = 0;
    }
    let timeout = if max_secs > 0.0 {
        (max_secs * 1000.0) as usize
    } else {
        0
    };
    let rc = mi_reserve_huge_os_pages_interleave(pages, 0, timeout);
    if !pages_reserved.is_null() {
        *pages_reserved = if rc == 0 { pages } else { 0 };
    }
    rc
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_register_deferred_free(f: *mut c_void, arg: *mut c_void) {
    elymalloc_core::hooks::register_deferred_free(f, arg);
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_register_output(f: *mut c_void, arg: *mut c_void) {
    OUT_FN.store(f as *mut (), Ordering::Release);
    OUT_ARG.store(arg, Ordering::Release);
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_register_error(f: *mut c_void, arg: *mut c_void) {
    elymalloc_core::hooks::register_error(f, arg);
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_thread_set_in_threadpool() {
    elymalloc_core::theap_set_in_threadpool(elymalloc_core::theap_get_default());
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_collect_reduce(target_thread_owned: usize) {
    elymalloc_core::collect_reduce(target_thread_owned);
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_process_info(
    elapsed_msecs: *mut usize,
    user_msecs: *mut usize,
    system_msecs: *mut usize,
    current_rss: *mut usize,
    peak_rss: *mut usize,
    current_commit: *mut usize,
    peak_commit: *mut usize,
    page_faults: *mut usize,
) {
    #[cfg(unix)]
    {
        let mut ru: libc::rusage = core::mem::zeroed();
        libc::getrusage(libc::RUSAGE_SELF, &mut ru);
        let user = (ru.ru_utime.tv_sec as usize)
            .saturating_mul(1000)
            .saturating_add((ru.ru_utime.tv_usec as usize) / 1000);
        let sys = (ru.ru_stime.tv_sec as usize)
            .saturating_mul(1000)
            .saturating_add((ru.ru_stime.tv_usec as usize) / 1000);
        let rss = (ru.ru_maxrss as usize).saturating_mul(1024);
        let faults = ru.ru_majflt as usize;
        if !elapsed_msecs.is_null() {
            *elapsed_msecs = user.saturating_add(sys);
        }
        if !user_msecs.is_null() {
            *user_msecs = user;
        }
        if !system_msecs.is_null() {
            *system_msecs = sys;
        }
        if !current_rss.is_null() {
            *current_rss = rss;
        }
        if !peak_rss.is_null() {
            *peak_rss = rss;
        }
        if !current_commit.is_null() {
            *current_commit = rss;
        }
        if !peak_commit.is_null() {
            *peak_commit = rss;
        }
        if !page_faults.is_null() {
            *page_faults = faults;
        }
    }
    #[cfg(not(unix))]
    {
        let z = |p: *mut usize| {
            if !p.is_null() {
                *p = 0;
            }
        };
        z(elapsed_msecs);
        z(user_msecs);
        z(system_msecs);
        z(current_rss);
        z(peak_rss);
        z(current_commit);
        z(peak_commit);
        z(page_faults);
    }
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_process_info_print() {
    mi_process_info_print_out(core::ptr::null_mut(), core::ptr::null_mut());
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_process_info_print_out(out: *mut c_void, arg: *mut c_void) {
    let mut elapsed = 0usize;
    let mut user = 0usize;
    let mut sys = 0usize;
    let mut rss = 0usize;
    let mut peak_rss = 0usize;
    let mut commit = 0usize;
    let mut peak_commit = 0usize;
    let mut faults = 0usize;
    mi_process_info(
        &mut elapsed,
        &mut user,
        &mut sys,
        &mut rss,
        &mut peak_rss,
        &mut commit,
        &mut peak_commit,
        &mut faults,
    );
    let mut buf = [0 as libc::c_char; 256];
    libc::snprintf(
        buf.as_mut_ptr(),
        buf.len(),
        c"elapsed: %zu ms, user: %zu ms, sys: %zu ms, rss: %zu, peak rss: %zu, page faults: %zu\n"
            .as_ptr(),
        elapsed,
        user,
        sys,
        rss,
        peak_rss,
        faults,
    );
    emit_cstr(out, arg, buf.as_ptr());
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_options_print_out(out: *mut c_void, arg: *mut c_void) {
    let mut buf = [0 as libc::c_char; 128];
    libc::snprintf(
        buf.as_mut_ptr(),
        buf.len(),
        c"v%i.%i.%i (rust rewrite)\n".as_ptr(),
        elymalloc_core::MI_MALLOC_VERSION / 10000,
        (elymalloc_core::MI_MALLOC_VERSION % 10000) / 100,
        elymalloc_core::MI_MALLOC_VERSION % 100,
    );
    emit_cstr(out, arg, buf.as_ptr());
    for i in 0..elymalloc_core::mi_options::NAMES.len() {
        let Some(name) = elymalloc_core::mi_options::name(i as i32) else {
            continue;
        };
        let mut namebuf = [0u8; 64];
        if name.len() + 1 > namebuf.len() {
            continue;
        }
        namebuf[..name.len()].copy_from_slice(name.as_bytes());
        libc::snprintf(
            buf.as_mut_ptr(),
            buf.len(),
            c"option '%s': %ld\n".as_ptr(),
            namebuf.as_ptr(),
            elymalloc_core::mi_options::get(i as i32) as libc::c_long,
        );
        emit_cstr(out, arg, buf.as_ptr());
    }
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_reallocn(p: *mut c_void, count: usize, size: usize) -> *mut c_void {
    mi_reallocarray(p, count, size)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_calloc_aligned_at(
    count: usize,
    size: usize,
    alignment: usize,
    offset: usize,
) -> *mut c_void {
    let Some(total) = cabi_guards::checked_calloc_size(count, size) else {
        report_enomem();
        return core::ptr::null_mut();
    };
    if !cabi_guards::is_valid_cabi_alignment(alignment) {
        report_einval();
        return core::ptr::null_mut();
    }
    if total == usize::MAX {
        report_enomem();
        return core::ptr::null_mut();
    }
    let p = mi::malloc_aligned_at(total, alignment, offset);
    if !p.is_null() {
        core::ptr::write_bytes(p, 0, total);
    }
    pvoid(p)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_realloc_aligned_at(
    p: *mut c_void,
    newsize: usize,
    alignment: usize,
    offset: usize,
) -> *mut c_void {
    if !cabi_guards::is_valid_cabi_alignment(alignment) {
        report_einval();
        return core::ptr::null_mut();
    }
    if newsize == usize::MAX {
        report_enomem();
        return core::ptr::null_mut();
    }
    if p.is_null() {
        return pvoid(mi::malloc_aligned_at(newsize, alignment, offset));
    }
    if !cabi_guards::is_plausible_ptr_addr(p as usize) {
        report_einval();
        return core::ptr::null_mut();
    }
    let old = mi::usable_size(p as *const u8);
    if old >= newsize && cabi_guards::is_valid_aligned_at(p as usize, alignment, offset) {
        return p;
    }
    let Some(copy_len) = cabi_guards::checked_realloc_copy_len(old, newsize) else {
        report_enomem();
        return core::ptr::null_mut();
    };
    let q = mi::malloc_aligned_at(newsize, alignment, offset);
    if q.is_null() {
        return core::ptr::null_mut();
    }
    core::ptr::copy_nonoverlapping(p as *const u8, q, copy_len);
    mi::free(pu8(p));
    pvoid(q)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_heap_strdup(
    heap: *mut elymalloc_core::Heap,
    s: *const libc::c_char,
) -> *mut libc::c_char {
    if s.is_null() {
        return core::ptr::null_mut();
    }
    let n = libc::strlen(s);
    let d = elymalloc_core::heap_malloc(heap, n + 1) as *mut libc::c_char;
    if !d.is_null() {
        core::ptr::copy_nonoverlapping(s, d, n + 1);
    }
    d
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_heap_strndup(
    heap: *mut elymalloc_core::Heap,
    s: *const libc::c_char,
    n: usize,
) -> *mut libc::c_char {
    if s.is_null() {
        return core::ptr::null_mut();
    }
    let mut len = 0usize;
    while len < n && *s.add(len) != 0 {
        len += 1;
    }
    let d = elymalloc_core::heap_malloc(heap, len + 1) as *mut libc::c_char;
    if !d.is_null() {
        core::ptr::copy_nonoverlapping(s, d, len);
        *d.add(len) = 0;
    }
    d
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_heap_realpath(
    heap: *mut elymalloc_core::Heap,
    fname: *const libc::c_char,
    resolved_name: *mut libc::c_char,
) -> *mut libc::c_char {
    #[cfg(unix)]
    {
        if !resolved_name.is_null() {
            return libc::realpath(fname, resolved_name);
        }
        const PATH_MAX: usize = 4096;
        let mut buf = [0 as libc::c_char; PATH_MAX];
        let r = libc::realpath(fname, buf.as_mut_ptr());
        if r.is_null() {
            return core::ptr::null_mut();
        }
        mi_heap_strdup(heap, buf.as_ptr())
    }
    #[cfg(not(unix))]
    {
        let _ = (heap, fname, resolved_name);
        core::ptr::null_mut()
    }
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_heap_reallocn(
    heap: *mut elymalloc_core::Heap,
    p: *mut c_void,
    count: usize,
    size: usize,
) -> *mut c_void {
    let Some(total) = count.checked_mul(size) else {
        return core::ptr::null_mut();
    };
    mi_heap_realloc(heap, p, total)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_heap_reallocf(
    heap: *mut elymalloc_core::Heap,
    p: *mut c_void,
    newsize: usize,
) -> *mut c_void {
    let q = mi_heap_realloc(heap, p, newsize);
    if q.is_null() && !p.is_null() && newsize != 0 {
        mi_free(p);
    }
    q
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_heap_zalloc_aligned(
    heap: *mut elymalloc_core::Heap,
    size: usize,
    alignment: usize,
) -> *mut c_void {
    let p = elymalloc_core::heap_malloc_aligned(heap, size, alignment);
    if !p.is_null() {
        core::ptr::write_bytes(p, 0, size);
    }
    pvoid(p)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_heap_rezalloc_sized(
    heap: *mut elymalloc_core::Heap,
    p: *mut c_void,
    oldsize: usize,
    newsize: usize,
) -> *mut c_void {
    if p.is_null() {
        return mi_heap_zalloc(heap, newsize);
    }
    let usable = mi::usable_size(p as *const u8);
    let old = oldsize.min(usable);
    let q = elymalloc_core::heap_malloc(heap, newsize);
    if q.is_null() {
        return core::ptr::null_mut();
    }
    let copy_size = old.min(newsize);
    if copy_size != 0 {
        core::ptr::copy_nonoverlapping(p as *const u8, q, copy_size);
    }
    let new_usable = mi::usable_size(q as *const u8);
    if new_usable > copy_size {
        core::ptr::write_bytes(q.add(copy_size), 0, new_usable - copy_size);
    }
    mi::free(pu8(p));
    pvoid(q)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_heap_rezalloc(
    heap: *mut elymalloc_core::Heap,
    p: *mut c_void,
    newsize: usize,
) -> *mut c_void {
    mi_heap_rezalloc_sized(heap, p, usize::MAX, newsize)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_heap_recalloc_sized(
    heap: *mut elymalloc_core::Heap,
    p: *mut c_void,
    oldcount: usize,
    newcount: usize,
    size: usize,
) -> *mut c_void {
    let Some(total) = newcount.checked_mul(size) else {
        return core::ptr::null_mut();
    };
    let oldtotal = oldcount.saturating_mul(size);
    mi_heap_rezalloc_sized(heap, p, oldtotal, total)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_heap_rezalloc_aligned_sized(
    heap: *mut elymalloc_core::Heap,
    p: *mut c_void,
    oldsize: usize,
    newsize: usize,
    alignment: usize,
) -> *mut c_void {
    mi_heap_rezalloc_aligned_at_sized(heap, p, oldsize, newsize, alignment, 0)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_heap_rezalloc_aligned_at_sized(
    heap: *mut elymalloc_core::Heap,
    p: *mut c_void,
    oldsize: usize,
    newsize: usize,
    alignment: usize,
    offset: usize,
) -> *mut c_void {
    if p.is_null() {
        return mi_heap_zalloc_aligned_at(heap, newsize, alignment, offset);
    }
    let usable = mi::usable_size(p as *const u8);
    let old = oldsize.min(usable);
    let q = elymalloc_core::heap_malloc_aligned_at(heap, newsize, alignment, offset);
    if q.is_null() {
        return core::ptr::null_mut();
    }
    let copy_size = old.min(newsize);
    if copy_size != 0 {
        core::ptr::copy_nonoverlapping(p as *const u8, q, copy_size);
    }
    let new_usable = mi::usable_size(q as *const u8);
    if new_usable > copy_size {
        core::ptr::write_bytes(q.add(copy_size), 0, new_usable - copy_size);
    }
    mi::free(pu8(p));
    pvoid(q)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_heap_recalloc_aligned_sized(
    heap: *mut elymalloc_core::Heap,
    p: *mut c_void,
    oldcount: usize,
    newcount: usize,
    size: usize,
    alignment: usize,
) -> *mut c_void {
    let Some(total) = newcount.checked_mul(size) else {
        return core::ptr::null_mut();
    };
    let oldtotal = oldcount.saturating_mul(size);
    mi_heap_rezalloc_aligned_sized(heap, p, oldtotal, total, alignment)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_heap_recalloc_aligned_at_sized(
    heap: *mut elymalloc_core::Heap,
    p: *mut c_void,
    oldcount: usize,
    newcount: usize,
    size: usize,
    alignment: usize,
    offset: usize,
) -> *mut c_void {
    let Some(total) = newcount.checked_mul(size) else {
        return core::ptr::null_mut();
    };
    let oldtotal = oldcount.saturating_mul(size);
    mi_heap_rezalloc_aligned_at_sized(heap, p, oldtotal, total, alignment, offset)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_heap_zalloc_aligned_at(
    heap: *mut elymalloc_core::Heap,
    size: usize,
    alignment: usize,
    offset: usize,
) -> *mut c_void {
    let p = elymalloc_core::heap_malloc_aligned_at(heap, size, alignment, offset);
    if !p.is_null() {
        core::ptr::write_bytes(p, 0, size);
    }
    pvoid(p)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_heap_calloc_aligned(
    heap: *mut elymalloc_core::Heap,
    count: usize,
    size: usize,
    alignment: usize,
) -> *mut c_void {
    let Some(total) = count.checked_mul(size) else {
        return core::ptr::null_mut();
    };
    mi_heap_zalloc_aligned(heap, total, alignment)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_heap_calloc_aligned_at(
    heap: *mut elymalloc_core::Heap,
    count: usize,
    size: usize,
    alignment: usize,
    offset: usize,
) -> *mut c_void {
    let Some(total) = count.checked_mul(size) else {
        return core::ptr::null_mut();
    };
    mi_heap_zalloc_aligned_at(heap, total, alignment, offset)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_heap_realloc_aligned(
    heap: *mut elymalloc_core::Heap,
    p: *mut c_void,
    newsize: usize,
    alignment: usize,
) -> *mut c_void {
    mi_heap_realloc_aligned_at(heap, p, newsize, alignment, 0)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_heap_realloc_aligned_at(
    heap: *mut elymalloc_core::Heap,
    p: *mut c_void,
    newsize: usize,
    alignment: usize,
    offset: usize,
) -> *mut c_void {
    if p.is_null() {
        return mi_heap_malloc_aligned_at(heap, newsize, alignment, offset);
    }
    let old = mi::usable_size(p as *const u8);
    let aligned_ok = if offset.is_multiple_of(alignment) {
        (p as usize).is_multiple_of(alignment)
    } else {
        (p as usize).wrapping_add(offset).is_multiple_of(alignment)
    };
    if old >= newsize && aligned_ok {
        return p;
    }
    let q = elymalloc_core::heap_malloc_aligned_at(heap, newsize, alignment, offset);
    if q.is_null() {
        return core::ptr::null_mut();
    }
    core::ptr::copy_nonoverlapping(p as *const u8, q, old.min(newsize));
    mi::free(pu8(p));
    pvoid(q)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_heap_recalloc(
    heap: *mut elymalloc_core::Heap,
    p: *mut c_void,
    newcount: usize,
    size: usize,
) -> *mut c_void {
    let Some(total) = newcount.checked_mul(size) else {
        return core::ptr::null_mut();
    };
    mi_heap_rezalloc(heap, p, total)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_heap_rezalloc_aligned(
    heap: *mut elymalloc_core::Heap,
    p: *mut c_void,
    newsize: usize,
    alignment: usize,
) -> *mut c_void {
    mi_heap_rezalloc_aligned_at(heap, p, newsize, alignment, 0)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_heap_rezalloc_aligned_at(
    heap: *mut elymalloc_core::Heap,
    p: *mut c_void,
    newsize: usize,
    alignment: usize,
    offset: usize,
) -> *mut c_void {
    if p.is_null() {
        return mi_heap_zalloc_aligned_at(heap, newsize, alignment, offset);
    }
    let old = mi::usable_size(p as *const u8);
    let q = mi_heap_realloc_aligned_at(heap, p, newsize, alignment, offset);
    if !q.is_null() && newsize > old {
        core::ptr::write_bytes((q as *mut u8).add(old), 0, newsize - old);
    }
    q
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_heap_recalloc_aligned(
    heap: *mut elymalloc_core::Heap,
    p: *mut c_void,
    newcount: usize,
    size: usize,
    alignment: usize,
) -> *mut c_void {
    let Some(total) = newcount.checked_mul(size) else {
        return core::ptr::null_mut();
    };
    mi_heap_rezalloc_aligned(heap, p, total, alignment)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_heap_recalloc_aligned_at(
    heap: *mut elymalloc_core::Heap,
    p: *mut c_void,
    newcount: usize,
    size: usize,
    alignment: usize,
    offset: usize,
) -> *mut c_void {
    let Some(total) = newcount.checked_mul(size) else {
        return core::ptr::null_mut();
    };
    mi_heap_rezalloc_aligned_at(heap, p, total, alignment, offset)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_umalloc_aligned(
    size: usize,
    alignment: usize,
    block_size: *mut usize,
) -> *mut c_void {
    let p = mi::malloc_aligned(size, alignment);
    if !p.is_null() && !block_size.is_null() {
        *block_size = mi::usable_size(p as *const u8);
    }
    pvoid(p)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_uzalloc_aligned(
    size: usize,
    alignment: usize,
    block_size: *mut usize,
) -> *mut c_void {
    let p = mi_umalloc_aligned(size, alignment, block_size);
    if !p.is_null() {
        core::ptr::write_bytes(p as *mut u8, 0, size);
    }
    p
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_umalloc_small(size: usize, block_size: *mut usize) -> *mut c_void {
    mi_umalloc(size, block_size)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_uzalloc_small(size: usize, block_size: *mut usize) -> *mut c_void {
    let p = mi_umalloc(size, block_size);
    if !p.is_null() {
        core::ptr::write_bytes(p as *mut u8, 0, size);
    }
    p
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_free_aligned(p: *mut c_void, _alignment: usize) {
    mi_free(p);
}

unsafe fn print_stats(stats: &elymalloc_core::Stats, out: *mut c_void, arg: *mut c_void) {
    let mut buf = [0 as libc::c_char; 256];
    libc::snprintf(
        buf.as_mut_ptr(),
        buf.len(),
        c"mimalloc: pages current %lld peak %lld total %lld, malloc current %lld peak %lld count %lld\n"
            .as_ptr(),
        stats.pages.current as libc::c_longlong,
        stats.pages.peak as libc::c_longlong,
        stats.pages.total as libc::c_longlong,
        stats.malloc_normal.current as libc::c_longlong,
        stats.malloc_normal.peak as libc::c_longlong,
        stats.malloc_normal_count.total as libc::c_longlong,
    );
    emit_cstr(out, arg, buf.as_ptr());
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_stats_print(out: *mut c_void) {
    mi_stats_print_out(out, core::ptr::null_mut());
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_stats_print_out(out: *mut c_void, arg: *mut c_void) {
    let mut stats = core::mem::zeroed();
    if !mi_stats_get(&mut stats) {
        return;
    }
    print_stats(&stats, out, arg);
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_stats_reset() {
    elymalloc_core::mi_stats::reset();
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_stats_get(stats: *mut elymalloc_core::Stats) -> bool {
    if stats.is_null() {
        return false;
    }
    elymalloc_core::mi_stats::fill(stats);
    true
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_options_print() {
    mi_options_print_out(core::ptr::null_mut(), core::ptr::null_mut());
}

#[repr(C)]
struct ArenaPrintCtx {
    out: *mut c_void,
    arg: *mut c_void,
    n: usize,
}

unsafe extern "C" fn arena_print_visitor(a: *mut elymalloc_core::Arena, arg: *mut c_void) -> bool {
    let ctx = &mut *(arg as *mut ArenaPrintCtx);
    let exclusive = if (*a).exclusive {
        c", exclusive".as_ptr() as *const u8
    } else {
        c"".as_ptr() as *const u8
    };
    let owned = if (*a).owned {
        c", owned".as_ptr() as *const u8
    } else {
        c"".as_ptr() as *const u8
    };
    let mut buf = [0 as libc::c_char; 256];
    libc::snprintf(
        buf.as_mut_ptr(),
        buf.len(),
        c"arena %zu at %p: %zu bytes%s%s, numa: %i\n".as_ptr(),
        ctx.n,
        a,
        (*a).size,
        exclusive as *const libc::c_char,
        owned as *const libc::c_char,
        (*a).numa_node,
    );
    emit_cstr(ctx.out, ctx.arg, buf.as_ptr());
    ctx.n += 1;
    true
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_debug_show_arenas() {
    mi_arenas_print();
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_arenas_print() {
    let mut ctx = ArenaPrintCtx {
        out: core::ptr::null_mut(),
        arg: core::ptr::null_mut(),
        n: 0,
    };
    elymalloc_core::mi_arena::visit_all(
        arena_print_visitor,
        &mut ctx as *mut ArenaPrintCtx as *mut c_void,
    );
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_arenas_purge() {
    elymalloc_core::arenas_purge();
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
#[allow(clippy::unnecessary_cast)] // c_long is i64 on LP64 Linux, i32 on LLP64 Windows.
pub unsafe extern "C" fn mi_option_set(option: i32, value: libc::c_long) {
    elymalloc_core::mi_options::set(option, value as i64);
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
#[allow(clippy::unnecessary_cast)] // c_long is i64 on LP64 Linux, i32 on LLP64 Windows.
pub unsafe extern "C" fn mi_option_set_default(option: i32, value: libc::c_long) {
    elymalloc_core::mi_options::set(option, value as i64);
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_option_enable(option: i32) {
    elymalloc_core::mi_options::enable(option);
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_option_disable(option: i32) {
    elymalloc_core::mi_options::disable(option);
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_option_set_enabled(option: i32, enable: bool) {
    if enable {
        elymalloc_core::mi_options::enable(option);
    } else {
        elymalloc_core::mi_options::disable(option);
    }
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_option_is_enabled(option: i32) -> bool {
    elymalloc_core::mi_options::is_enabled(option)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_option_get(option: i32) -> libc::c_long {
    elymalloc_core::mi_options::get(option) as libc::c_long
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
#[allow(clippy::unnecessary_cast)] // c_long is i64 on LP64 Linux, i32 on LLP64 Windows.
pub unsafe extern "C" fn mi_option_get_clamp(
    option: i32,
    min: libc::c_long,
    max: libc::c_long,
) -> libc::c_long {
    elymalloc_core::mi_options::clamp(option, min as i64, max as i64) as libc::c_long
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_option_get_size(option: i32) -> usize {
    elymalloc_core::mi_options::get_size(option)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_arena_min_size() -> usize {
    elymalloc_core::mi_arena::ARENA_MIN_SIZE
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_is_in_heap_region(p: *const c_void) -> bool {
    mi::usable_size(p as *const u8) != 0 || p.is_null()
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_option_set_enabled_default(option: i32, enable: bool) {
    mi_option_set_enabled(option, enable);
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi__expand(p: *mut c_void, newsize: usize) -> *mut c_void {
    let q = mi_expand(p, newsize);
    if q.is_null() {
        set_enomem();
    }
    q
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_aligned_recalloc(
    p: *mut c_void,
    newcount: usize,
    size: usize,
    alignment: usize,
) -> *mut c_void {
    mi_recalloc_aligned(p, newcount, size, alignment)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_aligned_offset_recalloc(
    p: *mut c_void,
    newcount: usize,
    size: usize,
    alignment: usize,
    offset: usize,
) -> *mut c_void {
    mi_recalloc_aligned_at(p, newcount, size, alignment, offset)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_free_size_aligned(p: *mut c_void, size: usize, alignment: usize) {
    mi::free_size_aligned(pu8(p), size, alignment);
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_mbsdup(s: *const u8) -> *mut u8 {
    mi_strdup(s as *const libc::c_char) as *mut u8
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_wcsdup(s: *const libc::wchar_t) -> *mut libc::wchar_t {
    if s.is_null() {
        return core::ptr::null_mut();
    }
    let mut n = 0usize;
    while *s.add(n) != 0 {
        n += 1;
    }
    let bytes = (n + 1).saturating_mul(core::mem::size_of::<libc::wchar_t>());
    let p = mi::malloc(bytes) as *mut libc::wchar_t;
    if !p.is_null() {
        core::ptr::copy_nonoverlapping(s, p, n + 1);
    }
    p
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_dupenv_s(
    buf: *mut *mut libc::c_char,
    size: *mut usize,
    name: *const libc::c_char,
) -> i32 {
    if !size.is_null() {
        *size = 0;
    }
    if buf.is_null() || name.is_null() {
        return libc::EINVAL;
    }
    let p = libc::getenv(name);
    if p.is_null() {
        *buf = core::ptr::null_mut();
        return 0;
    }
    *buf = mi_strdup(p);
    if (*buf).is_null() {
        return libc::ENOMEM;
    }
    if !size.is_null() {
        *size = libc::strlen(p) + 1;
    }
    0
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_wdupenv_s(
    buf: *mut *mut libc::wchar_t,
    size: *mut usize,
    name: *const libc::wchar_t,
) -> i32 {
    if !size.is_null() {
        *size = 0;
    }
    if buf.is_null() || name.is_null() {
        return libc::EINVAL;
    }
    *buf = core::ptr::null_mut();
    libc::EINVAL
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_manage_memory(
    start: *mut c_void,
    size: usize,
    is_committed: bool,
    is_pinned: bool,
    is_zero: bool,
    numa_node: i32,
    exclusive: bool,
    _commit_fun: *mut c_void,
    _commit_fun_arg: *mut c_void,
    arena_id: *mut *mut c_void,
) -> bool {
    mi_manage_os_memory_ex(
        start,
        size,
        is_committed,
        is_pinned,
        is_zero,
        numa_node,
        exclusive,
        arena_id,
    )
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_unsafe_heap_page_is_under_utilized(
    heap: *mut elymalloc_core::Heap,
    p: *mut c_void,
    perc_threshold: usize,
) -> bool {
    elymalloc_core::page_is_under_utilized(heap, p as *const u8, perc_threshold)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_stats_merge() {
    elymalloc_core::stats_merge();
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_thread_stats_print_out(out: *mut c_void, arg: *mut c_void) {
    let mut stats = core::mem::zeroed();
    if !mi_theap_stats_get(mi_theap_get_default(), &mut stats) {
        return;
    }
    print_stats(&stats, out, arg);
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_heap_stats_merge_to_subproc(heap: *mut elymalloc_core::Heap) {
    elymalloc_core::heap_stats_merge_to_subproc(heap);
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_stats_get_bin_size(bin: usize) -> usize {
    elymalloc_core::mi_stats::get_bin_size(bin)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_heap_stats_get(
    heap: *mut elymalloc_core::Heap,
    stats: *mut elymalloc_core::Stats,
) -> bool {
    elymalloc_core::heap_stats_get(heap, stats)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_theap_stats_get(
    theap: *mut elymalloc_core::Theap,
    stats: *mut elymalloc_core::Stats,
) -> bool {
    elymalloc_core::theap_stats_get(theap, stats)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_theap_stats_merge_to_heap(theap: *mut elymalloc_core::Theap) {
    elymalloc_core::theap_stats_merge_to_heap(theap);
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_subproc_stats_get(
    subproc: elymalloc_core::SubprocId,
    stats: *mut elymalloc_core::Stats,
) -> bool {
    elymalloc_core::mi_subproc::stats_get(subproc, stats, false)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_subproc_stats_get_exclusive(
    subproc: elymalloc_core::SubprocId,
    stats: *mut elymalloc_core::Stats,
) -> bool {
    elymalloc_core::mi_subproc::stats_get(subproc, stats, true)
}

unsafe fn stats_as_json(
    stats: *mut elymalloc_core::Stats,
    buf_size: usize,
    buf: *mut libc::c_char,
) -> *mut libc::c_char {
    if stats.is_null() {
        return core::ptr::null_mut();
    }
    let mut tmp = [0 as libc::c_char; 256];
    let n = libc::snprintf(
        tmp.as_mut_ptr(),
        tmp.len(),
        c"{\"stat_version\":%zu,\"mimalloc_version\":%d,\"pages\":{\"current\":%lld,\"peak\":%lld,\"total\":%lld}}\n"
            .as_ptr(),
        (*stats).version,
        elymalloc_core::MI_MALLOC_VERSION,
        (*stats).pages.current as libc::c_longlong,
        (*stats).pages.peak as libc::c_longlong,
        (*stats).pages.total as libc::c_longlong,
    );
    if n < 0 {
        return core::ptr::null_mut();
    }
    let need = (n as usize) + 1;
    if buf.is_null() {
        let out = mi::malloc(need) as *mut libc::c_char;
        if out.is_null() {
            return core::ptr::null_mut();
        }
        core::ptr::copy_nonoverlapping(tmp.as_ptr(), out, need);
        return out;
    }
    if buf_size < need {
        return core::ptr::null_mut();
    }
    core::ptr::copy_nonoverlapping(tmp.as_ptr(), buf, need);
    buf
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_stats_as_json(
    stats: *mut elymalloc_core::Stats,
    buf_size: usize,
    buf: *mut libc::c_char,
) -> *mut libc::c_char {
    stats_as_json(stats, buf_size, buf)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_stats_get_json(
    buf_size: usize,
    buf: *mut libc::c_char,
) -> *mut libc::c_char {
    let mut stats = core::mem::zeroed();
    if !mi_stats_get(&mut stats) {
        return core::ptr::null_mut();
    }
    stats_as_json(&mut stats, buf_size, buf)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_heap_stats_get_json(
    heap: *mut elymalloc_core::Heap,
    buf_size: usize,
    buf: *mut libc::c_char,
) -> *mut libc::c_char {
    let mut stats = core::mem::zeroed();
    if !mi_heap_stats_get(heap, &mut stats) {
        return core::ptr::null_mut();
    }
    stats_as_json(&mut stats, buf_size, buf)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_subproc_stats_get_json(
    subproc: elymalloc_core::SubprocId,
    buf_size: usize,
    buf: *mut libc::c_char,
) -> *mut libc::c_char {
    let mut stats = core::mem::zeroed();
    if !mi_subproc_stats_get(subproc, &mut stats) {
        return core::ptr::null_mut();
    }
    stats_as_json(&mut stats, buf_size, buf)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_heap_stats_print_out(
    _heap: *mut elymalloc_core::Heap,
    out: *mut c_void,
    arg: *mut c_void,
) {
    mi_stats_print_out(out, arg);
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_subproc_stats_print_out(
    _subproc: elymalloc_core::SubprocId,
    out: *mut c_void,
    arg: *mut c_void,
) {
    mi_stats_print_out(out, arg);
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_subproc_heap_stats_print_out(
    _subproc: elymalloc_core::SubprocId,
    out: *mut c_void,
    arg: *mut c_void,
) {
    mi_stats_print_out(out, arg);
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_heap_profile(
    heap: *mut elymalloc_core::Heap,
    profiler: *mut elymalloc_core::Profiler,
) -> bool {
    elymalloc_core::heap_profile(heap, profiler)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_heap_profile_disable(heap: *mut elymalloc_core::Heap) {
    elymalloc_core::heap_profile_disable(heap);
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_subproc_profile(
    subproc: elymalloc_core::SubprocId,
    profiler: *mut elymalloc_core::Profiler,
) -> bool {
    elymalloc_core::subproc_profile(subproc, profiler)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_profile(profiler: *mut elymalloc_core::Profiler) -> bool {
    elymalloc_core::attach_profile(profiler)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_profiler_start(profiler: *mut elymalloc_core::Profiler) -> bool {
    elymalloc_core::profiler_start(profiler)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_profiler_stop(profiler: *mut elymalloc_core::Profiler) -> bool {
    elymalloc_core::profiler_stop(profiler)
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_profiler_snapshot(profiler: *mut elymalloc_core::Profiler) {
    elymalloc_core::profiler_snapshot(profiler);
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_pprof_profiler_new(
    _initial_threshold: usize,
    _base_file_name: *const libc::c_char,
    _alloc_interval_size: usize,
    _inuse_interval_size: usize,
    _time_interval_secs: usize,
) -> *mut elymalloc_core::Profiler {
    core::ptr::null_mut()
}

#[cfg_attr(not(feature = "preload-only"), no_mangle)]
pub unsafe extern "C" fn mi_pprof_profiler_delete(_profiler: *mut elymalloc_core::Profiler) {}

// ---------------------------------------------------------------------------
// libc override symbols (`malloc`, `free`, `posix_memalign`, …)
// Must be strong `T` so `LD_PRELOAD` interposes glibc/musl.
//
// Do not export `strdup` / `reallocarray` / `__libc_*`. Chromium's executable
// owns `realloc` (PartitionAlloc). DSOs still bind those extra symbols to a
// preloaded allocator, then PA `realloc`s the pointers and SIGSEGVs. Graphene
// hardened_malloc-light stays compatible by exporting only the malloc family.
// `mi_strdup` / `mi_reallocarray` remain on the C API.
// ---------------------------------------------------------------------------

#[no_mangle]
pub unsafe extern "C" fn malloc(size: usize) -> *mut c_void {
    mi_malloc(size)
}

#[no_mangle]
pub unsafe extern "C" fn calloc(count: usize, size: usize) -> *mut c_void {
    mi_calloc(count, size)
}

#[no_mangle]
pub unsafe extern "C" fn realloc(p: *mut c_void, newsize: usize) -> *mut c_void {
    mi_realloc(p, newsize)
}

#[no_mangle]
pub unsafe extern "C" fn free(p: *mut c_void) {
    mi_free(p);
}

#[no_mangle]
pub unsafe extern "C" fn free_sized(p: *mut c_void, size: usize) {
    mi_free_sized(p, size);
}

#[no_mangle]
pub unsafe extern "C" fn free_aligned_sized(p: *mut c_void, alignment: usize, size: usize) {
    mi_free_aligned_sized(p, alignment, size);
}

#[no_mangle]
pub unsafe extern "C" fn malloc_size(p: *const c_void) -> usize {
    mi_malloc_size(p)
}

#[no_mangle]
pub unsafe extern "C" fn malloc_usable_size(p: *mut c_void) -> usize {
    mi_malloc_usable_size(p)
}

#[no_mangle]
pub unsafe extern "C" fn malloc_good_size(size: usize) -> usize {
    mi_malloc_good_size(size)
}

#[no_mangle]
pub unsafe extern "C" fn posix_memalign(p: *mut *mut c_void, alignment: usize, size: usize) -> i32 {
    mi_posix_memalign(p, alignment, size)
}

#[no_mangle]
pub unsafe extern "C" fn aligned_alloc(alignment: usize, size: usize) -> *mut c_void {
    mi_aligned_alloc(alignment, size)
}

#[no_mangle]
pub unsafe extern "C" fn memalign(alignment: usize, size: usize) -> *mut c_void {
    mi_memalign(alignment, size)
}

#[no_mangle]
pub unsafe extern "C" fn valloc(size: usize) -> *mut c_void {
    mi_valloc(size)
}

#[no_mangle]
pub unsafe extern "C" fn pvalloc(size: usize) -> *mut c_void {
    mi_pvalloc(size)
}

#[no_mangle]
pub unsafe extern "C" fn cfree(p: *mut c_void) {
    mi_free(p);
}

#[no_mangle]
pub unsafe extern "C" fn _aligned_malloc(size: usize, alignment: usize) -> *mut c_void {
    mi_malloc_aligned(size, alignment)
}

// Itanium C++ new/delete (64-bit). Same strong symbols as C mimalloc's
// shared/static libraries. Programs that `#include <mimalloc-new-delete.h>`
// must not also statically whole-archive this library (mold does that
// include only for a *dynamic* system mimalloc).
#[cfg(not(all(windows, target_env = "msvc")))]
#[path = "cxx_new_delete.rs"]
mod cxx_new_delete;

#[cfg(all(windows, target_env = "msvc"))]
#[path = "cxx_new_delete_msvc.rs"]
mod cxx_new_delete;

#[cfg(target_os = "macos")]
mod osx_interpose;

#[cfg(target_os = "linux")]
#[used]
#[link_section = ".init_array"]
static INIT: extern "C" fn() = mi_ctor;

#[cfg(target_os = "macos")]
#[used]
#[link_section = "__DATA,__mod_init_func"]
static INIT: extern "C" fn() = mi_ctor;

#[cfg(windows)]
#[used]
#[link_section = ".CRT$XCU"]
static INIT: extern "C" fn() = mi_ctor;

#[cfg(not(any(all(target_os = "linux", target_env = "gnu"), windows)))]
extern "C" fn process_done_atexit() {
    unsafe {
        mi_process_done();
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
unsafe extern "C" fn process_done_cxa(_: *mut c_void) {
    mi_process_done();
}

extern "C" fn mi_ctor() {
    elymalloc_core::init();
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        unsafe extern "C" {
            fn __cxa_atexit(
                f: Option<unsafe extern "C" fn(*mut c_void)>,
                arg: *mut c_void,
                dso: *mut c_void,
            ) -> i32;
        }
        let _ = unsafe {
            __cxa_atexit(
                Some(process_done_cxa),
                core::ptr::null_mut(),
                core::ptr::null_mut(),
            )
        };
    }
    #[cfg(all(not(all(target_os = "linux", target_env = "gnu")), not(windows)))]
    {
        let _ = unsafe { libc::atexit(process_done_atexit) };
    }
}

#[cfg(windows)]
#[used]
#[link_section = ".CRT$XLB"]
static TLS_CB: unsafe extern "system" fn(*mut c_void, u32, *mut c_void) = tls_callback;

#[cfg(windows)]
unsafe extern "system" fn tls_callback(_h: *mut c_void, reason: u32, _reserved: *mut c_void) {
    const DLL_PROCESS_DETACH: u32 = 0;
    const DLL_THREAD_DETACH: u32 = 3;
    if reason == DLL_THREAD_DETACH {
        elymalloc_core::thread_done();
    } else if reason == DLL_PROCESS_DETACH {
        mi_process_done();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::ptr;

    #[test]
    fn malloc_is_16_aligned() {
        unsafe {
            let p = malloc(1);
            assert!(!p.is_null());
            assert_eq!(p as usize % 16, 0);
            free(p);
        }
    }

    #[test]
    fn free_null() {
        unsafe {
            free(ptr::null_mut());
        }
    }

    #[test]
    fn calloc_zeros() {
        unsafe {
            let p = calloc(4, 16) as *mut u8;
            assert!(!p.is_null());
            for i in 0..64 {
                assert_eq!(*p.add(i), 0);
            }
            free(p as *mut c_void);
        }
    }

    #[test]
    fn usable_size_trailer() {
        unsafe {
            let p = malloc(24);
            assert!(!p.is_null());
            assert_eq!(malloc_usable_size(p), 24);
            free(p);
        }
    }

    #[test]
    fn guarded_errors_report_errno_and_handler() {
        use core::sync::atomic::{AtomicI32, Ordering};

        static LAST_ERR: AtomicI32 = AtomicI32::new(0);
        unsafe extern "C" fn on_err(err: i32, _arg: *mut c_void) {
            LAST_ERR.store(err, Ordering::SeqCst);
        }

        unsafe {
            mi_register_error(on_err as *mut c_void, ptr::null_mut());

            LAST_ERR.store(0, Ordering::SeqCst);
            assert!(mi_calloc(usize::MAX, usize::MAX).is_null());
            assert_eq!(LAST_ERR.load(Ordering::SeqCst), libc::ENOMEM);

            let live = mi_malloc(32);
            assert!(!live.is_null());
            LAST_ERR.store(0, Ordering::SeqCst);
            assert!(mi_reallocf(live, usize::MAX).is_null());
            assert_eq!(LAST_ERR.load(Ordering::SeqCst), libc::ENOMEM);

            LAST_ERR.store(0, Ordering::SeqCst);
            assert!(mi_malloc_aligned(16, 3).is_null());
            assert_eq!(LAST_ERR.load(Ordering::SeqCst), libc::EINVAL);

            let sentinel = 0x1234usize as *mut c_void;
            let mut out = sentinel;
            LAST_ERR.store(0, Ordering::SeqCst);
            assert_eq!(mi_posix_memalign(&mut out, 3, 16), libc::EINVAL);
            assert_eq!(out, sentinel);
            assert_eq!(LAST_ERR.load(Ordering::SeqCst), libc::EINVAL);

            LAST_ERR.store(0, Ordering::SeqCst);
            assert_eq!(mi_posix_memalign(&mut out, 16, usize::MAX), libc::ENOMEM);
            assert_eq!(out, sentinel);
            assert_eq!(LAST_ERR.load(Ordering::SeqCst), libc::ENOMEM);

            LAST_ERR.store(0, Ordering::SeqCst);
            assert!(mi_aligned_alloc(3, 16).is_null());
            assert_eq!(LAST_ERR.load(Ordering::SeqCst), libc::EINVAL);

            LAST_ERR.store(0, Ordering::SeqCst);
            assert!(mi_aligned_alloc(16, usize::MAX).is_null());
            assert_eq!(LAST_ERR.load(Ordering::SeqCst), libc::ENOMEM);

            mi_register_error(ptr::null_mut(), ptr::null_mut());
        }
    }

    #[test]
    fn version_exports_match_core_version() {
        let abi = elymalloc_abi_version();
        let mi_ver = unsafe { mi_version() };
        assert!(abi > 0);
        assert_eq!(mi_ver, abi);
        assert_eq!(abi, elymalloc_core::MI_MALLOC_VERSION);
    }
}
