//! `#![no_std]` safe model of ElyMalloc's Allocation/Arena Acyclic Task Graph
//! (AAG/ATG) worst-case bounds and differential kernel-vs-userspace profiler.
//!
//! This crate preserves 100% of the `mimalloc` v3.7.2 C ABI by living outside
//! `elymalloc-core` and `elymalloc-c` with `#![forbid(unsafe_code)]`. It models:
//!
//! - Size-class binning worst-case internal fragmentation and `O(1)` op bounds.
//! - Arena/task-graph live-byte conservation and bounded remote-free queues.
//! - Cross-CCD `GF(2)` erasure/shard cut-rank symmetry and submodularity.
//! - Deterministic kernel-mode vs. userspace-mode differential profiles.

#![no_std]
#![forbid(unsafe_code)]

pub mod aag;

#[cfg(all(test, loom))]
mod loom_tests;

/// Word granule matching 64-bit `mimalloc` v3.7.2 small-object alignment.
pub const MIN_GRANULE_BYTES: usize = 8;

/// Maximum request size handled by the exact/geometric small-medium bin model.
pub const MAX_BINNED_REQUEST: usize = 512 * 1024;

/// Maximum fast-path operations per allocation or deallocation.
pub const MAX_FAST_PATH_OPS: u32 = 4;

/// Maximum slow-path operations (segment search + remote-free drain step).
pub const MAX_SLOW_PATH_OPS: u32 = 16;

/// Bounded capacity of a deferred remote-free queue per thread heap.
pub const MAX_REMOTE_QUEUE: usize = 64;

/// Result of mapping a requested allocation size into a size class.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BinClass {
    /// Zero-based size-class index.
    pub index: u8,
    /// Rounded usable block size in bytes.
    pub block_bytes: usize,
    /// Maximum spacing between adjacent bins at this tier.
    pub step_bytes: usize,
    /// Worst-case internal slack (`block_bytes - requested`).
    pub slack_bytes: usize,
    /// Step bound (`<= MAX_FAST_PATH_OPS` for fast-path bins).
    pub op_steps: u32,
}

/// Maps `requested` bytes into a deterministic `mimalloc`-style size class.
///
/// Exact word-spaced bins cover `1..=64` bytes; above 64 bytes, geometric
/// power-of-two sub-tiers divide each octave into 4 equal steps (yielding at
/// most 25% rounding step above the base of the octave, matching `mi_bin`).
/// Requests above [`MAX_BINNED_REQUEST`] return `None` (large OS allocation).
#[must_use]
pub const fn classify_size(requested: usize) -> Option<BinClass> {
    if requested > MAX_BINNED_REQUEST {
        return None;
    }
    if requested == 0 {
        return Some(BinClass {
            index: 0,
            block_bytes: MIN_GRANULE_BYTES,
            step_bytes: MIN_GRANULE_BYTES,
            slack_bytes: MIN_GRANULE_BYTES,
            op_steps: 2,
        });
    }
    if requested <= 64 {
        let words = requested.div_ceil(MIN_GRANULE_BYTES);
        let block_bytes = words * MIN_GRANULE_BYTES;
        return Some(BinClass {
            index: (words - 1) as u8,
            block_bytes,
            step_bytes: MIN_GRANULE_BYTES,
            slack_bytes: block_bytes - requested,
            op_steps: 2,
        });
    }

    // Determine floor(log2(requested - 1)) in integer arithmetic (no floats).
    let adjusted = requested - 1;
    let msb = (usize::BITS - 1) - adjusted.leading_zeros();
    let octave_base = 1usize << msb;
    let step_bytes = octave_base >> 2;
    let offset = adjusted - octave_base;
    let sub = offset / step_bytes;
    let block_bytes = octave_base + (sub + 1) * step_bytes;
    let index = (8 + (msb - 6) * 4 + sub as u32) as u8;
    let op_steps = if block_bytes <= 8 * 1024 { 3 } else { 4 };

    Some(BinClass {
        index,
        block_bytes,
        step_bytes,
        slack_bytes: block_bytes - requested,
        op_steps,
    })
}

