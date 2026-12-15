//! Bounded Kani proofs and matching host unit tests for runtime CPUID-gated
//! Zen 5 hardware acceleration (`CLZERO` alignment splitting, zero-OOB
//! guarantee, `RDSEED`/`RDRAND` bounded retry + fallback termination, and
//! strict CPUID feature gating — M6.5b).

use crate::hw::{
    clzero_zero_bytes_with, plan_clzero, sample_entropy_with, CpuFeatures, EntropySource,
    CLZERO_LINE, RDRAND_MAX_RETRIES, RDSEED_MAX_RETRIES,
};
use core::ptr;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clzero_plan_bounds_and_alignment_fixed() {
        for addr in [0usize, 1, 7, 63, 64, 65, 127, 4095, 4096, 0xFFFF_0003] {
            for len in [0usize, 1, 63, 64, 65, 127, 128, 191, 192, 513] {
                let p = plan_clzero(addr, len);
                assert_eq!(p.head_len + p.mid_lines * CLZERO_LINE + p.tail_len, len);
                assert_eq!(p.tail_offset, p.head_len + p.mid_lines * CLZERO_LINE);
                assert_eq!(p.tail_offset + p.tail_len, len);
                if p.mid_lines > 0 {
                    assert_eq!((addr + p.head_len) & (CLZERO_LINE - 1), 0);
                    assert!(p.tail_len < CLZERO_LINE);
                }
            }
        }
    }

    #[test]
    fn clzero_zero_bytes_no_oob_sentinels_fixed() {
        #[repr(align(64))]
        struct Buf([u8; 256]);
        for start in [16usize, 31, 63, 64, 65, 96] {
            for len in [0usize, 1, 63, 64, 65, 128, 140] {
                let mut buf = Buf([0xA5u8; 256]);
                unsafe {
                    clzero_zero_bytes_with(buf.0.as_mut_ptr().add(start), len, |lp| {
                        assert_eq!(lp.addr() & (CLZERO_LINE - 1), 0);
                        ptr::write_bytes(lp, 0, CLZERO_LINE);
                    });
                }
                for (i, &b) in buf.0.iter().enumerate() {
                    if i >= start && i < start + len {
                        assert_eq!(b, 0);
                    } else {
                        assert_eq!(b, 0xA5);
                    }
                }
            }
        }
    }

    #[test]
    fn rdseed_rdrand_retry_fallback_fixed() {
        let mut rdseed_tries = 0u32;
        let s = sample_entropy_with(
            true,
            true,
            || {
                rdseed_tries += 1;
                if rdseed_tries == 3 {
                    Some(0x1234)
                } else {
                    None
                }
            },
            || Some(0x5678),
            || 0x9999,
        );
        assert_eq!(s.source, EntropySource::Rdseed);
        assert_eq!(s.value, 0x1234);
        assert_eq!(s.attempts, 3);

        let fb = sample_entropy_with(false, false, || Some(1), || Some(2), || 0xABCD);
        assert_eq!(fb.source, EntropySource::Fallback);
        assert_eq!(fb.value, 0xABCD);
        assert_eq!(fb.attempts, 0);

        let exhausted = sample_entropy_with(true, true, || None, || None, || 0xBEEF);
        assert_eq!(exhausted.source, EntropySource::Fallback);
        assert_eq!(exhausted.attempts, RDSEED_MAX_RETRIES + RDRAND_MAX_RETRIES);
    }

    #[test]
    fn cpuid_feature_gating_fixed() {
        let f = CpuFeatures::from_cpuid_raw(
            7,
            8 << 8,
            1 << 30,
            (1 << 9) | (1 << 18),
            1 << 4,
            0x8000_0008,
            1,
        );
        assert!(f.has_rdrand() && f.has_rdseed() && f.has_erms() && f.has_fsrm() && f.has_clzero());
        let no_ext = CpuFeatures::from_cpuid_raw(7, 8 << 8, 0, 0, 0, 0x8000_0007, 1);
        assert!(!no_ext.has_clzero());
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn hw_clzero_plan_exact_bounds_and_alignment() {
        let addr: usize = kani::any();
        let len: usize = kani::any();
        kani::assume(addr <= usize::MAX - 4096);
        kani::assume(len <= 4096);

        let p = plan_clzero(addr, len);
        let mid_bytes = p.mid_lines * CLZERO_LINE;
        assert_eq!(p.head_len + mid_bytes + p.tail_len, len);
        assert_eq!(p.tail_offset, p.head_len + mid_bytes);
        assert_eq!(p.tail_offset + p.tail_len, len);
        assert!(p.head_len <= len);
        if p.mid_lines > 0 {
            assert_eq!((addr + p.head_len) & (CLZERO_LINE - 1), 0);
            assert!(p.head_len < CLZERO_LINE);
            assert!(p.tail_len < CLZERO_LINE);
        }
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn hw_clzero_zero_bytes_no_oob_and_exact_zeroing() {
        #[repr(align(64))]
        struct GuardedBuf([u8; 192]);

        let mut buf = GuardedBuf([0xA5u8; 192]);
        let start: usize = kani::any();
        let len: usize = kani::any();
        kani::assume(start >= 16 && start <= 80);
        kani::assume(len <= 176 - start);

        unsafe {
            clzero_zero_bytes_with(buf.0.as_mut_ptr().add(start), len, |lp| {
                assert_eq!(lp.addr() & (CLZERO_LINE - 1), 0);
                ptr::write_bytes(lp, 0, CLZERO_LINE);
            });
        }

        // Universal quantification over all 192 bytes without an assertion loop:
        // every byte inside [start, start + len) is 0; every guard byte outside is 0xA5.
        let idx: usize = kani::any();
        kani::assume(idx < 192);
        if idx >= start && idx < start + len {
            assert_eq!(buf.0[idx], 0);
        } else {
            assert_eq!(buf.0[idx], 0xA5);
        }
    }

    #[kani::proof]
    #[kani::unwind(28)]
    fn hw_rdseed_rdrand_retry_and_fallback_terminates() {
        let has_rdseed: bool = kani::any();
        let has_rdrand: bool = kani::any();
        let rdseed_fails: u32 = kani::any();
        let rdrand_fails: u32 = kani::any();
        kani::assume(rdseed_fails <= RDSEED_MAX_RETRIES + 2);
        kani::assume(rdrand_fails <= RDRAND_MAX_RETRIES + 2);

        let seed_val: u64 = kani::any();
        let rand_val: u64 = kani::any();
        let fb_val: u64 = kani::any();

        let mut s_seen = 0u32;
        let mut r_seen = 0u32;
        let out = sample_entropy_with(
            has_rdseed,
            has_rdrand,
            || {
                let cur = s_seen;
                s_seen += 1;
                if cur >= rdseed_fails {
                    Some(seed_val)
                } else {
                    None
                }
            },
            || {
                let cur = r_seen;
                r_seen += 1;
                if cur >= rdrand_fails {
                    Some(rand_val)
                } else {
                    None
                }
            },
            || fb_val,
        );

        assert!(out.attempts <= RDSEED_MAX_RETRIES + RDRAND_MAX_RETRIES);
        if has_rdseed && rdseed_fails < RDSEED_MAX_RETRIES {
            assert_eq!(out.source, EntropySource::Rdseed);
            assert_eq!(out.value, seed_val);
            assert_eq!(out.attempts, rdseed_fails + 1);
        } else if has_rdrand && rdrand_fails < RDRAND_MAX_RETRIES {
            assert_eq!(out.source, EntropySource::Rdrand);
            assert_eq!(out.value, rand_val);
        } else {
            assert_eq!(out.source, EntropySource::Fallback);
            assert_eq!(out.value, fb_val);
        }
    }

    #[kani::proof]
    fn hw_cpuid_feature_gating_never_enables_unsupported() {
        let max_std: u32 = kani::any();
        let leaf1_ebx: u32 = kani::any();
        let leaf1_ecx: u32 = kani::any();
        let leaf7_ebx: u32 = kani::any();
        let leaf7_edx: u32 = kani::any();
        let max_ext: u32 = kani::any();
        let ext8_ebx: u32 = kani::any();

        let f = CpuFeatures::from_cpuid_raw(
            max_std, leaf1_ebx, leaf1_ecx, leaf7_ebx, leaf7_edx, max_ext, ext8_ebx,
        );
        let clflush_bytes = ((leaf1_ebx >> 8) & 0xFF) * 8;

        assert_eq!(f.has_rdrand(), max_std >= 1 && (leaf1_ecx & (1 << 30)) != 0);
        assert_eq!(f.has_rdseed(), max_std >= 7 && (leaf7_ebx & (1 << 18)) != 0);
        assert_eq!(f.has_erms(), max_std >= 7 && (leaf7_ebx & (1 << 9)) != 0);
        assert_eq!(f.has_fsrm(), max_std >= 7 && (leaf7_edx & (1 << 4)) != 0);
        assert_eq!(
            f.has_clzero(),
            max_std >= 1 && max_ext >= 0x8000_0008 && (ext8_ebx & 1) != 0 && clflush_bytes == 64
        );
    }
}
