-- Pure Lean 4 model of `elymalloc_core::arena::ArenaQuota` and hard-RT
-- deterministic slab invariants (`DAB-3498`, `DAB-3686`).
-- Zero imports, zero `sorry`, zero `admit`, zero `axiom`, zero `native_decide`.

namespace ElyMallocRtQuota

def MAX_DETERMINISTIC_PAGES : Nat := 4

structure QuotaState where
  maxBytes : Nat
  liveBytes : Nat
  peakBytes : Nat
  allocCount : Nat
  rejections : Nat
deriving Repr, DecidableEq

def QuotaInv (s : QuotaState) : Prop :=
  s.liveBytes ≤ s.maxBytes ∧
  s.peakBytes ≤ s.maxBytes ∧
  s.liveBytes ≤ s.peakBytes

def QuotaState.init (maxBytes : Nat) : QuotaState :=
  { maxBytes := maxBytes, liveBytes := 0, peakBytes := 0, allocCount := 0, rejections := 0 }

def tryCharge (s : QuotaState) (bytes : Nat) : Bool × QuotaState :=
  let next := s.liveBytes + bytes
  if next > s.maxBytes then
    (false, { s with rejections := s.rejections + 1 })
  else
    let newPeak := if next > s.peakBytes then next else s.peakBytes
    (true, { s with liveBytes := next, peakBytes := newPeak, allocCount := s.allocCount + 1 })

def releaseChecked (s : QuotaState) (bytes : Nat) : Nat × QuotaState :=
  let delta := if bytes ≤ s.liveBytes then bytes else s.liveBytes
  (delta, { s with liveBytes := s.liveBytes - delta })

def rollbackCharge (s : QuotaState) (bytes : Nat) (countRejection : Bool) : Nat × QuotaState :=
  let (delta, s1) := releaseChecked s bytes
  let rej := if countRejection then s1.rejections + 1 else s1.rejections
  (delta, { s1 with rejections := rej })

theorem quota_init_inv (maxBytes : Nat) :
    QuotaInv (QuotaState.init maxBytes) := by
  unfold QuotaInv QuotaState.init
  exact ⟨Nat.zero_le _, Nat.zero_le _, Nat.zero_le _⟩

theorem try_charge_preserves_inv (s : QuotaState) (bytes : Nat) (h : QuotaInv s) :
    QuotaInv (tryCharge s bytes).2 := by
  rcases h with ⟨hlive, hpeak, hle⟩
  unfold tryCharge QuotaInv
  dsimp only
  split
  · exact ⟨hlive, hpeak, hle⟩
  · rename_i hnot
    have hnext : s.liveBytes + bytes ≤ s.maxBytes := Nat.le_of_not_gt hnot
    dsimp only
    split <;> refine ⟨hnext, ?_, ?_⟩ <;> omega

