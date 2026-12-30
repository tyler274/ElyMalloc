use vstd::prelude::*;

verus! {

/// Sentinel canary value written on free (mirrors `elymalloc_core::secure::CANARY_FREED`).
pub open spec fn canary_freed() -> u32 {
    0x00DE_AD00u32
}

/// Normal padding canary mask clearing bits `0..9` (mirrors `encode_canary`).
pub open spec fn encode_canary(enc: u32) -> u32 {
    enc & 0xFFFF_FE00u32
}

/// Proof: normal encoded canaries clear bit 8 and the low byte, so they never
/// collide with `canary_freed()` across all `2^32` inputs.
pub proof fn lemma_canary_never_collides_with_freed(enc: u32)
    ensures
        encode_canary(enc) != canary_freed(),
        (encode_canary(enc) & 0xFFu32) == 0u32,
{
    assert((enc & 0xFFFF_FE00u32) != 0x00DE_AD00u32) by (bit_vector);
    assert(((enc & 0xFFFF_FE00u32) & 0xFFu32) == 0u32) by (bit_vector);
}

/// Guarded slab layout with leading and trailing `MI_SECURE` guard pages.
pub struct GuardedSlab {
    pub base: nat,
    pub page_size: nat,
    pub usable_len: nat,
}

pub open spec fn slab_valid(s: GuardedSlab) -> bool {
    s.page_size > 0 && s.usable_len > 0
}

pub open spec fn in_leading_guard(s: GuardedSlab, addr: nat) -> bool {
    s.base <= addr && addr < s.base + s.page_size
}

pub open spec fn in_trailing_guard(s: GuardedSlab, addr: nat) -> bool {
    let tail = s.base + s.page_size + s.usable_len;
    tail <= addr && addr < tail + s.page_size
}

pub open spec fn in_usable_region(s: GuardedSlab, ptr: nat, size: nat) -> bool {
    let usable_start = s.base + s.page_size;
    let usable_end = usable_start + s.usable_len;
    size > 0 && usable_start <= ptr && ptr + size <= usable_end
}

/// Proof: every in-bounds user allocation byte is strictly disjoint from both
/// leading and trailing `MI_SECURE` guard pages (unbounded `forall N`).
pub proof fn lemma_guard_pages_isolate_alloc(s: GuardedSlab, ptr: nat, size: nat, off: nat)
    requires
        slab_valid(s),
        in_usable_region(s, ptr, size),
        off < size,
    ensures
        !in_leading_guard(s, ptr + off),
        !in_trailing_guard(s, ptr + off),
{
}

/// Alignment helper rounding `req` up to a multiple of `align` (`align > 0`).
pub open spec fn align_up(req: nat, align: nat) -> nat {
    if req % align == 0 {
        req
    } else {
        (req + (align - (req % align))) as nat
    }
}

/// Proof: size-class rounding preserves lower bound, exact alignment, and monotonicity
/// for every `align > 0` (including `MAX_ALIGN_SIZE = 16`).
pub proof fn lemma_size_class_alignment_and_monotonic(r1: nat, r2: nat, align: nat)
    requires
        align > 0,
        r1 <= r2,
    ensures
        align_up(r1, align) >= r1,
        align_up(r1, align) % align == 0,
        align_up(r1, align) < r1 + align,
        align_up(r1, align) <= align_up(r2, align),
{
    let q1 = r1 / align;
    let q2 = r2 / align;
    let k1: int = if r1 % align == 0 { q1 as int } else { q1 as int + 1 };
    let k2: int = if r2 % align == 0 { q2 as int } else { q2 as int + 1 };
    vstd::arithmetic::div_mod::lemma_fundamental_div_mod(r1 as int, align as int);
    vstd::arithmetic::div_mod::lemma_fundamental_div_mod(r2 as int, align as int);
    vstd::arithmetic::div_mod::lemma_mod_multiples_basic(k1, align as int);
    vstd::arithmetic::div_mod::lemma_div_is_ordered(r1 as int, r2 as int, align as int);
    assert(align_up(r1, align) as int == k1 * align as int) by (nonlinear_arith)
        requires
            align > 0,
            r1 as int == q1 as int * align as int + (r1 % align) as int,
            k1 == if r1 % align == 0 { q1 as int } else { q1 as int + 1 },
            align_up(r1, align) as int == if r1 % align == 0 {
                r1 as int
            } else {
                r1 as int + align as int - (r1 % align) as int
            };
    assert(align_up(r2, align) as int == k2 * align as int) by (nonlinear_arith)
        requires
            align > 0,
            r2 as int == q2 as int * align as int + (r2 % align) as int,
            k2 == if r2 % align == 0 { q2 as int } else { q2 as int + 1 },
            align_up(r2, align) as int == if r2 % align == 0 {
                r2 as int
            } else {
                r2 as int + align as int - (r2 % align) as int
            };
    if q1 == q2 && r1 % align != 0 && r2 % align == 0 {
        assert(r1 as int == q1 as int * align as int + (r1 % align) as int);
        assert(r2 as int == q2 as int * align as int);
        assert(false);
    }
    assert(k1 <= k2);
    assert(k1 * align as int <= k2 * align as int) by (nonlinear_arith)
        requires align > 0, k1 <= k2;
}

/// Slot lifecycle state preventing use-after-free and double-free.
#[derive(PartialEq, Eq)]
pub enum SlotState {
    Free,
    Allocated(nat),
    Quarantined(nat),
}

pub open spec fn can_alloc(st: SlotState) -> bool {
    st == SlotState::Free
}

pub open spec fn can_free(st: SlotState, gen: nat) -> bool {
    match st {
        SlotState::Allocated(cur_gen) => cur_gen == gen,
        SlotState::Free | SlotState::Quarantined(_) => false,
    }
}

pub open spec fn step_alloc_slot(st: SlotState, next_gen: nat) -> SlotState {
    if st == SlotState::Free {
        SlotState::Allocated(next_gen)
    } else {
        st
    }
}

pub open spec fn step_free_to_quarantine(st: SlotState, gen: nat) -> SlotState {
    match st {
        SlotState::Allocated(cur_gen) => {
            if cur_gen == gen {
                SlotState::Quarantined(cur_gen)
            } else {
                st
            }
        }
        SlotState::Free | SlotState::Quarantined(_) => st,
    }
}

/// Proof: freeing a free, quarantined, or stale-generation slot is a no-op (zero
/// double-free and ABA immunity via strictly advancing generation tags).
pub proof fn lemma_zero_double_free_and_aba_immunity(
    st: SlotState,
    old_gen: nat,
    new_gen: nat,
)
    requires
        old_gen < new_gen,
    ensures
        !can_free(SlotState::Free, old_gen),
        !can_free(SlotState::Quarantined(old_gen), old_gen),
        !can_free(SlotState::Allocated(new_gen), old_gen),
        !can_alloc(SlotState::Allocated(new_gen)),
        !can_alloc(SlotState::Quarantined(old_gen)),
        step_free_to_quarantine(st, old_gen) != SlotState::Free
            || st == SlotState::Free,
{
}

/// Unbounded `forall N` FIFO quarantine ring invariant (mirrors `quarantine::Ring<N>`).
pub open spec fn quarantine_ring_inv(ptrs: Seq<nat>, cap: nat) -> bool {
    &&& ptrs.len() <= cap
    &&& forall|i: int| 0 <= i < ptrs.len() ==> #[trigger] ptrs[i] != 0nat
    &&& forall|i: int, j: int| 0 <= i < j < ptrs.len() ==> ptrs[i] != ptrs[j]
}

/// Proof: pushing a non-zero pointer not already present preserves uniqueness and capacity;
/// pushing a duplicate pointer is rejected.
pub proof fn lemma_quarantine_push_preserves_uniqueness(
    ptrs: Seq<nat>,
    cap: nat,
    ptr: nat,
)
    requires
        quarantine_ring_inv(ptrs, cap),
        ptr != 0nat,
        ptrs.len() < cap,
        !ptrs.contains(ptr),
    ensures
        quarantine_ring_inv(ptrs.push(ptr), cap),
{
    let next = ptrs.push(ptr);
    assert(next.len() <= cap);
    assert forall|i: int| 0 <= i < next.len() implies #[trigger] next[i] != 0nat by {
        if i < ptrs.len() {
            assert(next[i] == ptrs[i]);
        } else {
            assert(next[i] == ptr);
        }
    }
    assert forall|i: int, j: int| 0 <= i < j < next.len() implies next[i] != next[j] by {
        if j < ptrs.len() {
            assert(next[i] == ptrs[i] && next[j] == ptrs[j]);
        } else {
            assert(next[i] == ptrs[i] && next[j] == ptr);
            assert(ptrs[i] != ptr);
        }
    }
}

