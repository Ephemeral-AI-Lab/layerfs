/-
  Accounting and value proofs for the LayerFS delta-chain memo.

  Source:
  - `core/crates/layerfs-storage/src/encoding/pool/memo.rs`:
    `ENTRY_CHARGE = 160`, `Known { depth, canonical, encoded, highest_pack }`,
    and the two-generation `ChainMemo` (`young`/`old`, rotation when the young
    generation would pass `limit / 2`, admission only for elements at most
    `limit / 2` bytes and not already in `young`).
  - `core/crates/layerfs-storage/src/encoding/pool/read.rs` and
    `program_page.rs`: a memo hit stops a walk at an element whose stored chain
    facts replace the walk below it, and the depth check is
    `chain.len() + held.depth <= cap`.
  - `core/crates/layerfs-content/src/policy.rs`:
    `MAXIMUM_DELTA_MAX_DEPTH = 50`; storage default metadata cap is 8.

  A chain from its root down to its base is a root-first list of elements; the
  last element is the FULL base and has depth 0. `factsOf` folds from the
  base upward exactly as `rebuild`/`reconstruct_branch` do.
-/
import FlowLean

namespace CoreProofs.DeltaChain

/-- Exact chain facts a full walk measures below one element (and the element). -/
structure Facts where
  depth : Nat
  canonical : Nat
  encoded : Nat
  highestPack : Nat
  deriving Repr, DecidableEq

/-- One chain element: its pack and its own canonical/record byte lengths. -/
structure Element where
  packId : Nat
  canonical : Nat
  encoded : Nat
  deriving Repr, DecidableEq

/-- Extend the chain facts of a base chain by one delta element on top. -/
def extend (e : Element) (f : Facts) : Facts :=
  { depth := f.depth + 1
    canonical := e.canonical + f.canonical
    encoded := e.encoded + f.encoded
    highestPack := max e.packId f.highestPack }

/-- Exact facts of a nonempty root-first chain (last element is the FULL base). -/
def factsOf : List Element → Facts
  | [] => { depth := 0, canonical := 0, encoded := 0, highestPack := 0 }
  | [e] =>
      { depth := 0
        canonical := e.canonical
        encoded := e.encoded
        highestPack := e.packId }
  | e :: rest => extend e (factsOf rest)

/-- Facts reported by a walk that stopped at a memo hit after walking `path`. -/
def walkResult (path : List Element) (held : Facts) : Facts :=
  path.foldr extend held

theorem factsOf_cons_of_nonempty (e : Element) (rest : List Element)
    (hne : rest ≠ []) :
    factsOf (e :: rest) = extend e (factsOf rest) := by
  cases rest with
  | nil => exact absurd rfl hne
  | cons b bs =>
      cases bs with
      | nil => rfl
      | cons c cs => rfl

theorem factsOf_append_extend (path below : List Element) (hne : below ≠ []) :
    factsOf (path ++ below) = path.foldr extend (factsOf below) := by
  induction path with
  | nil => simp
  | cons e rest ih =>
      have htail : rest ++ below ≠ [] := by
        simp [List.append_eq_nil_iff, hne]
      rw [List.cons_append]
      rw [factsOf_cons_of_nonempty e (rest ++ below) htail]
      rw [ih]
      rfl

/-- (a) Inductive soundness of a memoized walk: if the memo entry at the first
    hit equals the exact full-walk facts of the real chain below that element,
    then stopping there reports exactly the facts of the complete chain. -/
theorem memoize_walk_exact (path below : List Element) (hne : below ≠ [])
    (held : Facts) (hsound : held = factsOf below) :
    walkResult path held = factsOf (path ++ below) := by
  unfold walkResult
  rw [hsound]
  exact (factsOf_append_extend path below hne).symm

theorem foldr_extend_depth (path : List Element) (f : Facts) :
    (path.foldr extend f).depth = path.length + f.depth := by
  induction path with
  | nil => simp
  | cons e rest ih =>
      simp only [List.foldr_cons, extend, ih, List.length_cons]
      omega

theorem factsOf_depth (l : List Element) (hne : l ≠ []) :
    (factsOf l).depth = l.length - 1 := by
  match l with
  | [] => exact absurd rfl hne
  | [e] => simp [factsOf]
  | e :: b :: bs =>
      rw [factsOf_cons_of_nonempty e (b :: bs) (by simp)]
      simp only [extend]
      have ih := factsOf_depth (b :: bs) (by simp)
      simp only [List.length_cons] at ih ⊢
      omega

/-- (b) Depth-cap preservation. Under sound memo admission, accepting a memo hit
    with `path.length + held.depth <= cap` (the check in `rebuild` and
    `reconstruct_branch`) guarantees the true chain depth is at most `cap`. -/
