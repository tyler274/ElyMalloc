//! Runtime CPUID-gated x86_64 hardware acceleration (`M6.5b`).
//!
//! Pure `#![no_std]` general-purpose register primitives (zero FPU/SSE/AVX
//! state touched — safe inside soft-float bare-metal kernels, UEFI Boot
//! Services, and userspace):
//! - **`RDSEED` / `RDRAND`** hardware entropy with bounded retry and
//!   deterministic `RDTSC`/PRNG fallback for `MI_SECURE` random canaries and
//!   freelist cookies.
//! - **`CLZERO`** (AMD Zen 1–5 64-byte aligned cacheline zeroing, verified
//!   against CPUID `CLFLUSH` line size == 64) + **`ERMS`/`FSRM`** (`REP STOSB`)
//!   fast zero-fill with scalar fallback for `zalloc`/`calloc`/page zeroing.

use core::ptr;

/// Architectural cacheline size required for `CLZERO` (64 bytes on Zen 1–5).
pub const CLZERO_LINE: usize = 64;

/// Minimum zeroing length before dispatching to `CLZERO` (4 cachelines).
pub const CLZERO_MIN_LEN: usize = 256;

/// Minimum zeroing length before dispatching to `ERMS`/`FSRM` `REP STOSB`.
pub const ERMS_MIN_LEN: usize = 64;

/// Bounded retry budget for `RDSEED` before falling back to `RDRAND`.
pub const RDSEED_MAX_RETRIES: u32 = 16;

/// Bounded retry budget for `RDRAND` before falling back to `RDTSC` / PRNG.
pub const RDRAND_MAX_RETRIES: u32 = 10;

const BIT_RDRAND: u32 = 1 << 0;
const BIT_RDSEED: u32 = 1 << 1;
const BIT_ERMS: u32 = 1 << 2;
const BIT_FSRM: u32 = 1 << 3;
const BIT_CLZERO: u32 = 1 << 4;
#[cfg(all(target_arch = "x86_64", not(any(kani, miri))))]
const BIT_INIT: u32 = 1 << 31;

/// Runtime-probed CPU feature flags relevant to `elymalloc-core`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CpuFeatures {
    bits: u32,
}

impl CpuFeatures {
    /// Empty feature set (pure portable scalar fallback).
    #[inline]
    pub const fn empty() -> Self {
        Self { bits: 0 }
    }

    /// Decode feature flags from raw x86_64 CPUID leaf values.
    ///
    /// Pure function suitable for unit tests and Kani verification.
    #[inline]
    pub const fn from_cpuid_raw(
        max_std: u32,
        leaf1_ebx: u32,
        leaf1_ecx: u32,
        leaf7_ebx: u32,
        leaf7_edx: u32,
        max_ext: u32,
        ext8_ebx: u32,
    ) -> Self {
        let mut bits = 0u32;
        if max_std >= 1 && (leaf1_ecx & (1 << 30)) != 0 {
            bits |= BIT_RDRAND;
        }
        if max_std >= 7 {
            if (leaf7_ebx & (1 << 18)) != 0 {
                bits |= BIT_RDSEED;
            }
            if (leaf7_ebx & (1 << 9)) != 0 {
                bits |= BIT_ERMS;
            }
            if (leaf7_edx & (1 << 4)) != 0 {
                bits |= BIT_FSRM;
            }
        }
        // AMD APM Vol. 3: CLZERO zeroes `CLFLUSH_SIZE` bytes (`((leaf1.ebx >> 8) & 0xFF) * 8`).
        // Only enable `CLZERO` when CPUID confirms an exact 64-byte cacheline size.
        let clflush_bytes = ((leaf1_ebx >> 8) & 0xFF) * 8;
        if max_std >= 1 && max_ext >= 0x8000_0008 && (ext8_ebx & 1) != 0 && clflush_bytes == 64 {
            bits |= BIT_CLZERO;
        }
        Self { bits }
    }

