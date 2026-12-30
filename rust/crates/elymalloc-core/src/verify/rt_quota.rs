//! Bounded Kani proofs and matching host unit tests for INTEGRITY-style
//! partitioned `ArenaQuota`, `ArenaConfig`, `ArenaStats`, spatial isolation,
//! and deterministic O(1) pre-warmed slab allocation (P-TYL-17 / RT-M3).

use crate::arena::{ArenaConfig, ArenaQuota};
use crate::bin;
use crate::page;
use crate::partition::PartitionRegistry;
use crate::PADDING_SIZE;

/// Bounded model of a pre-warmed hard-RT slab partition governed by
/// [`ArenaQuota`] (`no_grow = true`).
///
/// Mirrors `ArenaAlloc::prewarm_slabs` + `try_alloc_deterministic` +
/// `deallocate_deterministic`: once pre-warmed with `capacity` resident slots
/// of `block_size` bytes, runtime allocations NEVER call the OS/page-frame
/// backend (`backend_alloc_calls == 0`) and NEVER exceed `quota.max_bytes()`.
struct DeterministicSlabModel {
    quota: ArenaQuota,
    block_size: usize,
    capacity: u16,
    free_slots: u16,
    backend_alloc_calls: u32,
}

impl DeterministicSlabModel {
    fn new(max_bytes: usize, block_size: usize, capacity: u16) -> Self {
        Self {
            quota: ArenaQuota::new(ArenaConfig::hard_rt(max_bytes)),
            block_size,
            capacity,
            free_slots: capacity,
            backend_alloc_calls: 0,
        }
    }

    fn try_alloc_deterministic(&mut self) -> bool {
        if !self.quota.try_charge(self.block_size) {
            return false;
        }
        if self.free_slots == 0 {
            // Hard-RT `no_grow`: NEVER invoke OS/page-frame backend.
            self.quota.rollback_charge(self.block_size, true);
            return false;
        }
        self.free_slots -= 1;
        true
    }

    fn free_deterministic(&mut self) -> bool {
        if self.free_slots >= self.capacity {
            return false;
        }
        self.free_slots += 1;
        self.quota.release(self.block_size);
        true
    }

