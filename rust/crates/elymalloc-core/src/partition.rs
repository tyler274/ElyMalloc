//! Multi-partition quota registry and deterministic batch teardown (`RT-M3b` / `RT-M5`).
//!
//! Pure-safe (`0` `unsafe`), `#![no_std]`, zero-allocation fixed-capacity
//! [`PartitionRegistry`] coordinating a hard global memory cap
//! (`global_max_bytes`) across up to `N` isolated partitions, each governed by
//! its own [`ArenaQuota`].
//!
//! Guarantees at every instant (including under concurrent multi-core races):
//! - `sum(partition[i].live_bytes) <= global.live_bytes <= global_max_bytes`
//! - `partition[i].live_bytes <= partition[i].max_bytes`
//! - O(1) bounded Health Monitor snapshots (`all_partition_stats`, `global_stats`)
//! - O(1) global accounting on single-partition or batch teardown (`restart_partition`, `restart_all`)

use crate::arena::{ArenaConfig, ArenaQuota, ArenaStats};
use crate::sync::{AtomicBool, AtomicU64, Ordering};

/// Default maximum number of partitions in [`PartitionRegistry`].
pub const DEFAULT_MAX_PARTITIONS: usize = 16;

/// Opaque handle identifying a registered partition slot in [`PartitionRegistry`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PartitionId(pub usize);

impl PartitionId {
    /// Zero-based slot index inside [`PartitionRegistry`].
    #[inline]
    pub const fn index(self) -> usize {
        self.0
    }
}

/// Per-partition telemetry snapshot for Moss-RT Health Monitor (`all_partition_stats`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PartitionStats {
    /// Partition slot identifier.
    pub id: PartitionId,
    /// `true` if this slot currently holds an active registered partition.
    pub active: bool,
    /// Monotonic lifecycle generation counter (incremented on register/restart/unregister).
    pub generation: u64,
    /// Active [`ArenaConfig`] (`max_bytes`, `no_grow`) for this partition.
    pub config: ArenaConfig,
    /// Atomic quota & telemetry counters (`live_bytes`, `peak_bytes`, `alloc_count`, `quota_rejections`).
    pub stats: ArenaStats,
}

impl PartitionStats {
    #[inline]
    const fn empty(idx: usize) -> Self {
        Self {
            id: PartitionId(idx),
            active: false,
            generation: 0,
            config: ArenaConfig::unlimited(),
            stats: ArenaStats {
                live_bytes: 0,
                peak_bytes: 0,
                alloc_count: 0,
                quota_rejections: 0,
            },
        }
    }
}

/// Bounded O(1) Health Monitor telemetry snapshot across all `N` slots in a
/// [`PartitionRegistry`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegistrySnapshot<const N: usize> {
    /// Configured hard global byte cap across all partitions.
    pub global_max_bytes: usize,
    /// Global aggregated quota and telemetry counters.
    pub global: ArenaStats,
    /// Number of currently active partitions.
    pub active_partitions: usize,
    /// Fixed-size array of per-slot telemetry snapshots (`0..N`).
    pub partitions: [PartitionStats; N],
}

struct PartitionSlot {
    active: AtomicBool,
    generation: AtomicU64,
    quota: ArenaQuota,
}

impl PartitionSlot {
    #[cfg(not(all(test, loom)))]
    #[inline]
    const fn empty() -> Self {
        Self {
            active: AtomicBool::new(false),
            generation: AtomicU64::new(0),
            quota: ArenaQuota::new(ArenaConfig::unlimited()),
        }
    }

    #[cfg(all(test, loom))]
    #[inline]
    fn empty() -> Self {
        Self {
            active: AtomicBool::new(false),
            generation: AtomicU64::new(0),
            quota: ArenaQuota::new(ArenaConfig::unlimited()),
        }
    }
}

/// Fixed-capacity `#![no_std]` multi-partition quota registry with a hard
/// global memory cap and O(1) Health Monitor telemetry (`RT-M3b` / `RT-M5`).
///
/// Uses a two-phase atomic reservation protocol (global budget reserved first,
/// per-partition quota charged second) so `sum(partition.live_bytes)` can
/// never exceed `global_max_bytes` even transiently under concurrent threads.
pub struct PartitionRegistry<const N: usize = DEFAULT_MAX_PARTITIONS> {
    global: ArenaQuota,
    slots: [PartitionSlot; N],
}

impl<const N: usize> PartitionRegistry<N> {
    /// Create a new empty registry enforcing `global_max_bytes` across up to
    /// `N` partitions.
    #[cfg(not(all(test, loom)))]
    #[inline]
    pub const fn new(global_max_bytes: usize) -> Self {
        Self {
            global: ArenaQuota::new(ArenaConfig::partition(global_max_bytes)),
            slots: [const { PartitionSlot::empty() }; N],
        }
    }