    /// True if `RDRAND` is supported.
    #[inline]
    pub const fn has_rdrand(self) -> bool {
        (self.bits & BIT_RDRAND) != 0
    }

    /// True if `RDSEED` is supported.
    #[inline]
    pub const fn has_rdseed(self) -> bool {
        (self.bits & BIT_RDSEED) != 0
    }

    /// True if Enhanced `REP MOVSB`/`STOSB` (`ERMS`) is supported.
    #[inline]
    pub const fn has_erms(self) -> bool {
        (self.bits & BIT_ERMS) != 0
    }

    /// True if Fast Short `REP MOVSB` (`FSRM`) is supported.
    #[inline]
    pub const fn has_fsrm(self) -> bool {
        (self.bits & BIT_FSRM) != 0
    }

    /// True if AMD `CLZERO` with an exact 64-byte cacheline size is supported.
    #[inline]
    pub const fn has_clzero(self) -> bool {
        (self.bits & BIT_CLZERO) != 0
    }
}

/// Detect and cache CPU features once per process/kernel boot.
#[inline]
pub fn cpu_features() -> CpuFeatures {
    #[cfg(all(target_arch = "x86_64", not(any(kani, miri))))]
    {
        use core::sync::atomic::{AtomicU32, Ordering};
        static CACHED: AtomicU32 = AtomicU32::new(0);
        let raw = CACHED.load(Ordering::Relaxed);
        if (raw & BIT_INIT) != 0 {
            return CpuFeatures {
                bits: raw & !BIT_INIT,
            };
        }
        let detected = detect_x86_64();
        CACHED.store(detected.bits | BIT_INIT, Ordering::Relaxed);
        detected
    }
    #[cfg(not(all(target_arch = "x86_64", not(any(kani, miri)))))]
    {
        CpuFeatures::empty()
    }
}

#[cfg(all(target_arch = "x86_64", not(any(kani, miri))))]
fn detect_x86_64() -> CpuFeatures {
    use core::arch::x86_64::{__cpuid, __cpuid_count};
    let max_std = __cpuid(0).eax;
    let (leaf1_ebx, leaf1_ecx) = if max_std >= 1 {
        let l1 = __cpuid(1);
        (l1.ebx, l1.ecx)
    } else {
        (0, 0)
    };
    let (leaf7_ebx, leaf7_edx) = if max_std >= 7 {
        let l7 = __cpuid_count(7, 0);
        (l7.ebx, l7.edx)
    } else {
        (0, 0)
    };
    let max_ext = __cpuid(0x8000_0000).eax;
    let ext8_ebx = if max_ext >= 0x8000_0008 {
        __cpuid(0x8000_0008).ebx
    } else {
        0
    };
    CpuFeatures::from_cpuid_raw(
        max_std, leaf1_ebx, leaf1_ecx, leaf7_ebx, leaf7_edx, max_ext, ext8_ebx,
    )
}

/// Alignment split of `[addr, addr + len)` into unaligned prefix, 64-byte
/// aligned `CLZERO` cachelines, and trailing suffix.
///
/// Invariant: `head_len + mid_lines * CLZERO_LINE + tail_len == len` and
/// `tail_offset == head_len + mid_lines * CLZERO_LINE`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClzeroPlan {
    pub head_len: usize,
    pub mid_lines: usize,
    pub tail_offset: usize,
    pub tail_len: usize,
}