/// Execution domain modeled by [`AtgArenaBudget`] and [`DifferentialProfile`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecDomain {
    /// Kernel allocator profile (tight remote queue, deterministic quarantine).
    Kernel,
    /// Userspace allocator profile (larger deferred batching, full fast path).
    Userspace,
}

/// Error returned when an arena operation would violate a hard budget bound.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BudgetError {
    /// Request exceeds [`MAX_BINNED_REQUEST`].
    OversizedRequest,
    /// Deferred remote-free queue is at capacity.
    RemoteQueueFull,
    /// Caller attempted to free more bytes than are live/pending.
    Underflow,
    /// Total allocated byte counter would overflow `usize`.
    Overflow,
}

/// Safe accounting state machine for an acyclic allocation task graph (ATG).
///
/// Tracks exact byte conservation:
/// `live_bytes + remote_pending_bytes + freed_bytes == total_allocated_bytes`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AtgArenaBudget {
    domain: ExecDomain,
    remote_cap: usize,
    live_bytes: usize,
    remote_pending_bytes: usize,
    remote_queue_len: usize,
    remote_high_water: usize,
    freed_bytes: usize,
    total_allocated_bytes: usize,
    total_slack_bytes: usize,
    peak_live_bytes: usize,
    ops_executed: u64,
    max_single_op_steps: u32,
}

impl AtgArenaBudget {
    /// Creates a new empty arena budget for `domain`.
    #[must_use]
    pub const fn new(domain: ExecDomain) -> Self {
        let remote_cap = match domain {
            ExecDomain::Kernel => 16,
            ExecDomain::Userspace => MAX_REMOTE_QUEUE,
        };
        Self {
            domain,
            remote_cap,
            live_bytes: 0,
            remote_pending_bytes: 0,
            remote_queue_len: 0,
            remote_high_water: 0,
            freed_bytes: 0,
            total_allocated_bytes: 0,
            total_slack_bytes: 0,
            peak_live_bytes: 0,
            ops_executed: 0,
            max_single_op_steps: 0,
        }
    }

    /// Returns the execution domain.
    #[must_use]
    pub const fn domain(&self) -> ExecDomain {
        self.domain
    }

    /// Returns the configured remote-free queue bound.
    #[must_use]
    pub const fn remote_cap(&self) -> usize {
        self.remote_cap
    }

    /// Returns currently live bytes (excluding remote-pending frees).
    #[must_use]
    pub const fn live_bytes(&self) -> usize {
        self.live_bytes
    }

    /// Returns bytes waiting in the deferred remote-free queue.
    #[must_use]
    pub const fn remote_pending_bytes(&self) -> usize {
        self.remote_pending_bytes
    }

    /// Returns total reclaimed bytes.
    #[must_use]
    pub const fn freed_bytes(&self) -> usize {
        self.freed_bytes
    }

    /// Returns cumulative allocated bytes.
    #[must_use]
    pub const fn total_allocated_bytes(&self) -> usize {
        self.total_allocated_bytes
    }

    /// Returns peak live bytes (including remote-pending bytes at the instant).
    #[must_use]
    pub const fn peak_live_bytes(&self) -> usize {
        self.peak_live_bytes
    }

    /// Returns the remote-free queue length.
    #[must_use]
    pub const fn remote_queue_len(&self) -> usize {
        self.remote_queue_len
    }

    /// Returns the high-water mark of the remote-free queue.
    #[must_use]
    pub const fn remote_high_water(&self) -> usize {
        self.remote_high_water
    }

    /// Returns total internal fragmentation slack bytes accrued.
    #[must_use]
    pub const fn total_slack_bytes(&self) -> usize {
        self.total_slack_bytes
    }

    /// Returns maximum step count observed for any single operation.
    #[must_use]
    pub const fn max_single_op_steps(&self) -> u32 {
        self.max_single_op_steps
    }

    /// Returns total modeled operation steps across the run.
    #[must_use]
    pub const fn ops_executed(&self) -> u64 {
        self.ops_executed
    }