theorem memoized_depth_cap (path below : List Element) (hne : below ≠ [])
    (held : Facts) (hsound : held = factsOf below) (cap : Nat)
    (hadmit : path.length + held.depth ≤ cap) :
    (factsOf (path ++ below)).depth ≤ cap := by
  rw [← memoize_walk_exact path below hne held hsound]
  unfold walkResult
  rw [foldr_extend_depth]
  exact hadmit

/-- The exact depth a full walk would measure equals the walk length plus the
    memo entry's depth when the entry is sound. -/
theorem memo_hit_depth_exact (path below : List Element) (hne : below ≠ [])
    (held : Facts) (hsound : held = factsOf below) :
    (factsOf (path ++ below)).depth = path.length + held.depth := by
  rw [← memoize_walk_exact path below hne held hsound]
  unfold walkResult
  exact foldr_extend_depth path held

/-- (c) Constructive characterization of #1535. An unchecked memo entry whose
    stored depth is short (`storedDepth < trueDepth`) lets a single writer admit
    a new delta whose apparent depth `storedDepth + 1` fits the cap while the
    true chain depth `trueDepth + 1` exceeds it. -/
theorem undercount_can_exceed_cap
    (storedDepth trueDepth cap : Nat)
    (_hshort : storedDepth < trueDepth)
    (hadmit : storedDepth + 1 ≤ cap)
    (hcap : cap ≤ trueDepth) :
    storedDepth + 1 ≤ cap ∧ trueDepth + 1 > cap := by
  omega

/-- Explicit witness at the storage default metadata cap (`cap = 8`): an entry
    stored as depth 7 while the true depth is 8 admits a child at apparent
    depth 8, whose true depth is 9 and is refused by every reader. -/
theorem undercount_witness_default_cap :
    (7 : Nat) + 1 ≤ 8 ∧ (7 : Nat) < 8 ∧ (8 : Nat) + 1 > 8 := by
  decide +kernel