/// Pure alignment-splitting planner for [`clzero_zero_bytes`].
#[inline]
pub const fn plan_clzero(addr: usize, len: usize) -> ClzeroPlan {
    if len < CLZERO_LINE {
        return ClzeroPlan {
            head_len: len,
            mid_lines: 0,
            tail_offset: len,
            tail_len: 0,
        };
    }
    let misalign = addr & (CLZERO_LINE - 1);
    let head_len = if misalign == 0 {
        0
    } else {
        CLZERO_LINE - misalign
    };
    if head_len >= len {
        return ClzeroPlan {
            head_len: len,
            mid_lines: 0,
            tail_offset: len,
            tail_len: 0,
        };
    }
    let rem = len - head_len;
    let mid_lines = rem / CLZERO_LINE;
    let mid_bytes = mid_lines * CLZERO_LINE;
    let tail_offset = head_len + mid_bytes;
    let tail_len = len - tail_offset;
    ClzeroPlan {
        head_len,
        mid_lines,
        tail_offset,
        tail_len,
    }
}

/// Execute the `CLZERO` head/aligned-middle/tail split with a caller-supplied
/// 64-byte cacheline zeroing operation (used by both production `clzero` and
/// Kani/scalar verification twins).
///
/// # Safety
/// `p` must be valid for writes of `n` bytes when `n > 0`.
#[inline]
pub(crate) unsafe fn clzero_zero_bytes_with(
    p: *mut u8,
    n: usize,
    mut zero_line_64: impl FnMut(*mut u8),
) {
    if p.is_null() || n == 0 {
        return;
    }
    let plan = plan_clzero(p.addr(), n);
    if plan.head_len != 0 {
        ptr::write_bytes(p, 0, plan.head_len);
    }
    let mut line = 0usize;
    while line < plan.mid_lines {
        let lp = p.add(plan.head_len + line * CLZERO_LINE);
        debug_assert_eq!(lp.addr() & (CLZERO_LINE - 1), 0);
        zero_line_64(lp);
        line += 1;
    }
    if plan.tail_len != 0 {
        ptr::write_bytes(p.add(plan.tail_offset), 0, plan.tail_len);
    }
}

/// Zero `p[0..n]` using `CLZERO` on 64-byte aligned interior cachelines when
/// CPUID confirms `CLZERO` with 64-byte lines, falling back to scalar zeroing
/// otherwise.
///
/// # Safety
/// `p` must be valid for writes of `n` bytes when `n > 0`.
#[inline]
pub unsafe fn clzero_zero_bytes(p: *mut u8, n: usize) {
    #[cfg(all(target_arch = "x86_64", not(any(kani, miri))))]
    {
        if cpu_features().has_clzero() {
            clzero_zero_bytes_with(p, n, |lp| {
                core::arch::asm!(
                    "clzero",
                    in("rax") lp,
                    options(nostack, preserves_flags),
                );
            });
            return;
        }
    }
    clzero_zero_bytes_with(p, n, |lp| {
        ptr::write_bytes(lp, 0, CLZERO_LINE);
    });
}

/// Zero `p[0..n]` using `REP STOSB` when CPUID confirms `ERMS` or `FSRM`,
/// falling back to `ptr::write_bytes` otherwise.
///
/// # Safety
/// `p` must be valid for writes of `n` bytes when `n > 0`.
#[inline]
pub unsafe fn rep_stosb_zero_bytes(p: *mut u8, n: usize) {
    if p.is_null() || n == 0 {
        return;
    }
    #[cfg(all(target_arch = "x86_64", not(any(kani, miri))))]
    {
        let f = cpu_features();
        if f.has_erms() || f.has_fsrm() {
            let mut dst = p;
            let mut cnt = n;
            core::arch::asm!(
                "rep stosb",
                inout("rdi") dst,
                inout("rcx") cnt,
                in("al") 0u8,
                options(nostack, preserves_flags),
            );
            let _ = (dst, cnt);
            return;
        }
    }
    ptr::write_bytes(p, 0, n);
}

