//! Pure-safe C ABI input validators for `elymalloc-c` (`DAB-1292`).
//!
//! Guards `calloc`, `realloc`, `aligned_alloc`, `posix_memalign`, and
//! `*_aligned_at` entry points against integer overflow, non-power-of-two or
//! wrap-inducing alignments, misaligned pointers, and all-ones poison values.

/// Maximum alignment accepted across C ABI entry points so `align_up` cannot wrap.
pub const MAX_CABI_ALIGN: usize = 1usize << (usize::BITS - 2);

/// Checked `count * size` byte count for `calloc` / `reallocarray` APIs.
#[inline]
#[must_use]
pub const fn checked_calloc_size(count: usize, size: usize) -> Option<usize> {
    count.checked_mul(size)
}

/// Validates a non-zero power-of-two alignment bounded by [`MAX_CABI_ALIGN`].
#[inline]
#[must_use]
pub const fn is_valid_cabi_alignment(align: usize) -> bool {
    align != 0 && align.is_power_of_two() && align <= MAX_CABI_ALIGN
}

/// Validates POSIX `posix_memalign` alignment (power-of-two, `>= sizeof(usize)`).
#[inline]
#[must_use]
pub const fn is_valid_posix_memalign(align: usize) -> bool {
    is_valid_cabi_alignment(align) && align >= core::mem::size_of::<usize>()
}

/// Rejects null and all-ones poison addresses passed to C ABI dealloc/realloc paths.
#[inline]
#[must_use]
pub const fn is_plausible_ptr_addr(addr: usize) -> bool {
    addr != 0 && addr != usize::MAX
}

/// Validates that a non-null, non-poison address satisfies `align`.
#[inline]
#[must_use]
pub const fn is_valid_ptr_alignment(addr: usize, align: usize) -> bool {
    is_plausible_ptr_addr(addr) && is_valid_cabi_alignment(align) && addr % align == 0
}

/// Validates `(addr + offset) % align == 0` without overflow.
#[inline]
#[must_use]
pub const fn is_valid_aligned_at(addr: usize, align: usize, offset: usize) -> bool {
    if !is_plausible_ptr_addr(addr) || !is_valid_cabi_alignment(align) {
        return false;
    }
    match addr.checked_add(offset % align) {
        Some(shifted) => shifted % align == 0,
        None => false,
    }
}

/// Computes the safe copy prefix for `realloc`, rejecting `usize::MAX` poison values.
#[inline]
#[must_use]
pub const fn checked_realloc_copy_len(old_usable: usize, new_size: usize) -> Option<usize> {
    if old_usable == usize::MAX || new_size == usize::MAX {
        return None;
    }
    Some(if old_usable < new_size {
        old_usable
    } else {
        new_size
    })
}

