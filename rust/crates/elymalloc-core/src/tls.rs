//! Thread-local heap via [`crate::os::TlsSlot`] (`pthread_key`, `TlsAlloc`,
//! Kani model table, or lock-free `SingleThreadTls` on wasm32/UEFI/bare-metal).
//!
//! Two slots: the thread's default theap (destructor abandons pages) and the
//! current default used by `malloc` (`mi_heap_set_default`). During key create
//! or first `heap::create`, [`IN_BOOTSTRAP`] / [`CREATE_OWNER`] mark this
//! thread so nested malloc uses the static bootstrap bump.

use crate::heap::{self, ThreadHeap};
use crate::os::{self, Platform, TlsSlot};
use crate::spin::SpinLock;
use core::ffi::c_void;
use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

/// True while creating the TLS key or a thread heap; [`alloc::malloc`](crate::alloc::malloc) uses the bump.
pub static IN_BOOTSTRAP: AtomicBool = AtomicBool::new(false);
/// Thread that is in bootstrap; other threads spin until [`crate::init`] finishes.
pub static BOOTSTRAP_TID: AtomicU32 = AtomicU32::new(0);
/// Thread holding [`crate::init`]'s lock (nested malloc must not take it).
pub static INIT_OWNER: AtomicU32 = AtomicU32::new(0);
/// Thread inside `heap::create` (0 = none). Recursive malloc on this tid uses
/// the bootstrap bump; other threads wait.
pub static CREATE_OWNER: AtomicU32 = AtomicU32::new(0);

static KEY: TlsSlot = TlsSlot::new();
static DEFAULT_KEY: TlsSlot = TlsSlot::new();
static DONE_KEY: TlsSlot = TlsSlot::new();
static KEY_LOCK: SpinLock = SpinLock::new();

#[inline]
pub fn in_recursive_setup() -> bool {
    let init_owner = INIT_OWNER.load(Ordering::Acquire);
    let in_boot = IN_BOOTSTRAP.load(Ordering::Acquire);
    let create_owner = CREATE_OWNER.load(Ordering::Acquire);
    if init_owner == 0 && !in_boot && create_owner == 0 {
        return false;
    }
    let me = os::thread_id();
    init_owner == me
        || (in_boot && BOOTSTRAP_TID.load(Ordering::Acquire) == me)
        || create_owner == me
}

fn begin_bootstrap() {
    let me = os::thread_id();
    BOOTSTRAP_TID.store(me, Ordering::Release);
    IN_BOOTSTRAP.store(true, Ordering::Release);
}

fn end_bootstrap() {
    IN_BOOTSTRAP.store(false, Ordering::Release);
    BOOTSTRAP_TID.store(0, Ordering::Release);
}

fn wait_while_creating() {
    let mut spins = 0u32;
    while CREATE_OWNER.load(Ordering::Acquire) != 0 {
        spins = spins.wrapping_add(1);
        if spins > 100 {
            os::yield_now();
        } else {
            core::hint::spin_loop();
        }
    }
}

unsafe extern "C" fn thread_dtor(ptr: *mut c_void) {
    let h = ptr.cast::<ThreadHeap>();
    if h.is_null() || h.addr() < 64 {
        return;
    }
    crate::stats::thread_sub();
    heap::abandon(h);
}

fn ensure_key() {
    if KEY.is_ready() {
        return;
    }
    let _g = KEY_LOCK.lock();
    if KEY.is_ready() {
        return;
    }
    begin_bootstrap();
    KEY.ensure(Some(thread_dtor));
    end_bootstrap();
}

fn ensure_default_key() {
    if DEFAULT_KEY.is_ready() {
        return;
    }
    let _g = KEY_LOCK.lock();
    if DEFAULT_KEY.is_ready() {
        return;
    }
    begin_bootstrap();
    DEFAULT_KEY.ensure(None);
    end_bootstrap();
}

fn ensure_done_key() {
    if DONE_KEY.is_ready() {
        return;
    }
    let _g = KEY_LOCK.lock();
    if DONE_KEY.is_ready() {
        return;
    }
    begin_bootstrap();
    DONE_KEY.ensure(None);
    end_bootstrap();
}

