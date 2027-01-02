/-
  Pure value, slicing, pack-layout and history-identity theorems over FlowLean.RustScalar.

  Sources:
  - `core/crates/layerfs-content/src/compare/across.rs` and `filesystem/limits.rs`:
    `DEMAND = DIRECTORY_WINDOW = 128` roots, `MAXIMUM_PAGE_BYTES = 8192`.
  - `core/crates/layerfs-storage/src/pack/layout.rs`: `HEADER_LEN = 24`,
    `DIRECTORY_ENTRY_LEN = 16`, `WHOLE_FILE_ENTRY_LEN = 4`,
    `sized_body_offset`, and the continuity walk of `visit_directory` /
    `directory_entry`.
  - `core/crates/layerfs-history/src/identity.rs` and `records.rs`:
    tagged identity widths, distinct tags, `NodeId::from_slice` dispatch,
    and `Reservation::end` (`start + count ≤ i64::MAX`).
-/
import FlowLean

namespace CoreProofs.Values

open FlowLean.RustScalar

/-! ### Bounded demand and checked scalar arithmetic -/

/-- Demand bound of `compare/across.rs`: 128 roots at 8192 bytes each fit in 1 MiB. -/
theorem demand_size_bound : (128 : Nat) * 8192 ≤ 1024 * 1024 := by decide +kernel

/-- Checked `u64` addition succeeds with the exact sum whenever `a + b < 2^64`. -/
theorem u64_checked_add_exact (a b : U64) (h : a.val + b.val < 2 ^ 64) :
    ∃ c, a.checkedAdd b = .ok c ∧ c.val = a.val + b.val :=
  Unsigned.checkedAdd_eq a b h

/-- Checked `u64` subtraction succeeds with the exact difference whenever `b ≤ a`. -/
theorem u64_checked_sub_exact (a b : U64) (h : b.val ≤ a.val) :
    ∃ c, a.checkedSub b = .ok c ∧ c.val = a.val - b.val :=
  Unsigned.checkedSub_eq a b h

/-- Checked `u64` addition soundness: any `ok` result equals the exact sum without overflow. -/
theorem u64_add_sound {a b c : U64} (h : a.checkedAdd b = .ok c) :
    c.val = a.val + b.val ∧ a.val + b.val < 2 ^ 64 :=
  Unsigned.checkedAdd_sound h

/-- Checked `u64` subtraction soundness: any `ok` result equals the exact difference without underflow. -/
theorem u64_sub_sound {a b c : U64} (h : a.checkedSub b = .ok c) :
    c.val = a.val - b.val ∧ b.val ≤ a.val :=
  Unsigned.checkedSub_sound h

/-- A slice read within its length returns the element at that index. -/
theorem slice_get_in_bounds {α : Type} (s : RustSlice α) (i : Nat) (h : i < s.len) :
    ∃ x, s.get? i = some x := by
  rcases RustSlice.get?_some_eq s h with ⟨x, hx, _⟩
  exact ⟨x, hx⟩

/-- A slice access returning an element implies the index is strictly below `len`. -/
theorem slice_get_oob {α : Type} (s : RustSlice α) (i : Nat) (x : α)
    (h : s.get? i = some x) : i < s.len :=
  RustSlice.get?_some_lt h

/-! ### Pack layout: offsets, alignment, continuity, non-overlap, conservation -/

def HEADER_LEN : Nat := 24
def DIRECTORY_ENTRY_LEN : Nat := 16
def WHOLE_FILE_ENTRY_LEN : Nat := 4

/-- `sized_body_offset(lane, groups) = HEADER_LEN + directory_entry_len(lane) * groups`. -/
def sizedBodyOffset (entryLen groups : Nat) : Nat :=
  HEADER_LEN + entryLen * groups

/-- First body offset is always at least `HEADER_LEN`. -/
theorem sized_body_offset_ge_header (entryLen groups : Nat) :
    HEADER_LEN ≤ sizedBodyOffset entryLen groups := by
  unfold sizedBodyOffset
  omega

/-- The directory offset grows monotonically in the group count. -/
theorem sized_body_offset_mono (entryLen a b : Nat) (hab : a ≤ b) :
    sizedBodyOffset entryLen a ≤ sizedBodyOffset entryLen b := by
  unfold sizedBodyOffset
  have : entryLen * a ≤ entryLen * b := Nat.mul_le_mul_left entryLen hab
  omega

/-- Because `HEADER_LEN = 24` and `DIRECTORY_ENTRY_LEN = 16`, every ordinary
    directory entry starts at an 8-byte-aligned offset (`mod 8 = 0`, `mod 16 = 8`). -/
theorem ordinary_entry_offset_aligned (i : Nat) :
    (HEADER_LEN + DIRECTORY_ENTRY_LEN * i) % 8 = 0 ∧
      (HEADER_LEN + DIRECTORY_ENTRY_LEN * i) % DIRECTORY_ENTRY_LEN = 8 := by
  unfold HEADER_LEN DIRECTORY_ENTRY_LEN
  omega