/// Returns `true` when `sym` is safe to export from a global `LD_PRELOAD` /
/// `ld-nix.so.preload` allocator DSO (`preload-only` feature, `DAB-766`).
///
/// Rejects heap-touching `mi_*` symbols so preloading never hijacks
/// `mi_malloc_small` / `mi_malloc` calls from `DT_SYMBOLIC` shared objects
/// that statically embed their own copy of C `mimalloc` (which otherwise
/// cross-frees into the embedded copy and traps with `SIGFPE` / `FPE_INTDIV`).
/// Read-only version queries (`mi_version`, `elymalloc_abi_version`) are
/// exported unconditionally (`DAB-3686`) and never touch heap state.
#[cfg_attr(not(any(test, kani)), allow(dead_code))]
#[inline]
#[must_use]
pub fn is_preload_safe_export(sym: &[u8]) -> bool {
    if sym.is_empty() {
        return false;
    }
    if sym == b"mi_version" || sym == b"elymalloc_abi_version" {
        return true;
    }
    if sym.len() >= 3 && sym[0] == b'm' && sym[1] == b'i' && sym[2] == b'_' {
        return false;
    }
    if sym.len() >= 2 && sym[0] == b'_' && sym[1] == b'Z' {
        return true;
    }
    matches!(
        sym,
        b"malloc"
            | b"calloc"
            | b"realloc"
            | b"free"
            | b"free_sized"
            | b"free_aligned_sized"
            | b"malloc_size"
            | b"malloc_usable_size"
            | b"malloc_good_size"
            | b"posix_memalign"
            | b"aligned_alloc"
            | b"memalign"
            | b"valloc"
            | b"pvalloc"
            | b"cfree"
            | b"_aligned_malloc"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cabi_validators_reject_overflow_bad_align_and_poison() {
        assert_eq!(checked_calloc_size(usize::MAX, 2), None);
        assert_eq!(checked_calloc_size(8, 16), Some(128));

        assert!(!is_valid_cabi_alignment(0));
        assert!(!is_valid_cabi_alignment(3));
        assert!(!is_valid_cabi_alignment(1usize << (usize::BITS - 1)));
        assert!(is_valid_cabi_alignment(16));
        assert!(is_valid_cabi_alignment(MAX_CABI_ALIGN));

        assert!(!is_valid_posix_memalign(4));
        assert!(is_valid_posix_memalign(core::mem::size_of::<usize>()));

        assert!(!is_plausible_ptr_addr(0));
        assert!(!is_plausible_ptr_addr(usize::MAX));
        assert!(!is_valid_ptr_alignment(0x1004, 16));
        assert!(is_valid_ptr_alignment(0x1010, 16));

        assert!(is_valid_aligned_at(0x100C, 16, 4));
        assert!(!is_valid_aligned_at(0x100C, 16, 8));
        assert!(!is_valid_aligned_at(0x100C, 3, 0));
        assert!(!is_valid_aligned_at(usize::MAX, 16, 0));

        assert_eq!(checked_realloc_copy_len(usize::MAX, 16), None);
        assert_eq!(checked_realloc_copy_len(16, usize::MAX), None);
        assert_eq!(checked_realloc_copy_len(32, 16), Some(16));
        assert_eq!(checked_realloc_copy_len(16, 32), Some(16));
    }

    #[test]
    fn preload_export_filter_blocks_mi_prefix() {
        assert!(is_preload_safe_export(b"malloc"));
        assert!(is_preload_safe_export(b"free"));
        assert!(is_preload_safe_export(b"calloc"));
        assert!(is_preload_safe_export(b"realloc"));
        assert!(is_preload_safe_export(b"posix_memalign"));
        assert!(is_preload_safe_export(b"mi_version"));
        assert!(is_preload_safe_export(b"elymalloc_abi_version"));
        assert!(is_preload_safe_export(b"_Znwm"));
        assert!(is_preload_safe_export(b"_ZdlPv"));
        assert!(!is_preload_safe_export(b""));
        assert!(!is_preload_safe_export(b"mi_malloc"));
        assert!(!is_preload_safe_export(b"mi_malloc_small"));
        assert!(!is_preload_safe_export(b"mi_free"));
        assert!(!is_preload_safe_export(b"mi_free_small"));
        assert!(!is_preload_safe_export(b"mi_heap_malloc_small"));
        assert!(!is_preload_safe_export(b"unknown_symbol"));
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn kani_checked_calloc_size_exact_or_overflow() {
        // Bounded symbolic inputs keep CBMC's multiplier tractable without
        // kani::assume; extremal 64-bit overflow boundaries are checked directly.
        let count: u32 = kani::any();
        let size: u32 = kani::any();
        let got = checked_calloc_size(count as usize, size as usize);
        assert!(got == Some((count as usize) * (size as usize)));

        assert!(checked_calloc_size(usize::MAX, 2).is_none());
        assert!(checked_calloc_size(2, usize::MAX).is_none());
        assert!(
            checked_calloc_size(1usize << (usize::BITS / 2), 1usize << (usize::BITS / 2)).is_none()
        );
        assert!(checked_calloc_size(usize::MAX, 0) == Some(0));
        assert!(checked_calloc_size(0, usize::MAX) == Some(0));
        assert!(checked_calloc_size(usize::MAX, 1) == Some(usize::MAX));
    }

    #[kani::proof]
    fn kani_cabi_alignment_and_posix_memalign_bounds() {
        let align: usize = kani::any();
        if is_valid_cabi_alignment(align) {
            assert!(align != 0);
            assert!(align.is_power_of_two());
            assert!(align <= MAX_CABI_ALIGN);
        }
        if is_valid_posix_memalign(align) {
            assert!(align >= core::mem::size_of::<usize>());
            assert!(is_valid_cabi_alignment(align));
        }
    }

    #[kani::proof]
    fn kani_cabi_ptr_and_aligned_at_bounds() {
        let addr: usize = kani::any();
        let align: usize = kani::any();
        let offset: usize = kani::any();
        if is_valid_ptr_alignment(addr, align) {
            assert!(addr != 0 && addr != usize::MAX);
            assert!(align.is_power_of_two() && align <= MAX_CABI_ALIGN);
            assert_eq!(addr % align, 0);
        }
        if is_valid_aligned_at(addr, align, offset) {
            assert!(addr != 0 && addr != usize::MAX);
            assert!(align.is_power_of_two() && align <= MAX_CABI_ALIGN);
        }
    }

    #[kani::proof]
    fn kani_checked_realloc_copy_len_bounded() {
        let old_usable: usize = kani::any();
        let new_size: usize = kani::any();
        match checked_realloc_copy_len(old_usable, new_size) {
            Some(n) => {
                assert!(old_usable != usize::MAX && new_size != usize::MAX);
                assert!(n <= old_usable && n <= new_size);
            }
            None => {
                assert!(old_usable == usize::MAX || new_size == usize::MAX);
            }
        }
    }

    #[kani::proof]
    fn kani_preload_export_never_allows_mi_prefix() {
        assert!(is_preload_safe_export(b"mi_version"));
        assert!(is_preload_safe_export(b"elymalloc_abi_version"));
        let tail: [u8; 4] = kani::any();
        let sym = [b'm', b'i', b'_', tail[0], tail[1], tail[2], tail[3]];
        assert!(!is_preload_safe_export(&sym));
        let tail10: [u8; 7] = kani::any();
        let sym10 = [
            b'm', b'i', b'_', tail10[0], tail10[1], tail10[2], tail10[3], tail10[4], tail10[5],
            tail10[6],
        ];
        if sym10 != *b"mi_version" {
            assert!(!is_preload_safe_export(&sym10));
        }
        assert!(!is_preload_safe_export(b""));
        assert!(!is_preload_safe_export(b"mi_"));
    }
}