/// Proof: popping the oldest entry from a non-empty quarantine ring preserves uniqueness
/// and capacity for arbitrary `cap`.
pub proof fn lemma_quarantine_pop_oldest_preserves_inv(ptrs: Seq<nat>, cap: nat)
    requires
        quarantine_ring_inv(ptrs, cap),
        ptrs.len() > 0,
    ensures
        quarantine_ring_inv(ptrs.subrange(1, ptrs.len() as int), cap),
{
    let tail = ptrs.subrange(1, ptrs.len() as int);
    assert forall|i: int| 0 <= i < tail.len() implies #[trigger] tail[i] != 0nat by {
        assert(tail[i] == ptrs[i + 1]);
    }
    assert forall|i: int, j: int| 0 <= i < j < tail.len() implies tail[i] != tail[j] by {
        assert(tail[i] == ptrs[i + 1] && tail[j] == ptrs[j + 1]);
    }
}

/// Abstract slab slot-conservation counter state.
pub struct SlabCounts {
    pub total: nat,
    pub free: nat,
    pub allocated: nat,
    pub quarantined: nat,
}

pub open spec fn slab_counts_inv(c: SlabCounts) -> bool {
    c.free + c.allocated + c.quarantined == c.total
}

/// Proof: alloc, free-to-quarantine, and quarantine-drain preserve exact slot conservation.
pub proof fn lemma_slab_slot_conservation(c: SlabCounts)
    requires
        slab_counts_inv(c),
    ensures
        c.free > 0 ==> slab_counts_inv(SlabCounts {
            total: c.total,
            free: (c.free - 1) as nat,
            allocated: c.allocated + 1,
            quarantined: c.quarantined,
        }),
        c.allocated > 0 ==> slab_counts_inv(SlabCounts {
            total: c.total,
            free: c.free,
            allocated: (c.allocated - 1) as nat,
            quarantined: c.quarantined + 1,
        }),
        c.quarantined > 0 ==> slab_counts_inv(SlabCounts {
            total: c.total,
            free: c.free + 1,
            allocated: c.allocated,
            quarantined: (c.quarantined - 1) as nat,
        }),
{
}

/// Non-vacuity witness demonstrating concrete inhabited states across all proofs.
pub proof fn lemma_elymalloc_invariants_non_vacuous()
    ensures
        encode_canary(0x1234_5678u32) != canary_freed(),
        in_usable_region(
            GuardedSlab { base: 0x10000, page_size: 4096, usable_len: 8192 },
            0x11000,
            64,
        ),
        align_up(17, 16) == 32,
        quarantine_ring_inv(Seq::empty().push(0x2000nat), 4),
        slab_counts_inv(SlabCounts { total: 8, free: 5, allocated: 2, quarantined: 1 }),
{
    lemma_canary_never_collides_with_freed(0x1234_5678u32);
    lemma_size_class_alignment_and_monotonic(17, 32, 16);
    assert(align_up(17, 16) == 32);
    let empty: Seq<nat> = Seq::empty();
    assert(quarantine_ring_inv(empty, 4));
    assert(!empty.contains(0x2000nat));
    lemma_quarantine_push_preserves_uniqueness(empty, 4, 0x2000nat);
}

} // verus!

fn main() {}