    fn inv(&self) -> bool {
        let st = self.quota.stats();
        let max = self.quota.max_bytes();
        let live_slots = (self.capacity - self.free_slots) as usize;
        self.quota.is_no_grow()
            && self.backend_alloc_calls == 0
            && self.free_slots <= self.capacity
            && st.live_bytes <= max
            && st.peak_bytes <= max
            && st.peak_bytes >= st.live_bytes
            && st.live_bytes == live_slots * self.block_size
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arena_quota_strict_non_exceedance_and_overflow_fixed() {
        let q = ArenaQuota::new(ArenaConfig::partition(256));
        assert!(q.try_charge(128));
        assert!(q.try_charge(128));
        assert!(!q.try_charge(1));
        assert!(!q.try_charge(usize::MAX));
        let st = q.stats();
        assert_eq!(st.live_bytes, 256);
        assert_eq!(st.peak_bytes, 256);
        assert_eq!(st.alloc_count, 2);
        assert_eq!(st.quota_rejections, 2);

        q.release(128);
        assert!(q.try_charge(64));
        let st2 = q.stats();
        assert_eq!(st2.live_bytes, 192);
        assert_eq!(st2.peak_bytes, 256);
        assert_eq!(st2.alloc_count, 3);
        assert_eq!(st2.quota_rejections, 2);
    }

    #[test]
    fn arena_quota_spatial_isolation_between_peers_fixed() {
        let a = ArenaQuota::new(ArenaConfig::partition(128));
        let b = ArenaQuota::new(ArenaConfig::partition(512));

        assert!(a.try_charge(128));
        assert!(!a.try_charge(64));
        assert!(!a.try_charge(usize::MAX));

        // Peer B is completely unaffected by A's exhaustion or overflow attempts.
        assert_eq!(b.stats().live_bytes, 0);
        assert_eq!(b.stats().quota_rejections, 0);
        assert!(b.try_charge(256));
        assert!(b.try_charge(256));
        assert_eq!(b.stats().live_bytes, 512);
        assert_eq!(b.stats().peak_bytes, 512);
        assert_eq!(a.stats().live_bytes, 128);
        assert_eq!(a.stats().quota_rejections, 2);
    }

    #[test]
    fn deterministic_slab_zero_backend_calls_and_o1_bounds_fixed() {
        let mut m = DeterministicSlabModel::new(192, 64, 4);
        assert!(m.inv());
        assert!(m.try_alloc_deterministic());
        assert!(m.try_alloc_deterministic());
        assert!(m.try_alloc_deterministic());
        // 4th block hits 192-byte quota even though 1 slot remains free.
        assert!(!m.try_alloc_deterministic());
        assert!(m.inv());
        assert_eq!(m.backend_alloc_calls, 0);
        assert_eq!(m.quota.stats().quota_rejections, 1);

        assert!(m.free_deterministic());
        assert!(m.try_alloc_deterministic());
        assert!(m.inv());

        // Slab exhaustion with ample quota also fails closed with 0 backend calls.
        let mut m2 = DeterministicSlabModel::new(4096, 64, 2);
        assert!(m2.try_alloc_deterministic());
        assert!(m2.try_alloc_deterministic());
        assert!(!m2.try_alloc_deterministic());
        assert!(m2.inv());
        assert_eq!(m2.backend_alloc_calls, 0);
        assert_eq!(m2.quota.stats().alloc_count, 2);
        assert_eq!(m2.quota.stats().quota_rejections, 1);
    }

    #[test]
    fn quota_charged_size_covers_request_and_padding_fixed() {
        for req in [1usize, 7, 16, 24, 64, 128, 1024, 4096, 65536] {
            let need = page::padded_need(req);
            let b = bin::bin_for_size(need);
            assert!(b < crate::BIN_HUGE);
            assert!(need >= req + PADDING_SIZE);
        }
    }

    #[test]
    fn partition_restart_and_checkpoint_rollback_zero_leak_fixed() {
        let q = ArenaQuota::new(ArenaConfig::hard_rt(512));
        assert!(q.try_charge(128));
        let cp = q.stats().live_bytes;
        assert!(q.try_charge(256));
        assert!(!q.try_charge(256));

        // Checkpoint rollback reclaims only post-checkpoint delta.
        assert_eq!(q.rollback_to_checkpoint(cp), 256);
        assert_eq!(q.stats().live_bytes, 128);
        // Adversarial checkpoint > live_bytes never increases live_bytes.
        assert_eq!(q.rollback_to_checkpoint(usize::MAX), 0);
        assert_eq!(q.stats().live_bytes, 128);

        // Warm restart zeroes live_bytes while preserving audit counters.
        assert_eq!(q.reset_live_bytes(), 128);
        let warm = q.stats();
        assert_eq!(warm.live_bytes, 0);
        assert_eq!(warm.peak_bytes, 384);
        assert_eq!(warm.alloc_count, 2);
        assert_eq!(warm.quota_rejections, 1);

        // Full budget is immediately reusable.
        assert!(q.try_charge(512));

        // Cold restart zeroes all counters and returns prior snapshot.
        let before = q.reset_arena_stats();
        assert_eq!(before.live_bytes, 512);
        assert_eq!(before.peak_bytes, 512);
        assert_eq!(q.stats(), crate::arena::ArenaStats::default());
        assert!(q.try_charge(512));
    }

    #[test]
    fn partition_registry_global_budget_and_isolation_fixed() {
        let reg = PartitionRegistry::<3>::new(512);
        let p0 = reg.register(ArenaConfig::hard_rt(384)).unwrap();
        let p1 = reg.register(ArenaConfig::hard_rt(384)).unwrap();
        let p2 = reg.register(ArenaConfig::partition(256)).unwrap();

        assert!(reg.try_charge(p0, 256));
        assert!(reg.try_charge(p1, 192));
        // 256 + 192 = 448 <= 512; charging 128 on p2 would exceed 512 global cap.
        assert!(!reg.try_charge(p2, 128));
        assert!(reg.try_charge(p2, 64));

        let snap = reg.all_partition_stats();
        let sum = snap.partitions[0].stats.live_bytes
            + snap.partitions[1].stats.live_bytes
            + snap.partitions[2].stats.live_bytes;
        assert_eq!(sum, snap.global.live_bytes);
        assert_eq!(sum, 512);

        // Restarting p0 reclaims only p0's 256B; p1 and p2 remain isolated.
        let prev0 = reg.restart_partition(p0, false).unwrap();
        assert_eq!(prev0.live_bytes, 256);
        let snap2 = reg.all_partition_stats();
        assert_eq!(snap2.partitions[0].stats.live_bytes, 0);
        assert_eq!(snap2.partitions[1].stats.live_bytes, 192);
        assert_eq!(snap2.partitions[2].stats.live_bytes, 64);
        assert_eq!(snap2.global.live_bytes, 256);
    }

    #[test]
    fn partition_registry_restart_all_o1_accounting_fixed() {
        let reg = PartitionRegistry::<3>::new(1024);
        let p0 = reg.register(ArenaConfig::hard_rt(512)).unwrap();
        let p1 = reg.register(ArenaConfig::hard_rt(512)).unwrap();

        assert!(reg.try_charge(p0, 300));
        assert!(reg.try_charge(p1, 400));
        assert_eq!(reg.global_stats().live_bytes, 700);

        let reclaimed = reg.restart_all(false);
        assert_eq!(reclaimed, 700);
        let snap = reg.all_partition_stats();
        assert_eq!(snap.global.live_bytes, 0);
        assert_eq!(snap.global.peak_bytes, 700);
        assert_eq!(snap.partitions[0].stats.live_bytes, 0);
        assert_eq!(snap.partitions[1].stats.live_bytes, 0);

        // Cold restart clears telemetry and leaves full 1024B available.
        assert!(reg.try_charge(p0, 512));
        assert!(reg.try_charge(p1, 512));
        assert_eq!(reg.restart_all(true), 1024);
        let snap_cold = reg.all_partition_stats();
        assert_eq!(snap_cold.global.live_bytes, 0);
        assert_eq!(snap_cold.global.peak_bytes, 0);
        assert_eq!(snap_cold.global.alloc_count, 0);
    }

    #[test]
    fn partition_registry_generation_gating_and_rollback_symmetry_fixed() {
        let reg = PartitionRegistry::<1>::new(512);
        let p0_gen1 = reg.register(ArenaConfig::hard_rt(256)).unwrap();
        assert!(reg.try_charge(p0_gen1, 0));
        reg.rollback_charge(p0_gen1, 0, true);
        assert_eq!(reg.partition_stats(p0_gen1).unwrap().stats.alloc_count, 0);
        assert_eq!(reg.global_stats().alloc_count, 0);
        assert!(reg.try_charge(p0_gen1, 64));
        reg.rollback_charge(p0_gen1, 64, true);
        assert_eq!(reg.partition_stats(p0_gen1).unwrap().stats.alloc_count, 0);
        assert_eq!(reg.global_stats().alloc_count, 0);

        assert!(reg.unregister(p0_gen1).is_some());
        let p0_gen2 = reg.register(ArenaConfig::hard_rt(256)).unwrap();
        assert_eq!(p0_gen2.index(), p0_gen1.index());
        assert_ne!(p0_gen2.generation(), p0_gen1.generation());

        assert!(reg.try_charge(p0_gen2, 128));
        assert!(!reg.try_charge(p0_gen1, 64));
        reg.release(p0_gen1, 64);
        assert!(reg.restart_partition(p0_gen1, false).is_none());
        assert!(reg.unregister(p0_gen1).is_none());

        assert_eq!(reg.partition_stats(p0_gen2).unwrap().stats.live_bytes, 128);
        assert_eq!(reg.global_stats().live_bytes, 128);
    }

    #[test]
    fn secure_codec_roundtrip_and_padding_bounds_fixed() {
        let k1 = 0x1357_9BDF_2468_ACE1u64 as usize;
        let k2 = 0xCAFE_BABE_DEAD_BEEFu64 as usize;
        let addr = 0x0000_7FFF_1234_5670usize;
        let enc = crate::secure::encode_addr(k1, k2, addr);
        assert_eq!(crate::secure::decode_addr(k1, k2, enc), addr);
        let c = crate::secure::block_canary(k1, k2, addr);
        assert_ne!(c, crate::secure::CANARY_FREED);
        assert_eq!(c & 0x1FF, 0);

        let (user, delta) = crate::secure::padding_delta(64, 40).unwrap();
        assert_eq!((user, delta), (40, 16));
        let (d, bsize) = crate::secure::decode_padding_fields(64, c, c, delta as u32).unwrap();
        assert_eq!(crate::secure::usable_size_from_delta(d, bsize, 0), 40);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(8)]
    fn rt_arena_quota_strict_non_exceedance() {
        let max_bytes: usize = kani::any();
        let q = ArenaQuota::new(ArenaConfig::partition(max_bytes));
        let mut expected_live = 0usize;
        let mut expected_peak = 0usize;
        let mut expected_allocs = 0u64;
        let mut expected_rejs = 0u64;

        let mut step = 0u8;
        while step < 5 {
            let is_charge: bool = kani::any();
            let bytes: usize = kani::any();
            if is_charge {
                let ok = q.try_charge(bytes);
                match expected_live.checked_add(bytes) {
                    Some(next) if next <= max_bytes => {
                        assert!(ok);
                        expected_live = next;
                        if next > expected_peak {
                            expected_peak = next;
                        }
                        expected_allocs += 1;
                    }
                    _ => {
                        assert!(!ok);
                        expected_rejs += 1;
                    }
                }
            } else {
                q.release(bytes);
                expected_live = expected_live.saturating_sub(bytes);
            }
            let st = q.stats();
            assert_eq!(st.live_bytes, expected_live);
            assert_eq!(st.peak_bytes, expected_peak);
            assert_eq!(st.alloc_count, expected_allocs);
            assert_eq!(st.quota_rejections, expected_rejs);
            assert!(st.live_bytes <= max_bytes);
            assert!(st.peak_bytes <= max_bytes);
            assert!(st.peak_bytes >= st.live_bytes);
            step += 1;
        }
    }

    #[kani::proof]
    #[kani::unwind(8)]
    fn rt_arena_quota_spatial_isolation_between_peers() {
        let max_a: usize = kani::any();
        let max_b: usize = 64 + (kani::any::<usize>() & ((1 << 20) - 1)).min(1_048_576 - 64);

        let peer_a = ArenaQuota::new(ArenaConfig::partition(max_a));
        let peer_b = ArenaQuota::new(ArenaConfig::partition(max_b));

        // Seed peer B with one valid allocation.
        assert!(peer_b.try_charge(64));
        let b_before = peer_b.stats();

        // Hammer peer A with arbitrary symbolic charges, overflows, and releases.
        let mut step = 0u8;
        while step < 4 {
            let bytes: usize = kani::any();
            if kani::any() {
                let _ = peer_a.try_charge(bytes);
            } else {
                peer_a.release(bytes);
            }
            assert!(peer_a.stats().live_bytes <= max_a);
            step += 1;
        }

        // Peer B's telemetry and remaining budget must be untouched.
        let b_after = peer_b.stats();
        assert_eq!(b_after.live_bytes, b_before.live_bytes);
        assert_eq!(b_after.peak_bytes, b_before.peak_bytes);
        assert_eq!(b_after.alloc_count, b_before.alloc_count);
        assert_eq!(b_after.quota_rejections, b_before.quota_rejections);

        let rem = max_b - 64;
        assert!(peer_b.try_charge(rem));
        assert_eq!(peer_b.stats().live_bytes, max_b);
        assert!(!peer_b.try_charge(1));
    }

    #[kani::proof]
    #[kani::unwind(10)]
    fn rt_deterministic_slab_zero_backend_calls_and_o1_bounds() {
        let cap: u16 = 1 + u16::from((kani::any::<u8>() & 7).min(5));
        let block_sel: u8 = kani::any();
        let block_size = match block_sel & 3 {
            0 => 16usize,
            1 => 64usize,
            2 => 256usize,
            _ => 1024usize,
        };
        let quota_slots: usize = usize::from((kani::any::<u8>() & 15).min(8));
        let max_bytes = quota_slots * block_size;

        let mut model = DeterministicSlabModel::new(max_bytes, block_size, cap);
        assert!(model.inv());

        let mut step = 0u8;
        while step < 6 {
            let do_alloc: bool = kani::any();
            if do_alloc {
                let live_before = model.quota.stats().live_bytes;
                let free_before = model.free_slots;
                let ok = model.try_alloc_deterministic();
                let should_succeed =
                    free_before > 0 && live_before.saturating_add(block_size) <= max_bytes;
                assert_eq!(ok, should_succeed);
            } else {
                let _ = model.free_deterministic();
            }
            assert!(model.inv());
            assert_eq!(model.backend_alloc_calls, 0);
            step += 1;
        }
    }

    #[kani::proof]
    fn rt_quota_charged_size_covers_request_and_padding() {
        let max_req = crate::LARGE_MAX_OBJ_SIZE - PADDING_SIZE;
        let req: usize =
            1 + (kani::any::<usize>() & (max_req.next_power_of_two() - 1)).min(max_req - 1);
        let need = page::padded_need(req);
        assert!(need >= req + PADDING_SIZE);
        let b = bin::bin_for_size(need);
        assert!(b < crate::BIN_HUGE);
    }

    #[kani::proof]
    #[kani::unwind(8)]
    fn rt_partition_restart_and_reset_arena_stats_zero_leak() {
        let max_bytes: usize = kani::any();
        let q = ArenaQuota::new(ArenaConfig::hard_rt(max_bytes));

        let mut step = 0u8;
        while step < 3 {
            let bytes: usize = kani::any();
            let _ = q.try_charge(bytes);
            step += 1;
        }
        let pre_cp = q.stats().live_bytes;
        let cp_target: usize = kani::any();
        let reclaimed = q.rollback_to_checkpoint(cp_target);
        let after_cp = q.stats().live_bytes;
        assert!(after_cp <= pre_cp);
        assert!(after_cp <= max_bytes);
        assert_eq!(after_cp + reclaimed, pre_cp);
        if cp_target <= pre_cp {
            assert!(after_cp <= cp_target);
        }

        // Warm restart: live_bytes resets to 0 without losing audit history,
        // and the full `max_bytes` budget is immediately available.
        let before_warm = q.stats();
        let warm_reclaimed = q.reset_live_bytes();
        assert_eq!(warm_reclaimed, before_warm.live_bytes);
        let warm = q.stats();
        assert_eq!(warm.live_bytes, 0);
        assert_eq!(warm.peak_bytes, before_warm.peak_bytes);
        assert_eq!(warm.alloc_count, before_warm.alloc_count);
        assert_eq!(warm.quota_rejections, before_warm.quota_rejections);
        assert!(q.try_charge(max_bytes));

        // Cold restart: all telemetry resets to 0 and full budget is reusable.
        let snap = q.reset_arena_stats();
        assert_eq!(snap.live_bytes, max_bytes);
        let cold = q.stats();
        assert_eq!(cold.live_bytes, 0);
        assert_eq!(cold.peak_bytes, 0);
        assert_eq!(cold.alloc_count, 0);
        assert_eq!(cold.quota_rejections, 0);
        assert!(q.try_charge(max_bytes));
        assert_eq!(q.stats().live_bytes, max_bytes);
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn rt_partition_registry_global_budget_and_isolation() {
        let global_max: usize = kani::any();
        let max_0: usize = kani::any();
        let max_1: usize = kani::any();
        let max_2: usize = kani::any();

        let reg = PartitionRegistry::<3>::new(global_max);
        let p0 = reg.register(ArenaConfig::hard_rt(max_0)).unwrap();
        let p1 = reg.register(ArenaConfig::hard_rt(max_1)).unwrap();
        let p2 = reg.register(ArenaConfig::partition(max_2)).unwrap();

        let mut step = 0u8;
        while step < 4 {
            let slot_sel: u8 = kani::any();
            let op_sel: u8 = kani::any();
            let bytes: usize = kani::any();
            let pid = match slot_sel % 3 {
                0 => p0,
                1 => p1,
                _ => p2,
            };
            match op_sel % 3 {
                0 => {
                    let _ = reg.try_charge(pid, bytes);
                }
                1 => reg.release(pid, bytes),
                _ => {
                    let _ = reg.restart_partition(pid, false);
                }
            }
            let snap = reg.all_partition_stats();
            let s0 = snap.partitions[0].stats.live_bytes;
            let s1 = snap.partitions[1].stats.live_bytes;
            let s2 = snap.partitions[2].stats.live_bytes;
            assert!(s0 <= max_0);
            assert!(s1 <= max_1);
            assert!(s2 <= max_2);
            assert_eq!(s0 + s1 + s2, snap.global.live_bytes);
            assert!(snap.global.live_bytes <= global_max);
            step += 1;
        }

        // Restarting p0 must not leak or alter p1/p2 live_bytes.
        let p1_before = reg.partition_stats(p1).unwrap().stats.live_bytes;
        let p2_before = reg.partition_stats(p2).unwrap().stats.live_bytes;
        let _ = reg.restart_partition(p0, false);
        assert_eq!(reg.partition_stats(p0).unwrap().stats.live_bytes, 0);
        assert_eq!(reg.partition_stats(p1).unwrap().stats.live_bytes, p1_before);
        assert_eq!(reg.partition_stats(p2).unwrap().stats.live_bytes, p2_before);
        assert_eq!(reg.global_stats().live_bytes, p1_before + p2_before);
    }

    #[kani::proof]
    #[kani::unwind(5)]
    fn rt_partition_registry_restart_all_o1_accounting() {
        let global_max: usize = kani::any();
        let max_0: usize = kani::any();
        let max_1: usize = kani::any();
        let b0: usize = kani::any();
        let b1: usize = kani::any();

        let reg = PartitionRegistry::<2>::new(global_max);
        let p0 = reg.register(ArenaConfig::hard_rt(max_0)).unwrap();
        let p1 = reg.register(ArenaConfig::hard_rt(max_1)).unwrap();

        let _ = reg.try_charge(p0, b0);
        let _ = reg.try_charge(p1, b1);

        let pre = reg.all_partition_stats();
        let expected_reclaimed = pre.global.live_bytes;
        assert_eq!(
            pre.partitions[0].stats.live_bytes + pre.partitions[1].stats.live_bytes,
            expected_reclaimed
        );

        let reclaimed = reg.restart_all(false);
        assert_eq!(reclaimed, expected_reclaimed);
        let warm = reg.all_partition_stats();
        assert_eq!(warm.global.live_bytes, 0);
        assert_eq!(warm.partitions[0].stats.live_bytes, 0);
        assert_eq!(warm.partitions[1].stats.live_bytes, 0);
        assert_eq!(warm.global.peak_bytes, pre.global.peak_bytes);

        let _ = reg.restart_all(true);
        let cold = reg.all_partition_stats();
        assert_eq!(cold.global.live_bytes, 0);
        assert_eq!(cold.global.peak_bytes, 0);
        assert_eq!(cold.global.alloc_count, 0);
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn rt_partition_registry_generation_gating_and_rollback_symmetry() {
        let global_max: usize = kani::any();
        let max_0: usize = kani::any();
        let charge_b: usize = kani::any();
        let stale_b: usize = kani::any();

        let reg = PartitionRegistry::<1>::new(global_max);
        let p0_gen1 = reg.register(ArenaConfig::hard_rt(max_0)).unwrap();

        if reg.try_charge(p0_gen1, charge_b) {
            reg.rollback_charge(p0_gen1, charge_b, true);
            assert_eq!(reg.partition_stats(p0_gen1).unwrap().stats.live_bytes, 0);
            assert_eq!(reg.partition_stats(p0_gen1).unwrap().stats.alloc_count, 0);
            assert_eq!(reg.global_stats().alloc_count, 0);
        }

        assert!(reg.unregister(p0_gen1).is_some());
        let p0_gen2 = reg.register(ArenaConfig::hard_rt(max_0)).unwrap();
        assert_eq!(p0_gen2.index(), p0_gen1.index());
        assert_ne!(p0_gen2.generation(), p0_gen1.generation());

        let gen2_ok = reg.try_charge(p0_gen2, charge_b);
        let gen2_before = reg.partition_stats(p0_gen2).unwrap().stats.live_bytes;

        // Stale gen1 handle must be rejected on every operation without touching gen2.
        assert!(!reg.try_charge(p0_gen1, stale_b));
        reg.release(p0_gen1, stale_b);
        assert!(reg.restart_partition(p0_gen1, false).is_none());
        assert!(reg.unregister(p0_gen1).is_none());

        let gen2_after = reg.partition_stats(p0_gen2).unwrap().stats.live_bytes;
        assert_eq!(gen2_after, gen2_before);
        assert_eq!(reg.global_stats().live_bytes, gen2_after);
        assert!(gen2_after <= global_max);
        assert!(gen2_after <= max_0);
        if gen2_ok {
            assert_eq!(gen2_after, charge_b);
        }
    }

    #[kani::proof]
    fn rt_secure_codec_roundtrip_and_padding_bounds() {
        let k1: usize = kani::any();
        let k2: usize = kani::any();
        let addr: usize = kani::any();
        let enc = crate::secure::encode_addr(k1, k2, addr);
        assert_eq!(crate::secure::decode_addr(k1, k2, enc), addr);

        let c = crate::secure::block_canary(k1, k2, addr);
        assert_eq!(c & 0x1FF, 0);
        assert_ne!(c, crate::secure::CANARY_FREED);

        let span = crate::LARGE_MAX_OBJ_SIZE - PADDING_SIZE;
        let block_size: usize =
            PADDING_SIZE + (kani::any::<usize>() & (span.next_power_of_two() - 1)).min(span);
        let user_size: usize = kani::any();
        let (user, delta) = crate::secure::padding_delta(block_size, user_size).unwrap();
        assert!(delta <= block_size - PADDING_SIZE);
        let (d, bsize) =
            crate::secure::decode_padding_fields(block_size, c, c, delta as u32).unwrap();
        assert_eq!(d, delta);
        assert_eq!(crate::secure::usable_size_from_delta(d, bsize, 0), user);
    }
}
