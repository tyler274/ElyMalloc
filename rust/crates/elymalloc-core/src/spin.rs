//! Spinlock that never allocates (meta-data, arenas, TLS key creation).
//!
//! Must not call malloc while held. After `fork`, [`SpinLock::force_unlock`]
//! in the child because the holder may not exist.

use core::sync::atomic::{AtomicBool, Ordering};

/// Internal abstraction allowing `SpinLockCore` to execute verbatim on
/// `core::sync::atomic::AtomicBool` in production and `loom::sync::atomic::AtomicBool`
/// under `--cfg loom` SMP model checking.
pub(crate) trait AtomicFlag {
    #[allow(dead_code)]
    fn swap_flag(&self, val: bool, order: Ordering) -> bool;
    fn compare_exchange_flag(
        &self,
        current: bool,
        new: bool,
        success: Ordering,
        failure: Ordering,
    ) -> Result<bool, bool>;
    #[allow(dead_code)]
    fn compare_exchange_weak_flag(
        &self,
        current: bool,
        new: bool,
        success: Ordering,
        failure: Ordering,
    ) -> Result<bool, bool>;
    fn store_flag(&self, val: bool, order: Ordering);
}

impl AtomicFlag for AtomicBool {
    #[inline]
    fn swap_flag(&self, val: bool, order: Ordering) -> bool {
        self.swap(val, order)
    }

    #[inline]
    fn compare_exchange_flag(
        &self,
        current: bool,
        new: bool,
        success: Ordering,
        failure: Ordering,
    ) -> Result<bool, bool> {
        self.compare_exchange(current, new, success, failure)
    }

    #[inline]
    fn compare_exchange_weak_flag(
        &self,
        current: bool,
        new: bool,
        success: Ordering,
        failure: Ordering,
    ) -> Result<bool, bool> {
        self.compare_exchange_weak(current, new, success, failure)
    }

    #[inline]
    fn store_flag(&self, val: bool, order: Ordering) {
        self.store(val, order);
    }
}

#[cfg(all(test, loom))]
impl AtomicFlag for loom::sync::atomic::AtomicBool {
    #[inline]
    fn swap_flag(&self, val: bool, order: Ordering) -> bool {
        self.swap(val, order)
    }

    #[inline]
    fn compare_exchange_flag(
        &self,
        current: bool,
        new: bool,
        success: Ordering,
        failure: Ordering,
    ) -> Result<bool, bool> {
        self.compare_exchange(current, new, success, failure)
    }

    #[inline]
    fn compare_exchange_weak_flag(
        &self,
        current: bool,
        new: bool,
        success: Ordering,
        failure: Ordering,
    ) -> Result<bool, bool> {
        self.compare_exchange(current, new, success, failure)
    }

    #[inline]
    fn store_flag(&self, val: bool, order: Ordering) {
        self.store(val, order);
    }
}

/// IRQ-safe non-allocating spinlock parameterized by its atomic flag.
pub struct SpinLockCore<F: AtomicFlag> {
    locked: F,
}

/// Production spinlock backed by `core::sync::atomic::AtomicBool`.
pub type SpinLock = SpinLockCore<AtomicBool>;

/// Loom-instrumented spinlock sharing the exact [`SpinLockCore`] implementation.
#[cfg(all(test, loom))]
pub(crate) type LoomSpinLock = SpinLockCore<loom::sync::atomic::AtomicBool>;

/// Nestable RAII guard that saves and disables local IRQs on kernel targets
/// and restores the previous interrupt state on drop. Zero-cost no-op on
/// non-kernel targets.
pub(crate) struct IrqGuard(usize);

impl IrqGuard {
    /// Save local interrupt flags and disable IRQs on the calling CPU.
    #[inline]
    pub(crate) fn new() -> Self {
        Self(crate::os::irq_save())
    }
}

impl Drop for IrqGuard {
    #[inline]
    fn drop(&mut self) {
        // SAFETY: `self.0` was captured by `crate::os::irq_save()` in
        // `IrqGuard::new` and is restored exactly once when this guard drops.
        unsafe { crate::os::irq_restore(self.0) };
    }
}

/// Guard; unlocks and restores local IRQ state on drop.
pub struct SpinGuard<'a, F: AtomicFlag = AtomicBool> {
    lock: &'a SpinLockCore<F>,
    _irq: IrqGuard,
}

impl SpinLockCore<AtomicBool> {
    /// Unlocked lock for `static` metadata.
    pub const fn new() -> Self {
        Self {
            locked: AtomicBool::new(false),
        }
    }
}

#[cfg(all(test, loom))]
impl SpinLockCore<loom::sync::atomic::AtomicBool> {
    /// Unlocked Loom-tracked lock for exhaustive SMP interleaving tests.
    pub fn new() -> Self {
        Self {
            locked: loom::sync::atomic::AtomicBool::new(false),
        }
    }
}

impl<F: AtomicFlag> SpinLockCore<F> {
    /// Spin until acquired without returning a guard (for `pthread_atfork` prepare).
    #[inline]
    pub fn lock_raw(&self) {
        #[cfg(kani)]
        {
            let was_locked = self.locked.swap_flag(true, Ordering::Acquire);
            assert!(!was_locked, "recursive spinlock acquisition under Kani");
            return;
        }
        #[cfg(all(not(kani), all(test, loom)))]
        {
            while self
                .locked
                .compare_exchange_flag(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_err()
            {
                loom::thread::yield_now();
            }
        }
        #[cfg(all(not(kani), not(all(test, loom))))]
        {
            let mut spins = 0u32;
            while self
                .locked
                .compare_exchange_weak_flag(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_err()
            {
                spins = spins.wrapping_add(1);
                if spins > 100 {
                    os_yield();
                } else {
                    core::hint::spin_loop();
                }
            }
        }
    }

    /// Save/disable local IRQs (on kernel platforms) and spin until acquired.
    /// Must not allocate while held.
    #[inline]
    pub fn lock(&self) -> SpinGuard<'_, F> {
        let _irq = IrqGuard::new();
        self.lock_raw();
        SpinGuard { lock: self, _irq }
    }

    /// Non-blocking IRQ-safe lock acquisition for deterministic hard-RT paths.
    ///
    /// Attempts a single atomic acquisition without spinning; restores local
    /// IRQ state immediately and returns `None` if already held.
    #[inline]
    pub fn try_lock(&self) -> Option<SpinGuard<'_, F>> {
        let _irq = IrqGuard::new();
        self.locked
            .compare_exchange_flag(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
            .then(|| SpinGuard { lock: self, _irq })
    }

    /// Reset after fork in the child, where the lock may have been held.
    ///
    /// # Safety
    /// Only the `pthread_atfork` child handler; no other thread may be in `lock`.
    pub unsafe fn force_unlock(&self) {
        self.locked.store_flag(false, Ordering::Release);
    }
}

impl<F: AtomicFlag> Drop for SpinGuard<'_, F> {
    fn drop(&mut self) {
        self.lock.locked.store_flag(false, Ordering::Release);
    }
}

#[cfg(all(not(kani), not(all(test, loom))))]
fn os_yield() {
    crate::os::yield_now();
}
