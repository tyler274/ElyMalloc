//! Unbounded Verus invariants for Wave 74 Track 74A (`DAB-1292`):
//! `vma-core` free-list/guard-page/alignment bounds and `elymalloc-c` C ABI
//! overflow, alignment, and poison-pointer validation.
//!
//! Zero `assume`, `admit`, `external_body`, `unsafe`, or axioms.

use vstd::prelude::*;

verus! {

pub const MAX_CABI_ALIGN: u64 = 0x4000_0000_0000_0000;
pub const MIN_GRANULE_BYTES: usize = 8;
pub const MAX_BINNED_REQUEST: usize = 524288;

pub open spec fn is_pow2_nonzero(a: u64) -> bool {
    a > 0 && (a & ((a - 1) as u64)) == 0
}

pub open spec fn guard_range_valid(offset: u64, size: u64, guard: u64, total: u64) -> bool {
    size > 0
        && offset >= guard
        && (offset as nat) + (size as nat) + (guard as nat) <= total as nat
}

pub open spec fn free_range_valid(offset: u64, size: u64, total: u64) -> bool {
    size > 0 && (offset as nat) + (size as nat) <= total as nat
}

pub open spec fn ranges_disjoint(o1: u64, s1: u64, o2: u64, s2: u64) -> bool {
    (o1 as nat) + (s1 as nat) <= (o2 as nat)
        || (o2 as nat) + (s2 as nat) <= (o1 as nat)
}

pub open spec fn calloc_no_overflow(count: nat, size: nat, max_val: nat) -> bool {
    count * size <= max_val
}

pub open spec fn cabi_ptr_plausible(addr: u64) -> bool {
    addr != 0 && addr != u64::MAX
}

pub open spec fn cabi_align_valid(align: u64) -> bool {
    align > 0 && align <= MAX_CABI_ALIGN && (align & ((align - 1) as u64)) == 0
}

pub open spec fn realloc_copy_len_spec(old_usable: u64, new_size: u64) -> u64 {
    if old_usable < new_size { old_usable } else { new_size }
}

pub proof fn proof_guard_range_no_underflow_or_overflow(offset: u64, size: u64, guard: u64, total: u64)
    requires
        guard_range_valid(offset, size, guard, total),
    ensures
        offset - guard <= offset,
        (offset as nat) + (size as nat) <= total as nat,
        (offset as nat) + (size as nat) + (guard as nat) <= total as nat,
{
}

pub proof fn proof_guard_range_zero_size_rejected(offset: u64, guard: u64, total: u64)
    ensures
        !guard_range_valid(offset, 0, guard, total),
{
}

pub proof fn proof_free_range_within_total(offset: u64, size: u64, total: u64)
    requires
        free_range_valid(offset, size, total),
    ensures
        (offset as nat) <= total as nat,
        (size as nat) <= total as nat,
        (offset as nat) + (size as nat) <= u64::MAX as nat,
{
}

pub proof fn proof_coalesced_free_preserves_total(o1: u64, s1: u64, s2: u64, total: u64)
    requires
        free_range_valid(o1, s1, total),
        (o1 as nat) + (s1 as nat) + (s2 as nat) <= total as nat,
    ensures
        (s1 as nat) + (s2 as nat) <= total as nat,
{
}

pub proof fn proof_disjoint_ranges_symmetric(o1: u64, s1: u64, o2: u64, s2: u64)
    ensures
        ranges_disjoint(o1, s1, o2, s2) <==> ranges_disjoint(o2, s2, o1, s1),
{
}

pub proof fn proof_duplicate_free_not_disjoint(offset: u64, size: u64)
    requires
        size > 0,
    ensures
        !ranges_disjoint(offset, size, offset, size),
{
}

pub proof fn proof_vma_id_increment_monotonic(id: u64)
    requires
        id < u64::MAX,
    ensures
        id + 1 > id,
{
}

pub proof fn proof_calloc_overflow_excluded(count: nat, size: nat, max_val: nat)
    ensures
        count * size > max_val ==> !calloc_no_overflow(count, size, max_val),
        calloc_no_overflow(count, size, max_val) ==> count * size <= max_val,
{
}

pub proof fn proof_calloc_zero_always_safe(x: nat, max_val: nat)
    ensures
        calloc_no_overflow(0, x, max_val),
        calloc_no_overflow(x, 0, max_val),
{
}

pub proof fn proof_cabi_ptr_rejects_null_and_poison(addr: u64)
    ensures
        addr == 0 ==> !cabi_ptr_plausible(addr),
        addr == u64::MAX ==> !cabi_ptr_plausible(addr),
{
}

pub proof fn proof_cabi_align_rejects_zero_and_msb(align: u64)
    ensures
        align == 0 ==> !cabi_align_valid(align),
        align > MAX_CABI_ALIGN ==> !cabi_align_valid(align),
{
}

pub proof fn proof_posix_memalign_exceeds_granule(align: u64)
    requires
        cabi_align_valid(align),
        align >= MIN_GRANULE_BYTES as u64,
    ensures
        align > 0,
        align >= 8,
        align <= MAX_CABI_ALIGN,
{
}

pub proof fn proof_realloc_copy_len_bounded(old_usable: u64, new_size: u64)
    ensures
        realloc_copy_len_spec(old_usable, new_size) <= old_usable,
        realloc_copy_len_spec(old_usable, new_size) <= new_size,
{
}

pub proof fn proof_binned_request_positive_bound()
    ensures
        MAX_BINNED_REQUEST > 0,
        MIN_GRANULE_BYTES == 8,
        MAX_CABI_ALIGN > 0,
{
}

} // verus!

fn main() {}