theorem try_charge_exceed_rejects_and_preserves_live (s : QuotaState) (bytes : Nat)
    (h : s.liveBytes + bytes > s.maxBytes) :
    let (ok, s') := tryCharge s bytes
    ok = false ∧
    s'.liveBytes = s.liveBytes ∧
    s'.peakBytes = s.peakBytes ∧
    s'.allocCount = s.allocCount ∧
    s'.rejections = s.rejections + 1 := by
  unfold tryCharge
  simp [h]

theorem try_charge_peak_monotone (s : QuotaState) (bytes : Nat) :
    s.peakBytes ≤ (tryCharge s bytes).2.peakBytes := by
  unfold tryCharge
  dsimp only
  split
  · exact Nat.le_refl _
  · dsimp only
    split <;> omega

theorem release_checked_preserves_inv_and_exact_delta
    (s : QuotaState) (bytes : Nat) (h : QuotaInv s) :
    let (delta, s') := releaseChecked s bytes
    QuotaInv s' ∧
    delta ≤ bytes ∧
    delta ≤ s.liveBytes ∧
    s'.liveBytes + delta = s.liveBytes := by
  rcases h with ⟨hlive, hpeak, hle⟩
  unfold releaseChecked QuotaInv
  dsimp
  split <;> refine ⟨⟨?_, hpeak, ?_⟩, ?_, ?_, ?_⟩ <;> omega

theorem rollback_charge_preserves_inv
    (s : QuotaState) (bytes : Nat) (countRejection : Bool) (h : QuotaInv s) :
    QuotaInv (rollbackCharge s bytes countRejection).2 := by
  have hr := (release_checked_preserves_inv_and_exact_delta s bytes h).1
  unfold rollbackCharge
  rcases hr with ⟨hlive, hpeak, hle⟩
  exact ⟨hlive, hpeak, hle⟩

structure SlabModel where
  quota : QuotaState
  blockSize : Nat
  capacity : Nat
  freeSlots : Nat
  backendAllocCalls : Nat
deriving Repr, DecidableEq

def SlabInv (m : SlabModel) : Prop :=
  QuotaInv m.quota ∧
  m.backendAllocCalls = 0 ∧
  m.freeSlots ≤ m.capacity ∧
  m.quota.liveBytes = (m.capacity - m.freeSlots) * m.blockSize

def slabTryAlloc (m : SlabModel) : Bool × SlabModel :=
  let (ok, q1) := tryCharge m.quota m.blockSize
  if !ok then
    (false, { m with quota := q1 })
  else if m.freeSlots = 0 then
    let (_, q2) := rollbackCharge q1 m.blockSize true
    (false, { m with quota := q2 })
  else
    (true, { m with quota := q1, freeSlots := m.freeSlots - 1 })

def slabFree (m : SlabModel) : Bool × SlabModel :=
  if m.freeSlots ≥ m.capacity then
    (false, m)
  else
    let (_, q1) := releaseChecked m.quota m.blockSize
    (true, { m with quota := q1, freeSlots := m.freeSlots + 1 })

theorem slab_try_alloc_preserves_inv (m : SlabModel) (h : SlabInv m) :
    SlabInv (slabTryAlloc m).2 := by
  rcases h with ⟨hq, hback, hfree, hlive⟩
  unfold slabTryAlloc SlabInv
  cases hc : tryCharge m.quota m.blockSize with
  | mk ok q1 =>
    have hq1 : QuotaInv q1 := by
      have hp := try_charge_preserves_inv m.quota m.blockSize hq
      simpa [hc] using hp
    dsimp
    cases ok with
    | false =>
      have heq : q1.liveBytes = m.quota.liveBytes := by
        unfold tryCharge at hc
        dsimp only at hc
        split at hc
        · injection hc with _ hstate
          rw [← hstate]
        · injection hc with hbool _
          contradiction
      simp only [Bool.not_false, ↓reduceIte]
      exact ⟨hq1, hback, hfree, by rw [heq, hlive]⟩
    | true =>
      have hinc : q1.liveBytes = m.quota.liveBytes + m.blockSize := by
        unfold tryCharge at hc
        dsimp only at hc
        split at hc
        · injection hc with hbool _
          contradiction
        · injection hc with _ hstate
          rw [← hstate]
      simp only [Bool.not_true, Bool.false_eq_true, ↓reduceIte]
      split
      · rename_i hz
        have hrb := rollback_charge_preserves_inv q1 m.blockSize true hq1
        have hdelta : (rollbackCharge q1 m.blockSize true).2.liveBytes = m.quota.liveBytes := by
          unfold rollbackCharge releaseChecked
          dsimp only
          rw [hinc]
          have hle_b : m.blockSize ≤ m.quota.liveBytes + m.blockSize := Nat.le_add_left _ _
          simp only [hle_b, ↓reduceIte]
          omega
        exact ⟨hrb, hback, hfree, by rw [hdelta, hlive]⟩
      · rename_i hne
        have hpos : 0 < m.freeSlots := Nat.pos_of_ne_zero hne
        have hsub : m.capacity - (m.freeSlots - 1) = (m.capacity - m.freeSlots) + 1 := by omega
        dsimp only
        refine ⟨hq1, hback, by omega, ?_⟩
        rw [hinc, hlive, hsub, Nat.add_mul, Nat.one_mul]

theorem slab_free_preserves_inv (m : SlabModel) (h : SlabInv m) :
    SlabInv (slabFree m).2 := by
  rcases h with ⟨hq, hback, hfree, hlive⟩
  unfold slabFree SlabInv
  split
  · exact ⟨hq, hback, hfree, hlive⟩
  · rename_i hnot
    have hlt : m.freeSlots < m.capacity := Nat.lt_of_not_ge hnot
    have hr := release_checked_preserves_inv_and_exact_delta m.quota m.blockSize hq
    have hdiff : m.capacity - m.freeSlots = (m.capacity - (m.freeSlots + 1)) + 1 := by omega
    have hge : m.blockSize ≤ m.quota.liveBytes := by
      rw [hlive, hdiff, Nat.add_mul, Nat.one_mul]
      omega
    dsimp only
    have hq1_live : (releaseChecked m.quota m.blockSize).2.liveBytes =
        (m.capacity - (m.freeSlots + 1)) * m.blockSize := by
      unfold releaseChecked
      dsimp only
      simp only [hge, ↓reduceIte]
      rw [hlive, hdiff, Nat.add_mul, Nat.one_mul]
      omega
    exact ⟨hr.1, hback, by omega, hq1_live⟩

end ElyMallocRtQuota