    /// Checks the exact byte-conservation invariant.
    #[must_use]
    pub const fn is_conserved(&self) -> bool {
        match self.live_bytes.checked_add(self.remote_pending_bytes) {
            Some(active) => match active.checked_add(self.freed_bytes) {
                Some(sum) => sum == self.total_allocated_bytes,
                None => false,
            },
            None => false,
        }
    }

    fn record_steps(&mut self, steps: u32) {
        self.ops_executed = self.ops_executed.saturating_add(u64::from(steps));
        if steps > self.max_single_op_steps {
            self.max_single_op_steps = steps;
        }
    }

    /// Models a single allocation of `requested` bytes.
    pub fn alloc(&mut self, requested: usize) -> Result<BinClass, BudgetError> {
        let bin = classify_size(requested).ok_or(BudgetError::OversizedRequest)?;
        let new_live = self
            .live_bytes
            .checked_add(bin.block_bytes)
            .ok_or(BudgetError::Overflow)?;
        let new_total = self
            .total_allocated_bytes
            .checked_add(bin.block_bytes)
            .ok_or(BudgetError::Overflow)?;
        let new_active = new_live
            .checked_add(self.remote_pending_bytes)
            .ok_or(BudgetError::Overflow)?;
        let new_slack = self
            .total_slack_bytes
            .checked_add(bin.slack_bytes)
            .ok_or(BudgetError::Overflow)?;

        self.live_bytes = new_live;
        self.total_allocated_bytes = new_total;
        self.total_slack_bytes = new_slack;
        if new_active > self.peak_live_bytes {
            self.peak_live_bytes = new_active;
        }
        self.record_steps(bin.op_steps);
        Ok(bin)
    }

    /// Models a local same-thread deallocation of `block_bytes`.
    pub fn free_local(&mut self, block_bytes: usize) -> Result<(), BudgetError> {
        let new_live = self
            .live_bytes
            .checked_sub(block_bytes)
            .ok_or(BudgetError::Underflow)?;
        let new_freed = self
            .freed_bytes
            .checked_add(block_bytes)
            .ok_or(BudgetError::Overflow)?;
        self.live_bytes = new_live;
        self.freed_bytes = new_freed;
        self.record_steps(2);
        Ok(())
    }

    /// Models a cross-thread remote deallocation pushed onto the deferred queue.
    pub fn free_remote(&mut self, block_bytes: usize) -> Result<(), BudgetError> {
        if self.remote_queue_len >= self.remote_cap {
            return Err(BudgetError::RemoteQueueFull);
        }
        let new_live = self
            .live_bytes
            .checked_sub(block_bytes)
            .ok_or(BudgetError::Underflow)?;
        let new_pending = self
            .remote_pending_bytes
            .checked_add(block_bytes)
            .ok_or(BudgetError::Overflow)?;
        self.live_bytes = new_live;
        self.remote_pending_bytes = new_pending;
        self.remote_queue_len += 1;
        if self.remote_queue_len > self.remote_high_water {
            self.remote_high_water = self.remote_queue_len;
        }
        self.record_steps(4);
        Ok(())
    }

    /// Drains all deferred remote frees back into reclaimed memory.
    pub fn drain_remote(&mut self) -> Result<usize, BudgetError> {
        let drained = self.remote_pending_bytes;
        let new_freed = self
            .freed_bytes
            .checked_add(drained)
            .ok_or(BudgetError::Overflow)?;
        self.freed_bytes = new_freed;
        self.remote_pending_bytes = 0;
        let steps = if self.remote_queue_len == 0 {
            1
        } else {
            MAX_SLOW_PATH_OPS
        };
        self.remote_queue_len = 0;
        self.record_steps(steps);
        Ok(drained)
    }
}

/// Computes the exact MDS / cross-CCD `GF(2)` cut-rank formula for a partition
/// of size `a` within `n` CCDs and `k` data shards:
///
/// `rank(A) = min(|A|, n - |A|, k, n - k)`.
///
/// Returns `None` if `k > n` or `a > n`.
#[must_use]
pub const fn cross_ccd_cut_rank(a: usize, n: usize, k: usize) -> Option<usize> {
    if k > n || a > n {
        return None;
    }
    let comp_a = n - a;
    let parity = n - k;
    let min_side = if a < comp_a { a } else { comp_a };
    let min_code = if k < parity { k } else { parity };
    Some(if min_side < min_code {
        min_side
    } else {
        min_code
    })
}

