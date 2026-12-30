-- Pure Lean 4 model of `elymalloc_core::secure` invariants (DAB-3498, M64.4).
-- Zero imports, zero `sorry`, zero `admit`, zero `axiom`, zero `native_decide`.

namespace ElyMallocSecure

def PADDING_SIZE : Nat := 8
def CANARY_FREED : Nat := 0x00DEAD00
def CANARY_MASK : Nat := 0xFFFFFE00

def encodeCanary (enc : Nat) : Nat :=
  enc &&& CANARY_MASK

def paddingDelta (blockSize userSize : Nat) : Option (Nat × Nat) :=
  if blockSize < PADDING_SIZE then
    none
  else
    let bsize := blockSize - PADDING_SIZE
    let user := if userSize < bsize then userSize else bsize
    some (user, bsize - user)

def usableSizeFromDelta (delta bsize offset : Nat) : Nat :=
  (bsize - delta) - offset

def alignUp (req align : Nat) : Nat :=
  if req % align = 0 then req else req + (align - req % align)

/-- Bit 8 is cleared by `CANARY_MASK` (`0x100 &&& 0xFFFFFE00 = 0`), matching Rust `encode_canary`. -/
theorem canary_bit8_cleared (enc : Nat) :
    Nat.testBit (encodeCanary enc) 8 = false := by
  unfold encodeCanary CANARY_MASK
  rw [Nat.testBit_and]
  have hm : Nat.testBit 0xFFFFFE00 8 = false := by decide
  rw [hm, Bool.and_false]

/-- `CANARY_FREED` has bit 8 set, so `encodeCanary enc` can never equal `CANARY_FREED`. -/
theorem canary_never_equals_freed (enc : Nat) :
    encodeCanary enc ≠ CANARY_FREED := by
  intro h
  have hbit := congrArg (fun x => Nat.testBit x 8) h
  rw [canary_bit8_cleared] at hbit
  have hf : Nat.testBit CANARY_FREED 8 = true := by decide
  rw [hf] at hbit
  exact Bool.false_ne_true hbit

/-- Normal encoded canaries clear the entire low byte (`enc & 0xFF == 0`). -/
theorem canary_low_byte_zero (enc : Nat) :
    (encodeCanary enc) &&& 0xFF = 0 := by
  unfold encodeCanary CANARY_MASK
  rw [Nat.and_assoc]
  have hm : (0xFFFFFE00 &&& 0xFF) = 0 := by decide
  rw [hm, Nat.and_zero]

/-- For every valid block (`blockSize >= PADDING_SIZE`), `user + delta == blockSize - PADDING_SIZE`. -/
theorem padding_delta_reconstructs (blockSize userSize : Nat)
    (h : PADDING_SIZE ≤ blockSize) :
    ∃ user delta, paddingDelta blockSize userSize = some (user, delta) ∧
      user + delta = blockSize - PADDING_SIZE := by
  unfold paddingDelta
  have hnot : ¬ (blockSize < PADDING_SIZE) := Nat.not_lt.mpr h
  simp only [hnot, ↓reduceIte]
  split
  · refine ⟨userSize, (blockSize - PADDING_SIZE) - userSize, rfl, ?_⟩
    omega
  · refine ⟨blockSize - PADDING_SIZE, 0, ?_, by omega⟩
    rw [Nat.sub_self]

/-- `usableSizeFromDelta` at offset 0 recovers the clamped user request size. -/
theorem usable_size_zero_offset (blockSize userSize : Nat)
    (h : PADDING_SIZE ≤ blockSize) :
    let bsize := blockSize - PADDING_SIZE
    let user := if userSize < bsize then userSize else bsize
    usableSizeFromDelta (bsize - user) bsize 0 = user := by
  dsimp [usableSizeFromDelta]
  split <;> omega

/-- `alignUp` is always >= `req`, divisible by `align`, and strictly below `req + align`. -/
theorem align_up_bounds (req align : Nat) (h : 0 < align) :
    req ≤ alignUp req align ∧
    alignUp req align % align = 0 ∧
    alignUp req align < req + align := by
  unfold alignUp
  split
  · rename_i hmod
    exact ⟨Nat.le_refl _, hmod, Nat.lt_add_of_pos_right h⟩
  · rename_i hmod
    have hlt : req % align < align := Nat.mod_lt req h
    have hpos : 0 < req % align := Nat.pos_of_ne_zero hmod
    refine ⟨by omega, ?_, by omega⟩
    have hsum : req + (align - req % align) = (req / align + 1) * align := by
      have hdm := Nat.div_add_mod req align
      rw [Nat.add_mul, Nat.one_mul, Nat.mul_comm (req / align) align]
      omega
    rw [hsum]
    exact Nat.mul_mod_left (req / align + 1) align

end ElyMallocSecure
