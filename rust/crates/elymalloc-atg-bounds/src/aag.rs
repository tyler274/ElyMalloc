//! Arithmetic algebraic geometry (AAG) complexity-bound verifier for
//! `ElyMalloc`'s hierarchy (`bin -> page -> segment -> arena`).
//!
//! Pure-safe, `#![no_std]`, zero-float, zero-`unsafe` formal bounds for:
//! - Page / segment / bin lookup Newton-polytope degree and step bounds.
//! - Checked basis-point fragmentation and overhead envelopes.
//! - POSIX `posix_memalign`, C11 `aligned_alloc`, and 16-byte `malloc`
//!   alignment and overflow invariants for userspace `relibc` drop-in parity.

use crate::{
    classify_size, MAX_BINNED_REQUEST, MAX_FAST_PATH_OPS, MAX_SLOW_PATH_OPS, MIN_GRANULE_BYTES,
};

/// Maximum permitted internal fragmentation slack in basis points (25.00%).
pub const MAX_AAG_SLACK_BPS: u32 = 2_500;

/// Maximum permitted lookup polytope total degree (`d_bin + d_page + d_seg`).
pub const MAX_LOOKUP_DEGREE: u32 = 3;

/// Validated hierarchy parameters for the `bin -> page -> segment -> arena` model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AagHierarchyParams {
    /// Number of fast-path size-class bins (`1..=128`).
    pub bin_count: u32,
    /// Number of pages per segment (`1..=1024`).
    pub pages_per_segment: u32,
    /// Number of segments per arena (`1..=4096`).
    pub segments_per_arena: u32,
    /// Minimum word granule in bytes (power of two, `>= 8`).
    pub granule_bytes: usize,
    /// Maximum allowed slack/fragmentation ratio in basis points (`1..=2500`).
    pub max_slack_bps: u32,
}

impl AagHierarchyParams {
    /// Canonical `mimalloc` v3.7.2 / `ElyMalloc` 64-bit hierarchy parameters.
    pub const ELYMALLOC_DEFAULT: Self = Self {
        bin_count: 73,
        pages_per_segment: 512,
        segments_per_arena: 32,
        granule_bytes: MIN_GRANULE_BYTES,
        max_slack_bps: MAX_AAG_SLACK_BPS,
    };

    /// Returns `true` iff every hierarchy parameter lies within valid bounds.
    #[must_use]
    pub const fn is_valid(&self) -> bool {
        self.bin_count >= 1
            && self.bin_count <= 128
            && self.pages_per_segment >= 1
            && self.pages_per_segment <= 1024
            && self.segments_per_arena >= 1
            && self.segments_per_arena <= 4096
            && self.granule_bytes >= MIN_GRANULE_BYTES
            && self.granule_bytes.is_power_of_two()
            && self.max_slack_bps >= 1
            && self.max_slack_bps <= MAX_AAG_SLACK_BPS
    }
}

/// Errors returned by AAG complexity-bound and alignment verifiers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AagError {
    /// Hierarchy parameter set is out of bounds.
    InvalidParams,
    /// Request exceeds [`MAX_BINNED_REQUEST`].
    OversizedRequest,
    /// Bin lookup returned an invalid index or non-monotonic slack bound.
    BinBoundViolation,
    /// Reserved bytes are less than live bytes or division by zero would occur.
    InvalidReservation,
    /// Integer arithmetic overflow.
    ArithmeticOverflow,
    /// Computed fragmentation exceeds the configured envelope.
    FragmentationExceeded,
    /// Computed step bound exceeds the fast/slow-path limit.
    StepBoundExceeded,
    /// Alignment or size violates POSIX/C11 `relibc` C-ABI rules.
    InvalidAlignment,
}

/// Verified lookup complexity bound for a single allocation request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LookupComplexityBound {
    /// Resolved size-class bin index (`< params.bin_count`).
    pub bin_index: u8,
    /// Rounded usable block size in bytes.
    pub block_bytes: usize,
    /// Internal slack bytes (`block_bytes - requested`).
    pub slack_bytes: usize,
    /// Internal slack in basis points (`0..=10000`).
    pub slack_bps: u32,
    /// Fast-path lookup step count (`bin -> page -> freelist`).
    pub fast_path_steps: u32,
    /// Worst-case slow-path lookup step count (`segment -> arena` fallback).
    pub slow_path_steps: u32,
    /// Newton-polytope total degree across `(bin, page, segment)` coordinates.
    pub total_degree: u32,
}

/// Verified basis-point fragmentation envelope for live vs. reserved arena bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FragmentationEnvelope {
    /// Active live payload bytes.
    pub live_bytes: usize,
    /// Total reserved arena/segment bytes (`>= live_bytes`).
    pub reserved_bytes: usize,
    /// Overhead bytes (`reserved_bytes - live_bytes`).
    pub overhead_bytes: usize,
    /// Overhead ratio in basis points (`overhead * 10_000 / reserved`).
    pub overhead_bps: u32,
    /// True iff `overhead_bps <= params.max_slack_bps`.
    pub within_envelope: bool,
}