theorem align_up_ge_input (align n : Nat) (ha : 0 < align) :
    n ≤ alignUp align n := alignUp_ge ha

theorem align_up_mono (align a b : Nat) (ha : 0 < align) (hab : a ≤ b) :
    alignUp align a ≤ alignUp align b := alignUp_mono ha hab

theorem align_up_divides (align n : Nat) (ha : 0 < align) :
    align ∣ alignUp align n := alignUp_divides ha

/-- One group span `[start, endOff)` as resolved by `directory_entry`/`visit_directory`. -/
structure Span where
  start : Nat
  endOff : Nat
  deriving Repr, DecidableEq

/-- `visit_directory` continuity invariant: each span starts where the previous ended. -/
def Continuous (offset : Nat) : List Span → Prop
  | [] => True
  | s :: rest => s.start = offset ∧ Continuous s.endOff rest

/-- Sum of every span's byte length. -/
def TotalLength : List Span → Nat
  | [] => 0
  | s :: rest => (s.endOff - s.start) + TotalLength rest

/-- Every span is well-ordered (`start ≤ endOff`). -/
def ValidSpans (l : List Span) : Prop :=
  ∀ s, s ∈ l → s.start ≤ s.endOff

theorem continuous_offset_le (list : List Span) (offset : Nat)
    (hcont : Continuous offset list) (hvalid : ValidSpans list) :
    ∀ s, s ∈ list → offset ≤ s.start := by
  induction list generalizing offset with
  | nil => intro s hs; simp at hs
  | cons a rest ih =>
      intro s hs
      simp only [List.mem_cons] at hs
      simp only [Continuous] at hcont
      rcases hs with rfl | hmore
      · exact Nat.le_of_eq hcont.1.symm
      · have hva : a.start ≤ a.endOff := hvalid a (by simp)
        have := ih a.endOff hcont.2 (fun x hx => hvalid x (by simp [hx])) s hmore
        omega

theorem continuous_end_le (list : List Span) (offset : Nat)
    (hcont : Continuous offset list) (hvalid : ValidSpans list) :
    ∀ s, s ∈ list → s.endOff ≤ offset + TotalLength list := by
  induction list generalizing offset with
  | nil => intro s hs; simp at hs
  | cons a rest ih =>
      intro s hs
      simp only [List.mem_cons] at hs
      simp only [Continuous] at hcont
      have hva : a.start ≤ a.endOff := hvalid a (by simp)
      rcases hs with rfl | hmore
      · simp only [TotalLength]
        have : s.endOff ≤ s.endOff + TotalLength rest := Nat.le_add_right _ _
        omega
      · have := ih a.endOff hcont.2 (fun x hx => hvalid x (by simp [hx])) s hmore
        simp only [TotalLength] at this ⊢
        omega

/-- Contiguous spans starting at `offset` and ending at `final = offset + TotalLength`
    lie completely inside `[offset, final]` and conserve total byte length. -/
theorem spans_tile (list : List Span) (offset final : Nat)
    (hcont : Continuous offset list)
    (hfinal : final = offset + TotalLength list)
    (hvalid : ValidSpans list) :
    (∀ s, s ∈ list → offset ≤ s.start ∧ s.endOff ≤ final) ∧
      TotalLength list = final - offset := by
  have hlo := continuous_offset_le list offset hcont hvalid
  have hhi := continuous_end_le list offset hcont hvalid
  constructor
  · intro s hs
    exact ⟨hlo s hs, by rw [hfinal]; exact hhi s hs⟩
  · omega

/-- Consecutive spans in a contiguous directory never overlap: each begins at
    the previous span's exclusive end. -/
theorem spans_non_overlapping (list : List Span) (offset : Nat)
    (hcont : Continuous offset list) :
    ∀ (i : Nat) (a b : Span), list[i]? = some a → list[i + 1]? = some b →
      a.endOff = b.start := by
  induction list generalizing offset with
  | nil => intro i a b ha; simp at ha
  | cons x xs ih =>
      intro i a b ha hb
      cases i with
      | zero =>
          simp only [List.getElem?_cons_zero, Option.some.injEq] at ha
          subst ha
          cases xs with
          | nil => simp at hb
          | cons y ys =>
              simp only [List.getElem?_cons_succ, List.getElem?_cons_zero,
                Option.some.injEq] at hb
              subst hb
              simp only [Continuous] at hcont
              exact hcont.2.1.symm
      | succ j =>
          simp only [List.getElem?_cons_succ] at ha hb
          simp only [Continuous] at hcont
          exact ih x.endOff hcont.2 j a b ha hb

/-- Appending one span at the current end preserves contiguity and grows
    `TotalLength` by exactly the new span's byte length. -/
