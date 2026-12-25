//! Internal atomic primitive shim.
//!
//! Normally re-exports `core::sync::atomic` with zero overhead (`#![no_std]`).
//! When running exhaustive SMP concurrency verification (`RUSTFLAGS="--cfg loom"`),
//! routes tested concurrency primitives (`ArenaQuota`, `SpinLockCore`,
//! `Page::thread_free`) to `loom::sync::atomic` so Loom model-checks production
//! code directly without duplicating models.

#[cfg(not(any(kani, all(test, loom))))]
#[allow(unused_imports)]
pub(crate) use core::sync::atomic::{
    AtomicBool, AtomicPtr, AtomicU64, AtomicU8, AtomicUsize, Ordering,
};

#[cfg(all(test, loom))]
#[allow(unused_imports)]
pub(crate) use loom::sync::atomic::{
    AtomicBool, AtomicPtr, AtomicU64, AtomicU8, AtomicUsize, Ordering,
};

#[cfg(all(kani, not(all(test, loom))))]
pub(crate) use kani_atomics::{AtomicBool, AtomicPtr, AtomicU64, AtomicU8, AtomicUsize, Ordering};

#[cfg(all(kani, not(all(test, loom))))]
mod kani_atomics {
    pub(crate) use core::sync::atomic::Ordering;

    #[inline]
    const fn store_order(order: Ordering) -> Ordering {
        match order {
            Ordering::AcqRel | Ordering::Release => Ordering::Release,
            Ordering::SeqCst => Ordering::SeqCst,
            _ => Ordering::Relaxed,
        }
    }

    #[inline]
    const fn load_order(order: Ordering) -> Ordering {
        match order {
            Ordering::AcqRel | Ordering::Acquire => Ordering::Acquire,
            Ordering::SeqCst => Ordering::SeqCst,
            _ => Ordering::Relaxed,
        }
    }

    macro_rules! impl_kani_atomic_int {
        ($name:ident, $inner:ty, $prim:ty) => {
            pub struct $name {
                inner: $inner,
            }

            impl $name {
                #[inline]
                pub const fn new(v: $prim) -> Self {
                    Self {
                        inner: <$inner>::new(v),
                    }
                }

                #[inline]
                pub fn load(&self, order: Ordering) -> $prim {
                    self.inner.load(order)
                }

                #[inline]
                pub fn store(&self, val: $prim, order: Ordering) {
                    self.inner.store(val, order);
                }

                #[inline]
                #[allow(dead_code)]
                pub fn swap(&self, val: $prim, order: Ordering) -> $prim {
                    self.inner.swap(val, order)
                }

                #[inline]
                #[allow(dead_code)]
                pub fn fetch_add(&self, val: $prim, order: Ordering) -> $prim {
                    self.inner.fetch_add(val, order)
                }

                #[inline]
                #[allow(dead_code)]
                pub fn fetch_sub(&self, val: $prim, order: Ordering) -> $prim {
                    self.inner.fetch_sub(val, order)
                }

                #[inline]
                #[allow(dead_code)]
                pub fn fetch_max(&self, val: $prim, order: Ordering) -> $prim {
                    self.inner.fetch_max(val, order)
                }

                /// Exact sequential CAS for Kani (Kani treats all atomics sequentially
                /// without concurrency, and Kani 0.67.0's `atomic_cxchg` codegen has a
                /// bug that forces `ok = true` even when `*dst != current`). Using
                /// `load` + `store` avoids the buggy intrinsic and lets CBMC fold
                /// `prev == current` immediately without unrolling retry loops.
                #[inline]
                pub fn compare_exchange(
                    &self,
                    current: $prim,
                    new: $prim,
                    success: Ordering,
                    failure: Ordering,
                ) -> Result<$prim, $prim> {
                    let prev = self.inner.load(load_order(failure));
                    if prev == current {
                        self.inner.store(new, store_order(success));
                        Ok(prev)
                    } else {
                        Err(prev)
                    }
                }

                #[inline]
                #[allow(dead_code)]
                pub fn compare_exchange_weak(
                    &self,
                    current: $prim,
                    new: $prim,
                    success: Ordering,
                    failure: Ordering,
                ) -> Result<$prim, $prim> {
                    self.compare_exchange(current, new, success, failure)
                }
            }
        };
    }

    impl_kani_atomic_int!(AtomicU8, core::sync::atomic::AtomicU8, u8);
    impl_kani_atomic_int!(AtomicU64, core::sync::atomic::AtomicU64, u64);
    impl_kani_atomic_int!(AtomicUsize, core::sync::atomic::AtomicUsize, usize);

    pub struct AtomicBool {
        inner: core::sync::atomic::AtomicBool,
    }

    impl AtomicBool {
        #[inline]
        pub const fn new(v: bool) -> Self {
            Self {
                inner: core::sync::atomic::AtomicBool::new(v),
            }
        }

        #[inline]
        pub fn load(&self, order: Ordering) -> bool {
            self.inner.load(order)
        }

        #[inline]
        pub fn store(&self, val: bool, order: Ordering) {
            self.inner.store(val, order);
        }

        #[inline]
        #[allow(dead_code)]
        pub fn swap(&self, val: bool, order: Ordering) -> bool {
            self.inner.swap(val, order)
        }

        #[inline]
        pub fn compare_exchange(
            &self,
            current: bool,
            new: bool,
            success: Ordering,
            failure: Ordering,
        ) -> Result<bool, bool> {
            let prev = self.inner.load(load_order(failure));
            if prev == current {
                self.inner.store(new, store_order(success));
                Ok(prev)
            } else {
                Err(prev)
            }
        }

        #[inline]
        #[allow(dead_code)]
        pub fn compare_exchange_weak(
            &self,
            current: bool,
            new: bool,
            success: Ordering,
            failure: Ordering,
        ) -> Result<bool, bool> {
            self.compare_exchange(current, new, success, failure)
        }
    }

    pub struct AtomicPtr<T> {
        inner: core::sync::atomic::AtomicPtr<T>,
    }

    impl<T> AtomicPtr<T> {
        #[inline]
        pub const fn new(p: *mut T) -> Self {
            Self {
                inner: core::sync::atomic::AtomicPtr::new(p),
            }
        }

        #[inline]
        pub fn load(&self, order: Ordering) -> *mut T {
            self.inner.load(order)
        }

        #[inline]
        #[allow(dead_code)]
        pub fn store(&self, ptr: *mut T, order: Ordering) {
            self.inner.store(ptr, order);
        }

        #[inline]
        #[allow(dead_code)]
        pub fn swap(&self, ptr: *mut T, order: Ordering) -> *mut T {
            self.inner.swap(ptr, order)
        }

        #[inline]
        pub fn compare_exchange(
            &self,
            current: *mut T,
            new: *mut T,
            success: Ordering,
            failure: Ordering,
        ) -> Result<*mut T, *mut T> {
            let prev = self.inner.load(load_order(failure));
            if prev == current {
                self.inner.store(new, store_order(success));
                Ok(prev)
            } else {
                Err(prev)
            }
        }

        #[inline]
        #[allow(dead_code)]
        pub fn compare_exchange_weak(
            &self,
            current: *mut T,
            new: *mut T,
            success: Ordering,
            failure: Ordering,
        ) -> Result<*mut T, *mut T> {
            self.compare_exchange(current, new, success, failure)
        }
    }
}