/-- A second independent count (the precondition that closes #1535): when the
    new entry's depth is checked against the counted depth of its chain, the
    admitted child's true depth still fits the cap. -/
theorem second_count_closes_gap
    (storedDepth countedDepth trueDepth cap : Nat)
    (hsecond : storedDepth = countedDepth)
    (hcounted : countedDepth = trueDepth)
    (hadmit : storedDepth + 1 ≤ cap) :
    trueDepth + 1 ≤ cap ∧ storedDepth = trueDepth := by
  omega

/-- Full-facts re-verification precondition: a memo entry whose whole tuple is
    re-checked against the true chain below it preserves the depth cap. -/
theorem reverified_entry_preserves_cap
    (held : Facts) (below : List Element)
    (_hne : below ≠ []) (hcheck : held = factsOf below) (cap : Nat)
    (hadmit : held.depth + 1 ≤ cap) :
    (factsOf below).depth + 1 ≤ cap := by
  rw [← hcheck]
  exact hadmit

/-! ### (d) Two-generation memo byte bound (`memo.rs`) -/

/-- Per-entry fixed charge from `encoding/pool/memo.rs`. -/
def ENTRY_CHARGE : Nat := 160

/-- Bytes one held element is charged: its payload bytes plus `ENTRY_CHARGE`. -/
def entryBytes (payload : Nat) : Nat := payload + ENTRY_CHARGE

/-- At `limit = 1024` an element with payload 352 bytes charges exactly
    `limit / 2 = 512` and is admitted; one more byte is rejected. -/
theorem entry_bytes_half_limit_boundary :
    entryBytes 352 = 1024 / 2 ∧ entryBytes 353 > 1024 / 2 := by
  decide +kernel

/-- Byte accounting state of `ChainMemo` (`young_bytes`, `old_bytes`, `limit`).
    Generation membership is reflected by the caller's `inYoung` flag and the
    `released` bytes `leave_old` removed; the entries' payloads are not needed
    for the byte bound. -/
structure MemoState where
  youngBytes : Nat
  oldBytes : Nat
  limit : Nat
  deriving Repr, DecidableEq

/-- Each generation stays within half the limit. -/
def Bound (s : MemoState) : Prop :=
  s.youngBytes ≤ s.limit / 2 ∧ s.oldBytes ≤ s.limit / 2

/-- `leave_old` removes one entry from `old`. -/
def leaveOldArith (s : MemoState) (released : Nat) : MemoState :=
  { s with oldBytes := s.oldBytes - released }

/-- `admit`: rotate `old := young; young := empty` when the young generation
    would pass half the limit, then add the element to `young`. -/
def admitArith (s : MemoState) (len : Nat) : MemoState :=
  if s.youngBytes + len > s.limit / 2 then
    { youngBytes := len, oldBytes := s.youngBytes, limit := s.limit }
  else
    { youngBytes := s.youngBytes + len, oldBytes := s.oldBytes, limit := s.limit }

/-- `insert`: reject an oversized element (`> limit / 2`) or one already in
    `young`; otherwise `leave_old`, then `admit`. -/
def insertArith (s : MemoState) (payload : Nat) (inYoung : Bool) (released : Nat) :
    MemoState :=
  let len := entryBytes payload
  if len > s.limit / 2 ∨ inYoung then s
  else admitArith (leaveOldArith s released) len

/-- `get`'s move from `old` to `young`: `leave_old` then `admit`. All held
    entries were admitted at most `limit / 2` bytes. -/
def moveOldToYoung (s : MemoState) (len : Nat) (released : Nat) : MemoState :=
  admitArith (leaveOldArith s released) len

theorem leaveOldArith_bound (s : MemoState) (released : Nat) (h : Bound s) :
    Bound (leaveOldArith s released) := by
  unfold Bound leaveOldArith at *
  simp only
  omega

theorem admitArith_bound (s : MemoState) (len : Nat)
    (hs : Bound s) (hlen : len ≤ s.limit / 2) :
    Bound (admitArith s len) := by
  unfold admitArith Bound
  by_cases hrot : s.youngBytes + len > s.limit / 2
  · simp only [hrot, ↓reduceIte]
    exact ⟨hlen, by have := hs.1; omega⟩
  · simp only [hrot, ↓reduceIte]
    exact ⟨by omega, hs.2⟩

theorem insertArith_bound (s : MemoState) (payload : Nat) (inYoung : Bool)
    (released : Nat) (hs : Bound s) :
    Bound (insertArith s payload inYoung released) := by
  unfold insertArith
  by_cases hskip : entryBytes payload > s.limit / 2 ∨ inYoung
  · simp only [hskip, ↓reduceIte]
    exact hs
  · simp only [hskip, ↓reduceIte]
    have hlen : entryBytes payload ≤ s.limit / 2 := by
      have : ¬ entryBytes payload > s.limit / 2 := by omega
      omega
    exact admitArith_bound (leaveOldArith s released) (entryBytes payload)
      (leaveOldArith_bound s released hs) hlen

theorem moveOldToYoung_bound (s : MemoState) (len : Nat) (released : Nat)
    (hs : Bound s) (hlen : len ≤ s.limit / 2) :
    Bound (moveOldToYoung s len released) :=
  admitArith_bound (leaveOldArith s released) len (leaveOldArith_bound s released hs) hlen

/-- Total retained bytes of a state within `Bound` never exceed `limit`. -/
theorem memo_total_bytes_le_limit (s : MemoState) (h : Bound s) :
    s.youngBytes + s.oldBytes ≤ s.limit := by
  unfold Bound at h
  omega

theorem insertArith_limit (s : MemoState) (payload : Nat)
    (inYoung : Bool) (released : Nat) :
    (insertArith s payload inYoung released).limit = s.limit := by
  unfold insertArith
  dsimp only
  split
  · rfl
  · unfold admitArith leaveOldArith
    dsimp only
    split <;> rfl

/-- Every `insert` preserves both generation bounds, and therefore the total
    retained bytes stay at most `limit` after arbitrary inserts. -/
theorem insertArith_total_le_limit (s : MemoState) (payload : Nat)
    (inYoung : Bool) (released : Nat) (hs : Bound s) :
    (insertArith s payload inYoung released).youngBytes +
      (insertArith s payload inYoung released).oldBytes ≤ s.limit := by
  have hb := insertArith_bound s payload inYoung released hs
  have ht := memo_total_bytes_le_limit _ hb
  rw [insertArith_limit] at ht
  exact ht

/-- An entry already in `young` is not inserted again; `insert` leaves the
    state unchanged (`self.young.contains_key(&id)` guard). -/
theorem insert_young_duplicate_unchanged (s : MemoState) (payload : Nat)
    (released : Nat) :
    insertArith s payload true released = s := by
  simp [insertArith]

/-- An oversized entry (`entryBytes payload > limit / 2`) leaves the state
    unchanged. -/
theorem insert_oversized_unchanged (s : MemoState) (payload : Nat)
    (inYoung : Bool) (released : Nat)
    (hover : entryBytes payload > s.limit / 2) :
    insertArith s payload inYoung released = s := by
  simp [insertArith, hover]

/-- Moving an `old` entry back to `young` preserves both bounds. -/
theorem moveOldToYoung_limit (s : MemoState) (len released : Nat) :
    (moveOldToYoung s len released).limit = s.limit := by
  unfold moveOldToYoung admitArith leaveOldArith
  split <;> rfl

theorem moveOldToYoung_total_le_limit (s : MemoState) (len : Nat) (released : Nat)
    (hs : Bound s) (hlen : len ≤ s.limit / 2) :
    (moveOldToYoung s len released).youngBytes +
      (moveOldToYoung s len released).oldBytes ≤ s.limit := by
  have hb := moveOldToYoung_bound s len released hs hlen
  have ht := memo_total_bytes_le_limit _ hb
  rw [moveOldToYoung_limit] at ht
  exact ht

end CoreProofs.DeltaChain