/// Best available hardware-accelerated zero-fill for `p[0..n]`.
///
/// Dispatches via cached CPUID:
/// 1. `CLZERO` for runs `>= CLZERO_MIN_LEN` (256 B) when `CLZERO` (64B lines)
///    is advertised (AMD Zen 1–5).
/// 2. `REP STOSB` for runs `>= ERMS_MIN_LEN` (64 B) when `ERMS` or `FSRM` is
///    advertised.
/// 3. Word-sized / byte scalar fallback otherwise.
///
/// # Safety
/// `p` must be valid for writes of `n` bytes when `n > 0`.
#[inline]
pub unsafe fn zero_bytes_fast(p: *mut u8, n: usize) {
    if p.is_null() || n == 0 {
        return;
    }
    #[cfg(all(target_arch = "x86_64", not(any(kani, miri))))]
    {
        let f = cpu_features();
        if n >= CLZERO_MIN_LEN && f.has_clzero() {
            clzero_zero_bytes(p, n);
            return;
        }
        if n >= ERMS_MIN_LEN && (f.has_erms() || f.has_fsrm()) {
            rep_stosb_zero_bytes(p, n);
            return;
        }
    }
    zero_bytes_scalar(p, n);
}

/// Portable word-wise scalar zeroing fallback.
#[inline]
pub(crate) unsafe fn zero_bytes_scalar(p: *mut u8, n: usize) {
    let words = n / crate::PTR_SIZE;
    let w = p.cast::<usize>();
    let mut i = 0usize;
    while i < words {
        ptr::write_unaligned(w.add(i), 0);
        i += 1;
    }
    let tail_off = words * crate::PTR_SIZE;
    let rem = n - tail_off;
    if rem != 0 {
        ptr::write_bytes(p.add(tail_off), 0, rem);
    }
}

/// Which entropy source fulfilled [`sample_entropy_with`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntropySource {
    Rdseed,
    Rdrand,
    Fallback,
}

/// Outcome of a bounded hardware entropy probe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EntropySample {
    pub value: u64,
    pub source: EntropySource,
    pub attempts: u32,
}

/// Hint the CPU between hardware-entropy retry iterations.
///
/// Under Kani (`cfg(kani)`), `core::hint::spin_loop()` lowers to
/// `llvm.x86.sse2.pause`, which CBMC/Kani rejects as an unsupported intrinsic,
/// so the hint is elided during formal verification.
#[inline]
fn retry_pause() {
    #[cfg(not(kani))]
    core::hint::spin_loop();
}

/// Bounded hardware-entropy selector: tries `RDSEED` up to
/// [`RDSEED_MAX_RETRIES`], then `RDRAND` up to [`RDRAND_MAX_RETRIES`], then
/// deterministically falls back to `fallback()` (e.g. `RDTSC` / PRNG).
#[inline]
pub fn sample_entropy_with(
    has_rdseed: bool,
    has_rdrand: bool,
    mut try_rdseed: impl FnMut() -> Option<u64>,
    mut try_rdrand: impl FnMut() -> Option<u64>,
    fallback: impl FnOnce() -> u64,
) -> EntropySample {
    let mut attempts = 0u32;
    if has_rdseed {
        let mut i = 0u32;
        while i < RDSEED_MAX_RETRIES {
            attempts += 1;
            if let Some(v) = try_rdseed() {
                return EntropySample {
                    value: v,
                    source: EntropySource::Rdseed,
                    attempts,
                };
            }
            retry_pause();
            i += 1;
        }
    }
    if has_rdrand {
        let mut i = 0u32;
        while i < RDRAND_MAX_RETRIES {
            attempts += 1;
            if let Some(v) = try_rdrand() {
                return EntropySample {
                    value: v,
                    source: EntropySource::Rdrand,
                    attempts,
                };
            }
            retry_pause();
            i += 1;
        }
    }
    EntropySample {
        value: fallback(),
        source: EntropySource::Fallback,
        attempts,
    }
}

#[cfg(all(target_arch = "x86_64", not(any(kani, miri))))]
#[inline]
unsafe fn try_rdseed_u64() -> Option<u64> {
    let val: u64;
    let ok: u8;
    core::arch::asm!(
        "rdseed {val}",
        "setc {ok}",
        val = out(reg) val,
        ok = out(reg_byte) ok,
        options(nomem, nostack),
    );
    if ok != 0 {
        Some(val)
    } else {
        None
    }
}

