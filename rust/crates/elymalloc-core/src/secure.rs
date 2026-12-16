//! Pure-safe `MI_SECURE` cryptographic free-list, canary/delta padding, and
//! sampled object-guard logic (`0` `unsafe`, `#![no_std]`).
//!
//! Extracted from `page.rs` and `heap.rs` (`M9.1` Framekernel TCB
//! minimization) so all security-critical encoding, decoding, and sampling
//! arithmetic is verified without `unsafe` and shared across `page`, `heap`,
//! Kani proofs, and host tests.

use crate::{PADDING_SIZE, PTR_SIZE};

/// Sentinel written into `Padding::canary` on free (bit 8 set; normal canaries
/// clear the lowest 9 bits so they can never collide with this value).
pub const CANARY_FREED: u32 = 0x00DEAD00;

/// Bitwise rotate-left on `usize` masked to `usize::BITS`.
#[inline]
pub const fn rotl(x: usize, k: usize) -> usize {
    x.rotate_left((k & (usize::BITS as usize - 1)) as u32)
}

/// Bitwise rotate-right on `usize` masked to `usize::BITS`.
#[inline]
pub const fn rotr(x: usize, k: usize) -> usize {
    x.rotate_right((k & (usize::BITS as usize - 1)) as u32)
}

/// Encode a pointer address into the free-list `next` field (C `mi_ptr_encode`).
///
/// `null` is represented as the page address (`addr == page_addr`), not `0`,
/// so the encoded sentinel is not `(key2 <<< key1) + key1`.
#[inline]
pub const fn encode_addr(key1: usize, key2: usize, addr: usize) -> usize {
    rotl(addr ^ key2, key1).wrapping_add(key1)
}

/// Inverse of [`encode_addr`].
#[inline]
pub const fn decode_addr(key1: usize, key2: usize, enc: usize) -> usize {
    rotr(enc.wrapping_sub(key1), key1) ^ key2
}

/// Truncate an encoded pointer to the padding canary (lowest 9 bits cleared so
/// the low byte is `0` — Graphene-style C-string overflow — and bit 8 cannot
/// match [`CANARY_FREED`]).
#[inline]
pub const fn encode_canary(enc: u32) -> u32 {
    enc & 0xFFFF_FE00
}

/// Compute the expected padding canary for `(key1, key2, block_addr)`.
#[cfg_attr(not(any(test, kani)), allow(dead_code))]
#[inline]
pub const fn block_canary(key1: usize, key2: usize, block_addr: usize) -> u32 {
    encode_canary(encode_addr(key1, key2, block_addr) as u32)
}

/// `malloc(0)` still needs a non-zero block; C treats `0` as one word.
#[inline]
pub const fn request_size(size: usize) -> usize {
    if size == 0 {
        PTR_SIZE
    } else {
        size
    }
}

/// Size class payload including the 8-byte `{canary, delta}` trailer.
#[inline]
pub const fn padded_need(size: usize) -> usize {
    request_size(size).saturating_add(PADDING_SIZE)
}

/// Compute `(user_clamped, delta)` for a block of `block_size` bytes.
///
/// Returns `None` if `block_size < PADDING_SIZE`.
#[inline]
pub const fn padding_delta(block_size: usize, user_size: usize) -> Option<(usize, usize)> {
    if block_size < PADDING_SIZE {
        return None;
    }
    let bsize = block_size - PADDING_SIZE;
    let user = if user_size < bsize { user_size } else { bsize };
    Some((user, bsize - user))
}

/// Validate `{canary, delta}` trailer fields against `expected_canary` and
/// `block_size`. Returns `Some((delta, bsize))` if valid.
#[inline]
pub const fn decode_padding_fields(
    block_size: usize,
    actual_canary: u32,
    expected_canary: u32,
    delta: u32,
) -> Option<(usize, usize)> {
    if block_size < PADDING_SIZE {
        return None;
    }
    let bsize = block_size - PADDING_SIZE;
    let d = delta as usize;
    if actual_canary == expected_canary && d <= bsize {
        Some((d, bsize))
    } else {
        None
    }
}