/// Computes the rank of a small binary matrix over `GF(2)` (up to 8 rows,
/// each row encoded in the low `cols` bits of a `u8`).
#[must_use]
pub fn gf2_rank(rows: &[u8], cols: u8) -> usize {
    let mut basis = [0u8; 8];
    let mask = if cols >= 8 {
        u8::MAX
    } else {
        (1u8 << cols) - 1
    };
    let mut rank = 0usize;
    for &raw in rows {
        let mut v = raw & mask;
        let mut i = 0usize;
        while i < rank {
            let b = basis[i];
            let pivot = 7 - b.leading_zeros();
            if (v >> pivot) & 1 == 1 {
                v ^= b;
            }
            i += 1;
        }
        if v != 0 && rank < basis.len() {
            // Insert keeping basis sorted by descending leading bit.
            let v_msb = 7 - v.leading_zeros();
            let mut pos = rank;
            while pos > 0 && (7 - basis[pos - 1].leading_zeros()) < v_msb {
                basis[pos] = basis[pos - 1];
                pos -= 1;
            }
            basis[pos] = v;
            rank += 1;
        }
    }
    rank
}

/// Deterministic summary emitted by the differential profiling harness.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DifferentialProfile {
    /// Modeled execution domain.
    pub domain: ExecDomain,
    /// Total modeled allocation requests.
    pub alloc_count: usize,
    /// Total cumulative allocated bytes (rounded block sizes).
    pub total_allocated_bytes: usize,
    /// Peak active bytes (live + remote-pending).
    pub peak_live_bytes: usize,
    /// Internal fragmentation ratio in basis points (`slack * 10_000 / total`).
    pub fragmentation_bps: u32,
    /// Remote-free queue high-water mark.
    pub remote_high_water: usize,
    /// Configured remote-free queue bound.
    pub remote_cap: usize,
    /// Maximum steps taken by any single operation.
    pub max_single_op_steps: u32,
    /// Total modeled operation steps.
    pub ops_executed: u64,
    /// Cross-CCD cut-rank for the balanced `n=4, k=2` split.
    pub ccd_cut_rank_balanced: usize,
    /// Exact byte-conservation check at end of profile.
    pub conserved: bool,
}

/// Fixed deterministic workload shared by Kernel and Userspace differential runs.
pub const DIFFERENTIAL_WORKLOAD: [usize; 16] = [
    7, 17, 24, 33, 65, 96, 129, 192, 300, 384, 513, 1025, 2048, 4097, 8192, 16385,
];

/// Runs a deterministic workload against `domain` and returns its profile.
pub fn run_domain_profile(domain: ExecDomain) -> Result<DifferentialProfile, BudgetError> {
    let mut budget = AtgArenaBudget::new(domain);
    let mut blocks = [0usize; 16];
    let mut idx = 0usize;
    while idx < DIFFERENTIAL_WORKLOAD.len() {
        let bin = budget.alloc(DIFFERENTIAL_WORKLOAD[idx])?;
        blocks[idx] = bin.block_bytes;
        idx += 1;
    }

    // Even indices freed locally; odd indices freed remotely across threads/CCDs.
    let mut i = 0usize;
    while i < blocks.len() {
        if i.is_multiple_of(2) {
            budget.free_local(blocks[i])?;
        } else {
            budget.free_remote(blocks[i])?;
        }
        i += 1;
    }
    budget.drain_remote()?;

    let total = budget.total_allocated_bytes();
    let fragmentation_bps = if total == 0 {
        0
    } else {
        ((budget.total_slack_bytes() as u128 * 10_000) / total as u128) as u32
    };
    let ccd_cut_rank_balanced = cross_ccd_cut_rank(2, 4, 2).unwrap_or(0);

    Ok(DifferentialProfile {
        domain,
        alloc_count: DIFFERENTIAL_WORKLOAD.len(),
        total_allocated_bytes: total,
        peak_live_bytes: budget.peak_live_bytes(),
        fragmentation_bps,
        remote_high_water: budget.remote_high_water(),
        remote_cap: budget.remote_cap(),
        max_single_op_steps: budget.max_single_op_steps(),
        ops_executed: budget.ops_executed(),
        ccd_cut_rank_balanced,
        conserved: budget.is_conserved() && budget.live_bytes() == 0,
    })
}