    /// Create a new Loom-instrumented registry enforcing `global_max_bytes`.
    #[cfg(all(test, loom))]
    #[inline]
    pub fn new(global_max_bytes: usize) -> Self {
        Self {
            global: ArenaQuota::new(ArenaConfig::partition(global_max_bytes)),
            slots: core::array::from_fn(|_| PartitionSlot::empty()),
        }
    }

    /// Maximum number of partitions this registry can hold (`N`).
    #[inline]
    pub const fn capacity(&self) -> usize {
        N
    }

    /// Configured hard global byte cap across all partitions.
    #[inline]
    pub fn global_max_bytes(&self) -> usize {
        self.global.max_bytes()
    }

    /// O(1) global quota and telemetry snapshot.
    #[inline]
    pub fn global_stats(&self) -> ArenaStats {
        self.global.stats()
    }

    /// Register a new partition with `config`, returning its [`PartitionId`]
    /// or `None` if all `N` slots are occupied.
    pub fn register(&self, config: ArenaConfig) -> Option<PartitionId> {
        for (idx, slot) in self.slots.iter().enumerate() {
            if slot
                .active
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                let _ = slot.quota.reset_arena_stats();
                slot.quota.configure(config);
                slot.generation.fetch_add(1, Ordering::AcqRel);
                return Some(PartitionId(idx));
            }
        }
        None
    }

    /// Unregister partition `id`, reclaiming any remaining `live_bytes` back to
    /// the global budget in O(1).
    ///
    /// Returns the partition's pre-unregister [`ArenaStats`], or `None` if `id`
    /// was out of range or already inactive.
    pub fn unregister(&self, id: PartitionId) -> Option<ArenaStats> {
        let slot = self.slots.get(id.0)?;
        if !slot.active.swap(false, Ordering::AcqRel) {
            return None;
        }
        let prev = slot.quota.stats();
        let reclaimed = slot.quota.reset_live_bytes();
        self.global.release(reclaimed);
        slot.generation.fetch_add(1, Ordering::AcqRel);
        Some(prev)
    }

    /// Atomically charge `bytes` against both the global budget and partition
    /// `id`'s individual [`ArenaQuota`].
    ///
    /// Returns `true` if both budgets permit `bytes`, or `false` (leaving both
    /// `live_bytes` counters unchanged) if `id` is inactive/invalid or either
    /// quota would be exceeded.
    #[inline]
    pub fn try_charge(&self, id: PartitionId, bytes: usize) -> bool {
        let Some(slot) = self.slots.get(id.0) else {
            return false;
        };
        if !slot.active.load(Ordering::Acquire) {
            return false;
        }
        if !self.global.try_charge(bytes) {
            return false;
        }
        if !slot.active.load(Ordering::Acquire) {
            self.global.rollback_charge(bytes, false);
            return false;
        }
        if !slot.quota.try_charge(bytes) {
            self.global.rollback_charge(bytes, false);
            return false;
        }
        true
    }

    /// Credit back `bytes` freed from partition `id` to both the partition's
    /// [`ArenaQuota`] and the global budget.
    ///
    /// Uses `release_checked` so concurrent `release` + `restart_partition`
    /// never double-credits the global budget.
    #[inline]
    pub fn release(&self, id: PartitionId, bytes: usize) {
        if bytes == 0 {
            return;
        }
        let Some(slot) = self.slots.get(id.0) else {
            return;
        };
        let actual = slot.quota.release_checked(bytes);
        if actual > 0 {
            self.global.release(actual);
        }
    }

    /// Roll back a previously charged allocation on partition `id` that failed
    /// downstream (e.g. `no_grow` slab exhaustion).
    #[inline]
    pub fn rollback_charge(&self, id: PartitionId, bytes: usize, count_rejection: bool) {
        let Some(slot) = self.slots.get(id.0) else {
            return;
        };
        let actual = slot.quota.release_checked(bytes);
        if count_rejection {
            slot.quota.record_rejection();
        }
        if actual > 0 {
            self.global.rollback_charge(actual, false);
        }
    }

    /// Access the underlying [`ArenaQuota`] of an active partition slot.
    #[inline]
    pub fn partition_quota(&self, id: PartitionId) -> Option<&ArenaQuota> {
        let slot = self.slots.get(id.0)?;
        if !slot.active.load(Ordering::Acquire) {
            return None;
        }
        Some(&slot.quota)
    }

    /// O(1) warm or cold restart of a single partition's quota accounting
    /// (`RT-M6.4`).
    ///
    /// Zeroes the partition's `live_bytes`, credits the reclaimed bytes back to
    /// the global budget in O(1), increments its generation counter, and
    /// optionally clears cumulative telemetry (`reset_telemetry == true`).
    pub fn restart_partition(&self, id: PartitionId, reset_telemetry: bool) -> Option<ArenaStats> {
        let slot = self.slots.get(id.0)?;
        if !slot.active.load(Ordering::Acquire) {
            return None;
        }
        let before = slot.quota.stats();
        let reclaimed = slot.quota.reset_live_bytes();
        self.global.release(reclaimed);
        slot.generation.fetch_add(1, Ordering::AcqRel);
        if reset_telemetry {
            let _ = slot.quota.reset_arena_stats();
        }
        Some(before)
    }

    /// Deterministic batch partition teardown/restart across all active slots
    /// (`RT-M5` / `RT-M6.4`).
    ///
    /// Zeroes every active partition's `live_bytes`, increments each active
    /// generation counter, and credits the total reclaimed bytes back to the
    /// global budget in a single O(1) atomic operation. When
    /// `reset_telemetry` is `true`, cumulative counters on all active
    /// partitions and the global tracker are also zeroed.
    ///
    /// Returns the total `live_bytes` reclaimed across all partitions.
    pub fn restart_all(&self, reset_telemetry: bool) -> usize {
        let mut total_reclaimed = 0usize;
        for slot in &self.slots {
            if slot.active.load(Ordering::Acquire) {
                let reclaimed = slot.quota.reset_live_bytes();
                total_reclaimed = total_reclaimed.saturating_add(reclaimed);
                slot.generation.fetch_add(1, Ordering::AcqRel);
                if reset_telemetry {
                    let _ = slot.quota.reset_arena_stats();
                }
            }
        }
        if total_reclaimed > 0 {
            self.global.release(total_reclaimed);
        }
        if reset_telemetry {
            let _ = self.global.reset_arena_stats();
        }
        total_reclaimed
    }

    /// Number of currently active partitions.
    pub fn active_count(&self) -> usize {
        self.slots
            .iter()
            .filter(|slot| slot.active.load(Ordering::Acquire))
            .count()
    }

    /// O(1) telemetry snapshot for a single partition slot.
    #[inline]
    pub fn partition_stats(&self, id: PartitionId) -> Option<PartitionStats> {
        let slot = self.slots.get(id.0)?;
        let active = slot.active.load(Ordering::Acquire);
        if !active {
            return None;
        }
        Some(PartitionStats {
            id,
            active,
            generation: slot.generation.load(Ordering::Acquire),
            config: slot.quota.config(),
            stats: slot.quota.stats(),
        })
    }

    /// O(1) bounded Health Monitor telemetry snapshot across all `N` slots and
    /// the global budget (`RT-M3b`).
    pub fn all_partition_stats(&self) -> RegistrySnapshot<N> {
        let mut partitions = [PartitionStats::empty(0); N];
        let mut active_partitions = 0usize;
        for (idx, (slot, out)) in self.slots.iter().zip(partitions.iter_mut()).enumerate() {
            let active = slot.active.load(Ordering::Acquire);
            if active {
                active_partitions += 1;
            }
            *out = PartitionStats {
                id: PartitionId(idx),
                active,
                generation: slot.generation.load(Ordering::Acquire),
                config: slot.quota.config(),
                stats: slot.quota.stats(),
            };
        }
        RegistrySnapshot {
            global_max_bytes: self.global.max_bytes(),
            global: self.global.stats(),
            active_partitions,
            partitions,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partition_registry_global_cap_and_restart_all() {
        let reg = PartitionRegistry::<4>::new(512);
        let p0 = reg.register(ArenaConfig::hard_rt(320)).expect("slot 0");
        let p1 = reg.register(ArenaConfig::hard_rt(320)).expect("slot 1");

        assert!(reg.try_charge(p0, 256));
        assert!(reg.try_charge(p1, 256));
        // Global cap (512) reached even though p0 & p1 individually have 64 bytes left.
        assert!(!reg.try_charge(p0, 64));
        assert!(!reg.try_charge(p1, 64));

        let snap = reg.all_partition_stats();
        assert_eq!(snap.active_partitions, 2);
        assert_eq!(snap.global_max_bytes, 512);
        assert_eq!(snap.global.live_bytes, 512);
        assert_eq!(snap.partitions[p0.index()].stats.live_bytes, 256);
        assert_eq!(snap.partitions[p1.index()].stats.live_bytes, 256);

        // Warm restart_all reclaims all 512 bytes in O(1) while preserving peak/alloc_count.
        let reclaimed = reg.restart_all(false);
        assert_eq!(reclaimed, 512);
        let snap2 = reg.all_partition_stats();
        assert_eq!(snap2.global.live_bytes, 0);
        assert_eq!(snap2.global.peak_bytes, 512);
        assert_eq!(snap2.partitions[p0.index()].stats.live_bytes, 0);
        assert_eq!(snap2.partitions[p0.index()].stats.peak_bytes, 256);

        // Cold restart_all clears cumulative telemetry too.
        assert!(reg.try_charge(p0, 128));
        assert_eq!(reg.restart_all(true), 128);
        let snap3 = reg.all_partition_stats();
        assert_eq!(snap3.global.live_bytes, 0);
        assert_eq!(snap3.global.peak_bytes, 0);
        assert_eq!(snap3.global.alloc_count, 0);
    }
}