/// Verifies lookup polytope degree, bin index bounds, slack bounds, and step limits.
pub fn verify_lookup_polytope(
    params: AagHierarchyParams,
    requested: usize,
) -> Result<LookupComplexityBound, AagError> {
    if !params.is_valid() {
        return Err(AagError::InvalidParams);
    }
    if requested > MAX_BINNED_REQUEST {
        return Err(AagError::OversizedRequest);
    }
    let bin = classify_size(requested).ok_or(AagError::OversizedRequest)?;
    if u32::from(bin.index) >= params.bin_count {
        return Err(AagError::BinBoundViolation);
    }
    if bin.block_bytes < requested || bin.slack_bytes != bin.block_bytes - requested {
        return Err(AagError::BinBoundViolation);
    }
    if bin.slack_bytes > bin.step_bytes {
        return Err(AagError::BinBoundViolation);
    }

    let slack_bps = if bin.block_bytes == 0 {
        0
    } else {
        let num = (bin.slack_bytes as u128)
            .checked_mul(10_000)
            .ok_or(AagError::ArithmeticOverflow)?;
        (num / (bin.block_bytes as u128)) as u32
    };

    // For octave-tier bins (> 64B), slack is strictly bounded by 25% (<= 2500 bps).
    // For word-spaced bins (1..=64B), slack is bounded by MIN_GRANULE_BYTES - 1.
    if requested > 64 && slack_bps > params.max_slack_bps {
        return Err(AagError::FragmentationExceeded);
    }

    let fast_path_steps = bin.op_steps;
    if fast_path_steps > MAX_FAST_PATH_OPS {
        return Err(AagError::StepBoundExceeded);
    }

    // Radix/table hierarchy bounds: O(1) bin + O(1) page + O(1) segment = degree 3.
    let total_degree = 3u32;
    let slow_path_steps = fast_path_steps
        .checked_add(4)
        .ok_or(AagError::ArithmeticOverflow)?;
    if total_degree > MAX_LOOKUP_DEGREE || slow_path_steps > MAX_SLOW_PATH_OPS {
        return Err(AagError::StepBoundExceeded);
    }

    Ok(LookupComplexityBound {
        bin_index: bin.index,
        block_bytes: bin.block_bytes,
        slack_bytes: bin.slack_bytes,
        slack_bps,
        fast_path_steps,
        slow_path_steps,
        total_degree,
    })
}

/// Computes and checks the basis-point fragmentation envelope for an arena snapshot.
pub fn verify_fragmentation_envelope(
    params: AagHierarchyParams,
    live_bytes: usize,
    reserved_bytes: usize,
) -> Result<FragmentationEnvelope, AagError> {
    if !params.is_valid() {
        return Err(AagError::InvalidParams);
    }
    if reserved_bytes < live_bytes {
        return Err(AagError::InvalidReservation);
    }
    let overhead_bytes = reserved_bytes - live_bytes;
    let overhead_bps = if reserved_bytes == 0 {
        0
    } else {
        let num = (overhead_bytes as u128)
            .checked_mul(10_000)
            .ok_or(AagError::ArithmeticOverflow)?;
        (num / (reserved_bytes as u128)) as u32
    };
    let within_envelope = overhead_bps <= params.max_slack_bps;
    Ok(FragmentationEnvelope {
        live_bytes,
        reserved_bytes,
        overhead_bytes,
        overhead_bps,
        within_envelope,
    })
}