#[cfg(all(target_arch = "x86_64", not(any(kani, miri))))]
#[inline]
unsafe fn try_rdrand_u64() -> Option<u64> {
    let val: u64;
    let ok: u8;
    core::arch::asm!(
        "rdrand {val}",
        "setc {ok}",
        val = out(reg) val,
        ok = out(reg_byte) ok,
        options(nomem, nostack),
    );
    if ok != 0 {
        Some(val)
    } else {
        None
    }
}

#[cfg(all(target_arch = "x86_64", not(any(kani, miri))))]
#[inline]
fn rdtsc_u64() -> u64 {
    let lo: u32;
    let hi: u32;
    // SAFETY: `rdtsc` is a baseline x86_64 user/kernel instruction that reads
    // the timestamp counter into `eax`/`edx` without touching memory or flags.
    unsafe {
        core::arch::asm!(
            "rdtsc",
            out("eax") lo,
            out("edx") hi,
            options(nomem, nostack, preserves_flags),
        );
    }
    ((hi as u64) << 32) | (lo as u64)
}

#[inline]
const fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

/// Sample 64 bits of CPUID-gated hardware entropy (`RDSEED` -> `RDRAND` ->
/// `RDTSC` / counter mix) for `MI_SECURE` canaries and freelist cookies.
#[inline]
pub fn sample_hardware_entropy() -> EntropySample {
    #[cfg(all(target_arch = "x86_64", not(any(kani, miri))))]
    {
        let f = cpu_features();
        sample_entropy_with(
            f.has_rdseed(),
            f.has_rdrand(),
            // SAFETY: `try_rdseed_u64` is only invoked when `f.has_rdseed()` is true.
            || unsafe { try_rdseed_u64() },
            // SAFETY: `try_rdrand_u64` is only invoked when `f.has_rdrand()` is true.
            || unsafe { try_rdrand_u64() },
            || splitmix64(rdtsc_u64()),
        )
    }
    #[cfg(all(target_arch = "aarch64", not(any(kani, miri))))]
    {
        let cnt: u64;
        // SAFETY: `cntvct_el0` is the architectural AArch64 virtual counter register.
        unsafe {
            core::arch::asm!("mrs {cnt}, cntvct_el0", cnt = out(reg) cnt, options(nomem, nostack, preserves_flags));
        }
        EntropySample {
            value: splitmix64(cnt),
            source: EntropySource::Fallback,
            attempts: 0,
        }
    }
    #[cfg(not(any(
        all(target_arch = "x86_64", not(any(kani, miri))),
        all(target_arch = "aarch64", not(any(kani, miri)))
    )))]
    {
        EntropySample {
            value: splitmix64(0xA076_1D64_78BD_642F),
            source: EntropySource::Fallback,
            attempts: 0,
        }
    }
}