/// Runs both Kernel and Userspace profiles side by side.
pub fn run_differential_suite() -> Result<[DifferentialProfile; 2], BudgetError> {
    Ok([
        run_domain_profile(ExecDomain::Kernel)?,
        run_domain_profile(ExecDomain::Userspace)?,
    ])
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn kani_size_class_covers_and_bounds_slack() {
        let req: usize = kani::any();
        if req > MAX_BINNED_REQUEST {
            assert!(classify_size(req).is_none());
            return;
        }
        let bin = classify_size(req).expect("in-range request must classify");
        assert!(bin.block_bytes >= req);
        assert_eq!(bin.slack_bytes, bin.block_bytes - req);
        assert!(bin.slack_bytes <= bin.step_bytes);
        assert!(bin.op_steps <= MAX_FAST_PATH_OPS);
        if req > 64 {
            // Geometric 4-step-per-octave rule guarantees slack < req / 4 + 1 (<= 25%).
            assert!(bin.slack_bytes * 4 <= req + bin.step_bytes);
        }
    }

    #[kani::proof]
    fn kani_arena_conservation_and_bounded_ops() {
        let r1: usize = kani::any();
        let r2: usize = kani::any();
        let is_kernel: bool = kani::any();
        if r1 > 65_536 || r2 > 65_536 {
            return;
        }
        let domain = if is_kernel {
            ExecDomain::Kernel
        } else {
            ExecDomain::Userspace
        };
        let mut budget = AtgArenaBudget::new(domain);
        let b1 = budget.alloc(r1).expect("bounded alloc 1");
        let b2 = budget.alloc(r2).expect("bounded alloc 2");
        assert!(budget.is_conserved());
        assert!(budget.peak_live_bytes() >= b1.block_bytes + b2.block_bytes);
        budget.free_local(b1.block_bytes).expect("local free");
        assert!(budget.is_conserved());
        budget.free_remote(b2.block_bytes).expect("remote free");
        assert!(budget.is_conserved());
        assert!(budget.remote_queue_len() <= budget.remote_cap());
        budget.drain_remote().expect("drain remote");
        assert!(budget.is_conserved());
        assert_eq!(budget.live_bytes(), 0);
        assert_eq!(budget.remote_pending_bytes(), 0);
        assert!(budget.max_single_op_steps() <= MAX_SLOW_PATH_OPS);
    }

    #[kani::proof]
    fn kani_cross_ccd_cut_rank_symmetry_and_bounds() {
        let n: usize = kani::any();
        let k: usize = kani::any();
        let a: usize = kani::any();
        if n > 16 || k > n || a > n {
            return;
        }
        let r = cross_ccd_cut_rank(a, n, k).expect("valid partition");
        let r_comp = cross_ccd_cut_rank(n - a, n, k).expect("valid complement");
        assert_eq!(r, r_comp);
        assert!(r <= k);
        assert!(r <= n - k);
        assert_eq!(cross_ccd_cut_rank(0, n, k), Some(0));
        assert_eq!(cross_ccd_cut_rank(n, n, k), Some(0));
    }

    #[kani::proof]
    fn kani_cross_ccd_cut_rank_submodular() {
        let n: u8 = kani::any();
        let k: u8 = kani::any();
        let mask_a: u8 = kani::any();
        let mask_b: u8 = kani::any();
        if n > 8 || k > n {
            return;
        }
        let domain_mask: u8 = if n == 8 { u8::MAX } else { (1u8 << n) - 1 };
        let a = mask_a & domain_mask;
        let b = mask_b & domain_mask;
        let ra = cross_ccd_cut_rank(a.count_ones() as usize, n as usize, k as usize).unwrap();
        let rb = cross_ccd_cut_rank(b.count_ones() as usize, n as usize, k as usize).unwrap();
        let ru = cross_ccd_cut_rank((a | b).count_ones() as usize, n as usize, k as usize).unwrap();
        let ri = cross_ccd_cut_rank((a & b).count_ones() as usize, n as usize, k as usize).unwrap();
        assert!(ra + rb >= ru + ri);
    }

    #[kani::proof]
    fn kani_differential_profile_bounded() {
        let is_kernel: bool = kani::any();
        let domain = if is_kernel {
            ExecDomain::Kernel
        } else {
            ExecDomain::Userspace
        };
        let p = run_domain_profile(domain).expect("fixed workload must succeed");
        assert!(p.conserved);
        assert!(p.remote_high_water <= p.remote_cap);
        assert!(p.max_single_op_steps <= MAX_SLOW_PATH_OPS);
        assert!(p.fragmentation_bps <= 2_500);
        assert_eq!(p.ccd_cut_rank_balanced, 2);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_class_exhaustive_small_and_octave_edges() {
        for req in 0..=2048usize {
            let bin = classify_size(req).unwrap();
            assert!(bin.block_bytes >= req);
            assert_eq!(bin.slack_bytes, bin.block_bytes - req);
            assert!(bin.slack_bytes <= bin.step_bytes);
            assert!(bin.op_steps <= MAX_FAST_PATH_OPS);
        }
        assert!(classify_size(MAX_BINNED_REQUEST).is_some());
        assert!(classify_size(MAX_BINNED_REQUEST + 1).is_none());
    }

    #[test]
    fn remote_queue_enforces_kernel_bound() {
        let mut budget = AtgArenaBudget::new(ExecDomain::Kernel);
        let mut blocks = [0usize; 17];
        for b in &mut blocks {
            *b = budget.alloc(16).unwrap().block_bytes;
        }
        for &b in &blocks[..16] {
            budget.free_remote(b).unwrap();
        }
        assert_eq!(
            budget.free_remote(blocks[16]),
            Err(BudgetError::RemoteQueueFull)
        );
        assert!(budget.is_conserved());
        assert_eq!(budget.drain_remote().unwrap(), 16 * 16);
        assert!(budget.is_conserved());
        assert_eq!(budget.live_bytes(), 16);
    }

    #[test]
    fn gf2_rank_matches_independent_and_dependent_sets() {
        assert_eq!(gf2_rank(&[0b0001, 0b0010, 0b0100], 4), 3);
        // Third row is XOR of first two -> linearly dependent over GF(2).
        assert_eq!(gf2_rank(&[0b1010, 0b0110, 0b1100], 4), 2);
        assert_eq!(gf2_rank(&[0b0000], 4), 0);
    }

    #[test]
    fn cross_ccd_cut_rank_submodular_exhaustive_n6() {
        for n in 0..=6usize {
            let max_mask = 1usize << n;
            for k in 0..=n {
                for a in 0..max_mask {
                    for b in 0..max_mask {
                        let ra = cross_ccd_cut_rank(a.count_ones() as usize, n, k).unwrap();
                        let rb = cross_ccd_cut_rank(b.count_ones() as usize, n, k).unwrap();
                        let ru = cross_ccd_cut_rank((a | b).count_ones() as usize, n, k).unwrap();
                        let ri = cross_ccd_cut_rank((a & b).count_ones() as usize, n, k).unwrap();
                        assert!(ra + rb >= ru + ri);
                    }
                }
            }
        }
    }

    #[test]
    fn differential_suite_conserves_and_bounds_fragmentation() {
        let [kernel, user] = run_differential_suite().unwrap();
        assert_eq!(kernel.domain, ExecDomain::Kernel);
        assert_eq!(user.domain, ExecDomain::Userspace);
        assert!(kernel.conserved && user.conserved);
        assert_eq!(kernel.total_allocated_bytes, user.total_allocated_bytes);
        assert_eq!(kernel.peak_live_bytes, user.peak_live_bytes);
        assert!(kernel.remote_cap < user.remote_cap);
        assert!(kernel.fragmentation_bps <= 2_500);
        assert!(kernel.max_single_op_steps <= MAX_SLOW_PATH_OPS);
        assert_eq!(kernel.ccd_cut_rank_balanced, 2);
    }
}