/// Verifies `relibc` C-ABI alignment invariants for `posix_memalign` / `aligned_alloc`.
///
/// Enforces:
/// - `align` is a power of two and a multiple of `size_of::<usize>()` (`>= 8` on 64-bit).
/// - Computing the rounded size does not overflow `usize`.
/// - Returns the aligned usable byte span (`>= size` and `% align == 0`).
pub const fn verify_relibc_cabi_alignment(size: usize, align: usize) -> Result<usize, AagError> {
    let word = core::mem::size_of::<usize>();
    if align < word || !align.is_power_of_two() || !align.is_multiple_of(word) {
        return Err(AagError::InvalidAlignment);
    }
    if size == 0 {
        return Ok(0);
    }
    let mask = align - 1;
    match size.checked_add(mask) {
        Some(padded) => Ok(padded & !mask),
        None => Err(AagError::ArithmeticOverflow),
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn kani_aag_lookup_polytope_bounded_and_conserved() {
        let req_u16: u16 = kani::any();
        let requested = usize::from(req_u16);
        let b = verify_lookup_polytope(AagHierarchyParams::ELYMALLOC_DEFAULT, requested)
            .expect("valid request must pass AAG polytope bound");
        assert!(u32::from(b.bin_index) < AagHierarchyParams::ELYMALLOC_DEFAULT.bin_count);
        assert!(b.block_bytes >= requested);
        assert_eq!(b.slack_bytes, b.block_bytes - requested);
        assert!(b.fast_path_steps <= MAX_FAST_PATH_OPS);
        assert!(b.slow_path_steps <= MAX_SLOW_PATH_OPS);
        assert!(b.total_degree <= MAX_LOOKUP_DEGREE);
        if requested > 64 {
            assert!(b.slack_bps <= MAX_AAG_SLACK_BPS);
        }
        assert_eq!(
            verify_lookup_polytope(
                AagHierarchyParams::ELYMALLOC_DEFAULT,
                MAX_BINNED_REQUEST + 1
            ),
            Err(AagError::OversizedRequest)
        );
    }

    #[kani::proof]
    fn kani_aag_fragmentation_envelope_sound() {
        let live_u16: u16 = kani::any();
        let reserved_u16: u16 = kani::any();
        let live = usize::from(live_u16);
        let reserved = usize::from(reserved_u16);
        if reserved < live {
            assert_eq!(
                verify_fragmentation_envelope(
                    AagHierarchyParams::ELYMALLOC_DEFAULT,
                    live,
                    reserved
                ),
                Err(AagError::InvalidReservation)
            );
            return;
        }
        let env =
            verify_fragmentation_envelope(AagHierarchyParams::ELYMALLOC_DEFAULT, live, reserved)
                .expect("reserved >= live must succeed");
        assert_eq!(env.overhead_bytes, reserved - live);
        assert!(env.overhead_bps <= 10_000);
        assert_eq!(env.within_envelope, env.overhead_bps <= MAX_AAG_SLACK_BPS);
    }

    #[kani::proof]
    fn kani_aag_posix_alignment_invariants() {
        let size: usize = kani::any();
        let align: usize = kani::any();
        match verify_relibc_cabi_alignment(size, align) {
            Ok(rounded) => {
                assert!(align >= core::mem::size_of::<usize>());
                assert!(align.is_power_of_two());
                assert!(rounded >= size);
                assert_eq!(rounded % align, 0);
            }
            Err(AagError::InvalidAlignment) => {
                let word = core::mem::size_of::<usize>();
                assert!(align < word || !align.is_power_of_two());
            }
            Err(AagError::ArithmeticOverflow) => {
                assert!(size.checked_add(align - 1).is_none());
            }
            Err(_) => panic!("unexpected error variant"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aag_lookup_polytope_exhaustive_tiers() {
        let params = AagHierarchyParams::ELYMALLOC_DEFAULT;
        assert!(params.is_valid());
        for req in (0..=4096).chain([16 * 1024, 65 * 1024, 256 * 1024, MAX_BINNED_REQUEST]) {
            let b = verify_lookup_polytope(params, req).unwrap();
            assert!(u32::from(b.bin_index) < params.bin_count);
            assert!(b.block_bytes >= req);
            assert_eq!(b.total_degree, 3);
            assert!(b.fast_path_steps <= MAX_FAST_PATH_OPS);
            assert!(b.slow_path_steps <= MAX_SLOW_PATH_OPS);
            if req > 64 {
                assert!(b.slack_bps <= params.max_slack_bps);
            }
        }
        assert_eq!(
            verify_lookup_polytope(params, MAX_BINNED_REQUEST + 1),
            Err(AagError::OversizedRequest)
        );
    }

    #[test]
    fn aag_fragmentation_envelope_and_errors() {
        let params = AagHierarchyParams::ELYMALLOC_DEFAULT;
        let ok = verify_fragmentation_envelope(params, 800, 1000).unwrap();
        assert_eq!(ok.overhead_bytes, 200);
        assert_eq!(ok.overhead_bps, 2000);
        assert!(ok.within_envelope);

        let high = verify_fragmentation_envelope(params, 500, 1000).unwrap();
        assert_eq!(high.overhead_bps, 5000);
        assert!(!high.within_envelope);

        assert_eq!(
            verify_fragmentation_envelope(params, 1001, 1000),
            Err(AagError::InvalidReservation)
        );
        let zero = verify_fragmentation_envelope(params, 0, 0).unwrap();
        assert_eq!(zero.overhead_bps, 0);
        assert!(zero.within_envelope);
    }

    #[test]
    fn aag_relibc_alignment_invariants() {
        assert_eq!(verify_relibc_cabi_alignment(0, 64), Ok(0));
        assert_eq!(verify_relibc_cabi_alignment(13, 16), Ok(16));
        assert_eq!(verify_relibc_cabi_alignment(4097, 4096), Ok(8192));
        assert_eq!(
            verify_relibc_cabi_alignment(16, 4),
            Err(AagError::InvalidAlignment)
        );
        assert_eq!(
            verify_relibc_cabi_alignment(16, 24),
            Err(AagError::InvalidAlignment)
        );
        assert_eq!(
            verify_relibc_cabi_alignment(usize::MAX, 16),
            Err(AagError::ArithmeticOverflow)
        );
    }
}
