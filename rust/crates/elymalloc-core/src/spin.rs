//! Spinlock that never allocates (meta-data, arenas, TLS key creation).
//!
//! Must not call malloc while held. After `fork`, [`SpinLock::force_unlock`]
//! in the child because the holder may not exist.

use core::sync::atomic::{AtomicBool, Ordering};

pub struct SpinLock {
    locked: AtomicBool,
}

/// Guard; unlocks and restores local IRQ state on drop.
pub struct SpinGuard<'a> {
    lock: &'a SpinLock,
    irq_flags: usize,
}

impl SpinLock {
    /// Unlocked lock for `static` metadata.
    pub const fn new() -> Self {
        Self {
            locked: AtomicBool::new(false),
        }
    }

    /// Spin until acquired without returning a guard (for `pthread_atfork` prepare).
    #[inline]
    pub fn lock_raw(&self) {
        #[cfg(kani)]
        {
            let was_locked = self.locked.swap(true, Ordering::Acquire);
            assert!(!was_locked, "recursive spinlock acquisition under Kani");
            return;
        }
        #[cfg(not(kani))]
        {
            let mut spins = 0u32;
            while self
                .locked
                .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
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
    pub fn lock(&self) -> SpinGuard<'_> {
        let irq_flags = crate::os::irq_save();
        self.lock_raw();
        SpinGuard {
            lock: self,
            irq_flags,
        }
    }

    /// Non-blocking IRQ-safe lock acquisition for deterministic hard-RT paths.
    ///
    /// Attempts a single atomic acquisition without spinning; restores local
    /// IRQ state immediately and returns `None` if already held.
    #[inline]
    pub fn try_lock(&self) -> Option<SpinGuard<'_>> {
        let irq_flags = crate::os::irq_save();
        let acquired = self
            .locked
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_ok();
        if acquired {
            Some(SpinGuard {
                lock: self,
                irq_flags,
            })
        } else {
            unsafe {
                crate::os::irq_restore(irq_flags);
            }
            None
        }
    }

    /// Reset after fork in the child, where the lock may have been held.
    ///
    /// # Safety
    /// Only the `pthread_atfork` child handler; no other thread may be in `lock`.
    pub unsafe fn force_unlock(&self) {
        self.locked.store(false, Ordering::Release);
    }
}

impl Drop for SpinGuard<'_> {
    fn drop(&mut self) {
        self.lock.locked.store(false, Ordering::Release);
        unsafe {
            crate::os::irq_restore(self.irq_flags);
        }
    }
}

#[cfg(not(kani))]
fn os_yield() {
    crate::os::yield_now();
}