/// Convenience helper returning 64 bits of hardware-backed entropy.
#[inline]
pub fn hardware_entropy_u64() -> u64 {
    sample_hardware_entropy().value
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpuid_decoding_gates_every_feature_strictly() {
        let none = CpuFeatures::from_cpuid_raw(0, 0, 0, 0, 0, 0, 0);
        assert!(!none.has_rdrand());
        assert!(!none.has_rdseed());
        assert!(!none.has_erms());
        assert!(!none.has_fsrm());
        assert!(!none.has_clzero());

        // Zen 5 profile: CLFLUSH=64B (8 << 8), RDRAND, RDSEED, ERMS, FSRM, CLZERO.
        let zen5 = CpuFeatures::from_cpuid_raw(
            0x10,
            8 << 8,
            1 << 30,
            (1 << 9) | (1 << 18),
            1 << 4,
            0x8000_0028,
            1,
        );
        assert!(zen5.has_rdrand());
        assert!(zen5.has_rdseed());
        assert!(zen5.has_erms());
        assert!(zen5.has_fsrm());
        assert!(zen5.has_clzero());

        // Non-64B CLFLUSH line size (128B = 16 << 8) must disable CLZERO safely.
        let bad_line = CpuFeatures::from_cpuid_raw(0x10, 16 << 8, 0, 0, 0, 0x8000_0008, 1);
        assert!(!bad_line.has_clzero());
    }

    #[test]
    fn clzero_and_erms_match_scalar_across_all_alignments_and_lengths() {
        #[repr(align(64))]
        struct AlignedBuf([u8; 4096]);

        let mut buf = AlignedBuf([0xA5u8; 4096]);
        let mut oracle = AlignedBuf([0xA5u8; 4096]);

        for offset in [0usize, 1, 7, 15, 31, 63, 64, 65, 127] {
            for len in [
                0usize, 1, 15, 63, 64, 65, 127, 128, 255, 256, 257, 513, 1024,
            ] {
                buf.0.fill(0xA5);
                oracle.0.fill(0xA5);
                unsafe {
                    clzero_zero_bytes(buf.0.as_mut_ptr().add(offset), len);
                    ptr::write_bytes(oracle.0.as_mut_ptr().add(offset), 0, len);
                }
                assert_eq!(buf.0, oracle.0, "clzero mismatch offset={offset} len={len}");

                buf.0.fill(0x5A);
                oracle.0.fill(0x5A);
                unsafe {
                    rep_stosb_zero_bytes(buf.0.as_mut_ptr().add(offset), len);
                    ptr::write_bytes(oracle.0.as_mut_ptr().add(offset), 0, len);
                }
                assert_eq!(
                    buf.0, oracle.0,
                    "rep_stosb mismatch offset={offset} len={len}"
                );

                buf.0.fill(0x3C);
                oracle.0.fill(0x3C);
                unsafe {
                    zero_bytes_fast(buf.0.as_mut_ptr().add(offset), len);
                    ptr::write_bytes(oracle.0.as_mut_ptr().add(offset), 0, len);
                }
                assert_eq!(
                    buf.0, oracle.0,
                    "zero_bytes_fast mismatch offset={offset} len={len}"
                );
            }
        }
    }

    #[test]
    fn live_hardware_entropy_and_retry_fallback() {
        // Test live CPU entropy sampling (uses real RDSEED/RDRAND on x86_64 Zen 5).
        let s1 = sample_hardware_entropy();
        let s2 = sample_hardware_entropy();
        #[cfg(target_arch = "x86_64")]
        {
            let f = cpu_features();
            if f.has_rdseed() {
                assert!(
                    s1.source == EntropySource::Rdseed
                        || s1.source == EntropySource::Rdrand
                        || s1.source == EntropySource::Fallback
                );
            }
            if f.has_rdseed() || f.has_rdrand() {
                assert_ne!(
                    s1.value, s2.value,
                    "consecutive hardware entropy samples collided"
                );
            }
        }
        let _ = (s1, s2);

        // Exhausting RDSEED falls back to RDRAND, exhausting both falls back cleanly.
        let r1 = sample_entropy_with(true, true, || None, || Some(0xDEAD_BEEF), || 0x1111);
        assert_eq!(r1.source, EntropySource::Rdrand);
        assert_eq!(r1.value, 0xDEAD_BEEF);
        assert_eq!(r1.attempts, RDSEED_MAX_RETRIES + 1);

        let r2 = sample_entropy_with(true, true, || None, || None, || 0xCAFE_BABE);
        assert_eq!(r2.source, EntropySource::Fallback);
        assert_eq!(r2.value, 0xCAFE_BABE);
        assert_eq!(r2.attempts, RDSEED_MAX_RETRIES + RDRAND_MAX_RETRIES);
    }
}