pub fn is_thread_done() -> bool {
    DONE_KEY.is_ready() && unsafe { DONE_KEY.get_non_null::<u8>().is_some() }
}

pub unsafe fn thread_heap() -> *mut ThreadHeap {
    let create_owner = CREATE_OWNER.load(Ordering::Acquire);
    let me = if create_owner != 0 {
        let id = os::thread_id();
        if create_owner == id {
            return ptr::null_mut();
        }
        id
    } else {
        0
    };
    if is_thread_done() {
        return ptr::null_mut();
    }
    ensure_key();
    if let Some(h) = KEY.get_non_null::<ThreadHeap>() {
        return h.as_ptr();
    }
    let me = if me != 0 { me } else { os::thread_id() };
    loop {
        if CREATE_OWNER.load(Ordering::Acquire) == me {
            return ptr::null_mut();
        }
        if let Some(h) = KEY.get_non_null::<ThreadHeap>() {
            return h.as_ptr();
        }
        match CREATE_OWNER.compare_exchange(0, me, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => break,
            Err(_) => wait_while_creating(),
        }
    }
    struct CreateGuard;
    impl Drop for CreateGuard {
        fn drop(&mut self) {
            CREATE_OWNER.store(0, Ordering::Release);
        }
    }
    let _g = CreateGuard;
    let h = heap::create();
    if !h.is_null() {
        KEY.set_non_null(NonNull::new(h));
        crate::stats::thread_add();
    }
    h
}

pub unsafe fn default_theap() -> *mut ThreadHeap {
    if DEFAULT_KEY.is_ready() {
        if let Some(t) = DEFAULT_KEY.get_non_null::<ThreadHeap>() {
            return t.as_ptr();
        }
    } else {
        ensure_default_key();
        if let Some(t) = DEFAULT_KEY.get_non_null::<ThreadHeap>() {
            return t.as_ptr();
        }
    }
    thread_heap()
}

pub unsafe fn set_default_theap(theap: *mut ThreadHeap) -> *mut ThreadHeap {
    let old = default_theap();
    ensure_default_key();
    DEFAULT_KEY.set_non_null(NonNull::new(theap));
    old
}

#[allow(dead_code)]
pub fn fork_lock() {
    KEY_LOCK.lock_raw();
}

#[allow(dead_code)]
pub unsafe fn fork_unlock_parent() {
    KEY_LOCK.force_unlock();
}

#[allow(dead_code)]
pub unsafe fn force_unlock() {
    KEY_LOCK.force_unlock();
    CREATE_OWNER.store(0, Ordering::Release);
    IN_BOOTSTRAP.store(false, Ordering::Release);
    BOOTSTRAP_TID.store(0, Ordering::Release);
}

pub unsafe fn thread_init() {
    if DONE_KEY.is_ready() {
        DONE_KEY.set_non_null::<u8>(None);
    }
    let _ = thread_heap();
}

pub unsafe fn thread_done() {
    ensure_done_key();
    DONE_KEY.set_non_null(Some(NonNull::<u8>::dangling()));
    if !KEY.is_ready() {
        return;
    }
    let h = KEY
        .get_non_null::<ThreadHeap>()
        .map(|n| n.as_ptr())
        .unwrap_or(ptr::null_mut());
    KEY.set_non_null::<ThreadHeap>(None);
    if DEFAULT_KEY.is_ready() {
        let d = DEFAULT_KEY
            .get_non_null::<ThreadHeap>()
            .map(|n| n.as_ptr())
            .unwrap_or(ptr::null_mut());
        if d == h {
            DEFAULT_KEY.set_non_null::<ThreadHeap>(None);
        }
    }
    if !h.is_null() {
        crate::stats::thread_sub();
        heap::abandon(h);
    }
}

pub fn register_atfork() {
    if !os::HostPlatform::HAS_FORK {
        return;
    }
    unsafe extern "C" fn atfork_prepare() {
        unsafe { crate::fork_prepare() };
    }
    unsafe extern "C" fn atfork_parent() {
        unsafe { crate::fork_parent() };
    }
    unsafe extern "C" fn atfork_child() {
        unsafe { crate::fork_child() };
    }
    os::register_atfork(atfork_prepare, atfork_parent, atfork_child);
}