/// Compute byte-precise usable size from `(delta, bsize)` and interior
/// `offset` within the block.
#[cfg_attr(not(any(test, kani)), allow(dead_code))]
#[inline]
pub const fn usable_size_from_delta(delta: usize, bsize: usize, offset: usize) -> usize {
    bsize.saturating_sub(delta).saturating_sub(offset)
}

/// True if `newsize` fits inside a block of `block_size` bytes without
/// moving to a larger size class.
#[cfg_attr(not(any(test, kani)), allow(dead_code))]
#[inline]
pub const fn realloc_fits_in_place(block_size: usize, newsize: usize) -> bool {
    if newsize == 0 || block_size < PADDING_SIZE {
        return false;
    }
    let bsize = block_size - PADDING_SIZE;
    request_size(newsize) <= bsize
}

/// Deterministic index hash used to permute free-list order (`MI_SECURE>=2`).
#[inline]
pub const fn shuffle_usize(x: usize) -> usize {
    x.wrapping_mul(0x9E37_79B9_7F4A_7C15u64 as usize)
        .rotate_left(13)
        ^ (x >> 7)
}

/// Pure-safe state machine for sampled object guard pages
/// (`mi_theap_guarded_set_sample_rate` / `mi_theap_guarded_set_size_bound`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GuardedSampler {
    pub sample_rate: usize,
    pub seed: usize,
    pub sample_count: usize,
    pub min_size: usize,
    pub max_size: usize,
}

impl GuardedSampler {
    /// Disabled sampler (default).
    pub const DISABLED: Self = Self {
        sample_rate: 0,
        seed: 0,
        sample_count: 0,
        min_size: 0,
        max_size: usize::MAX,
    };

    /// Configure sampling rate and PRNG seed.
    #[inline]
    pub fn set_sample_rate(&mut self, sample_rate: usize, seed: usize) {
        self.sample_rate = sample_rate;
        self.seed = seed;
        self.sample_count = if sample_rate > 1 {
            (seed % sample_rate) + 1
        } else {
            sample_rate
        };
    }

    /// Configure inclusive `[min_size, max_size]` object-size filter.
    #[inline]
    pub fn set_size_bound(&mut self, min: usize, max: usize) {
        self.min_size = min;
        self.max_size = if min > max { min } else { max };
    }

    /// Advance the sampler for an allocation of `size` bytes; returns `true`
    /// when this allocation should be placed in a guarded page.
    #[inline]
    pub fn should_guard(&mut self, size: usize) -> bool {
        let count = self.sample_count.wrapping_sub(1);
        if count != 0 {
            self.sample_count = count;
            return false;
        }
        let rate = self.sample_rate;
        if rate == 0 {
            return false;
        }
        if size >= self.min_size && size <= self.max_size {
            self.sample_count = rate;
            true
        } else {
            self.sample_count = 1;
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_decode_and_canary_roundtrip() {
        let k1 = 0x1357_9BDF_2468_ACE1u64 as usize;
        let k2 = 0xCAFE_BABE_DEAD_BEEFu64 as usize;
        let addr = 0x0000_7FFF_1234_5670usize;
        let enc = encode_addr(k1, k2, addr);
        assert_eq!(decode_addr(k1, k2, enc), addr);

        let c = block_canary(k1, k2, addr);
        assert_eq!(c & 0x1FF, 0);
        assert_ne!(c, CANARY_FREED);
    }

    #[test]
    fn padding_codec_and_guarded_sampler() {
        let (user, delta) = padding_delta(64, 40).unwrap();
        assert_eq!(user, 40);
        assert_eq!(delta, 16);
        assert_eq!(
            decode_padding_fields(64, 0x1200, 0x1200, delta as u32),
            Some((16, 56))
        );
        assert_eq!(decode_padding_fields(64, CANARY_FREED, 0x1200, 16), None);
        assert_eq!(usable_size_from_delta(16, 56, 0), 40);
        assert_eq!(usable_size_from_delta(16, 56, 8), 32);
        assert!(realloc_fits_in_place(64, 56));
        assert!(!realloc_fits_in_place(64, 57));

        let mut s = GuardedSampler::DISABLED;
        assert!(!s.should_guard(64));
        s.set_sample_rate(2, 1);
        s.set_size_bound(16, 128);
        assert!(!s.should_guard(8));
        assert!(!s.should_guard(256));
        assert!(s.should_guard(64));
    }
}