theorem append_span_conservation (list : List Span) (s : Span) (offset : Nat)
    (hcont : Continuous offset list)
    (hvalid : ValidSpans list)
    (hstart : s.start = offset + TotalLength list) :
    Continuous offset (list ++ [s]) ∧
      TotalLength (list ++ [s]) = TotalLength list + (s.endOff - s.start) := by
  induction list generalizing offset with
  | nil =>
      simp only [TotalLength, Nat.add_zero] at hstart
      constructor
      · exact ⟨hstart, trivial⟩
      · simp [TotalLength, hstart]
  | cons a rest ih =>
      simp only [Continuous] at hcont
      rcases hcont with ⟨ha, hrest⟩
      have hva : a.start ≤ a.endOff := hvalid a (by simp)
      have hrest' : s.start = a.endOff + TotalLength rest := by
        have hstart' : s.start = offset + ((a.endOff - a.start) + TotalLength rest) := hstart
        omega
      obtain ⟨ihc, iht⟩ := ih a.endOff hrest
        (fun x hx => hvalid x (by simp [hx])) hrest'
      constructor
      · exact ⟨ha, ihc⟩
      · simp only [List.cons_append, TotalLength]
        rw [iht]
        omega

/-- Record-range payload size identity (`area_start = 4 + 4 * count ≤ groupLength`). -/
theorem record_area_length_identity (count groupLength : Nat)
    (h : 4 + 4 * count ≤ groupLength) :
    groupLength - (4 + 4 * count) = groupLength - 4 * count - 4 := by
  omega

/-! ### History identity invariants (`identity.rs`, `records.rs`) -/

def BRANCH_TAG : Nat := 0x11
def COMMIT_TAG : Nat := 0x12
def LAYER_STACK_TAG : Nat := 0x31
def LAYER_TAG : Nat := 0x32
def BRANCH_BYTES : Nat := 17
def COMMIT_BYTES : Nat := 33
def LAYER_STACK_BYTES : Nat := 17
def LAYER_BYTES : Nat := 33

theorem identity_tags_distinct :
    BRANCH_TAG ≠ COMMIT_TAG ∧ BRANCH_TAG ≠ LAYER_STACK_TAG ∧ BRANCH_TAG ≠ LAYER_TAG ∧
      COMMIT_TAG ≠ LAYER_STACK_TAG ∧ COMMIT_TAG ≠ LAYER_TAG ∧ LAYER_STACK_TAG ≠ LAYER_TAG := by
  decide +kernel

/-- A tagged byte string whose first byte matches `tag` and length equals `width`. -/
def Tagged (tag width : Nat) (bytes : List Nat) : Prop :=
  bytes.length = width ∧ bytes.head? = some tag

/-- Distinct tag bytes guarantee disjoint identity domains across history kinds. -/
theorem tagged_domains_disjoint (t1 t2 width1 width2 : Nat) (bytes : List Nat)
    (hne : t1 ≠ t2) (h1 : Tagged t1 width1 bytes) (h2 : Tagged t2 width2 bytes) : False := by
  rcases h1 with ⟨_, htag1⟩
  rcases h2 with ⟨_, htag2⟩
  rw [htag1] at htag2
  simp at htag2
  exact hne htag2

theorem branch_layer_disjoint (bytes : List Nat)
    (h1 : Tagged BRANCH_TAG BRANCH_BYTES bytes)
    (h2 : Tagged LAYER_TAG LAYER_BYTES bytes) : False :=
  tagged_domains_disjoint _ _ _ _ bytes (by decide +kernel) h1 h2

theorem commit_layer_disjoint (bytes : List Nat)
    (h1 : Tagged COMMIT_TAG COMMIT_BYTES bytes)
    (h2 : Tagged LAYER_TAG LAYER_BYTES bytes) : False :=
  tagged_domains_disjoint _ _ _ _ bytes (by decide +kernel) h1 h2

/-- `Reservation::end`: `start + count` fits `i64::MAX = 2^63 - 1`. -/
def I64_MAX : Nat := 9223372036854775807

theorem i64_max_exact : I64_MAX = 2 ^ 63 - 1 := by decide +kernel

theorem reservation_end_in_range (start count endOff : Nat)
    (hsum : start + count = endOff)
    (hfit : endOff ≤ I64_MAX) :
    endOff ≤ I64_MAX ∧ start ≤ endOff := by
  omega

/-- Consecutive half-open reservations `[s1, s1 + c1)` and `[s2, s2 + c2)` with
    `s2 = s1 + c1` and `c1 > 0` are strictly ordered and non-overlapping. -/
theorem reservation_disjoint (s1 c1 s2 _c2 : Nat) (h1 : 0 < c1)
    (hnext : s2 = s1 + c1) :
    s1 + c1 = s2 ∧ s1 < s2 := by
  omega

/-- Any reservation end fitting `i64::MAX` fits within `u64` (`< 2^64`). -/
theorem reservation_fits_u64 (endOff : Nat) (h : endOff ≤ I64_MAX) :
    endOff < 2 ^ 64 := by
  unfold I64_MAX at h
  omega

end CoreProofs.Values
