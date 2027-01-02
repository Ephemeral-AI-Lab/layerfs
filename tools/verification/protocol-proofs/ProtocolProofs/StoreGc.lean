/-
  Store GC protocol: live Branch heads, unsettled GC intents, active
  `MountHolders`, the `project_epoch` mark/fence, and physical pack removal.

  Grounded in:
  - `gc/fence.rs` — a writer observes `project_epoch` at transaction open and
    re-checks it before COMMIT; a removal marker bumps the epoch in its own
    transaction (a stale writer sees `Conflict("project epoch")`).
  - `gc/admission/intents.rs`, `gc/admission/removal.rs`,
    `gc/admission/authority.rs` — shared intents (mount, Init, merge) and
    exclusive intents (removal, compaction) are scanned in one write
    transaction with the removal marker; a live mount refuses
    `MountsActive`, any other live intent `Busy`, an uncertain owner
    `Unresolved`, and a dead owner is adopted/settled.
  - `control/crates/layerfs-store/src/admin/route/place_view.rs` — only
    exclusive removals (`branch.remove`, `project.hide_path`) carry a
    `PlaceView`; other Store calls carry none. The model carries the
    operator's intent with no place view and settles dead intents on the
    worker-start `reconcile`.

  State (finite abstract sets as lists):
  - `packs`   : physical packs the Store holds;
  - `live`    : packs reachable from the live Branch heads and Layers;
  - `intents` : unsettled GC intents pinning packs;
  - `mounts`  : active `MountHolders` pins;
  - `epoch`   : the current `project_epoch` fence value;
  - `mark`    : the mark epoch a compaction observed.
-/
import FlowLean.Protocol

namespace ProtocolProofs.StoreGc

open FlowLean.Protocol FlowLean.Protocol.LTS

/-- Actions of the GC transition system. -/
inductive Act where
  | live (p : Nat)
  | intent_register (p : Nat)
  | intent_release (p : Nat)
  | mount_enter (p : Nat)
  | mount_exit (p : Nat)
  | mark (c : Nat)
  | remove (p : Nat)
  | epoch_bump
  | reconcile (p : Nat)
  | crash (p : Nat)
  | recover
  deriving DecidableEq

/-- Abstract GC state. -/
structure State where
  packs : List Nat
  live : List Nat
  intents : List Nat
  mounts : List Nat
  epoch : Nat
  mark : Nat
  deriving DecidableEq

def insert (xs : List Nat) (p : Nat) : List Nat := p :: xs
def erase (xs : List Nat) (p : Nat) : List Nat := xs.filter (fun x => x != p)

/-- The GC invariant. A live pack is held, unsettled intents and mounts pin
    only packs the Store holds, and a removal marker's observed mark epoch is
    at most the current fence. -/
def Inv (s : State) : Prop :=
  (∀ p, p ∈ s.live → p ∈ s.packs) ∧
  (∀ p, p ∈ s.intents → p ∈ s.packs) ∧
  (∀ p, p ∈ s.mounts → p ∈ s.packs) ∧
  s.mark ≤ s.epoch

def sys : LTS State Act where
  init s :=
    s.live = [] ∧ s.intents = [] ∧ s.mounts = [] ∧
      s.epoch = 0 ∧ s.mark = 0
  step s a s' :=
    match a with
    | .live p =>
        p ∈ s.packs ∧ s' = { s with live := insert s.live p }
    | .intent_register p =>
        p ∈ s.packs ∧ s' = { s with intents := insert s.intents p }
    | .intent_release p =>
        s' = { s with intents := erase s.intents p }
    | .mount_enter p =>
        p ∈ s.packs ∧ s' = { s with mounts := insert s.mounts p }
    | .mount_exit p =>
        s' = { s with mounts := erase s.mounts p }
    | .mark c =>
        c ≤ s.epoch ∧ s' = { s with mark := c }
    | .remove p =>
        s.mark = s.epoch ∧
          p ∈ s.packs ∧ p ∉ s.live ∧ p ∉ s.intents ∧ p ∉ s.mounts ∧
          s' = { s with packs := erase s.packs p }
    | .epoch_bump =>
        s' = { s with epoch := s.epoch + 1 }
    | .reconcile p =>
        s' = { s with intents := erase s.intents p }
    | .crash p =>
        s' = { s with mounts := erase s.mounts p }
    | .recover =>
        s' = s

theorem inv_init : ∀ s, sys.init s → Inv s := by
  intro s h
  rcases h with ⟨hl, hi, hm, he, hk⟩
  refine ⟨?_, ?_, ?_, ?_⟩
  · intro p hp; simp [hl] at hp
  · intro p hp; simp [hi] at hp
  · intro p hp; simp [hm] at hp
  · simp [he, hk]

theorem mem_erase_iff (xs : List Nat) (p q : Nat) :
    q ∈ erase xs p ↔ (q ∈ xs ∧ q ≠ p) := by
  simp [erase, List.mem_filter, bne_iff_ne, ne_comm]

theorem inv_step {s : State} {a : Act} {s' : State}
    (hi : Inv s) (hs : sys.step s a s') : Inv s' := by
  rcases hi with ⟨hlive, hint, hmnt, hmark⟩
  cases a with
  | live p =>
    rcases hs with ⟨hp, rfl⟩
    refine ⟨?_, ?_, ?_, ?_⟩
    · intro q hq
      simp [insert] at hq
      rcases hq with rfl | hq
      · exact hp
      · exact hlive q hq
    · intro q hq; exact hint q hq
    · intro q hq; exact hmnt q hq
    · exact hmark
  | intent_register p =>
    rcases hs with ⟨hp, rfl⟩
    refine ⟨hlive, ?_, hmnt, hmark⟩
    intro q hq
    simp [insert] at hq
    rcases hq with rfl | hq
    · exact hp
    · exact hint q hq
  | intent_release p =>
    rcases hs with rfl
    refine ⟨hlive, ?_, hmnt, hmark⟩
    intro q hq
    rw [mem_erase_iff] at hq
    exact hint q hq.1
  | mount_enter p =>
    rcases hs with ⟨hp, rfl⟩
    refine ⟨hlive, hint, ?_, hmark⟩
    intro q hq
    simp [insert] at hq
    rcases hq with rfl | hq
    · exact hp
    · exact hmnt q hq
  | mount_exit p =>
    rcases hs with rfl
    refine ⟨hlive, hint, ?_, hmark⟩
    intro q hq
    rw [mem_erase_iff] at hq
    exact hmnt q hq.1
  | mark c =>
    rcases hs with ⟨hc, rfl⟩
    exact ⟨hlive, hint, hmnt, hc⟩
  | remove p =>
    rcases hs with ⟨hme, hpack, hnotL, hnotI, hnotM, rfl⟩
    refine ⟨?_, ?_, ?_, ?_⟩
    · intro q hq
      rw [mem_erase_iff]
      refine ⟨hlive q hq, ?_⟩
      intro hqp; subst hqp; exact hnotL hq
    · intro q hq
      rw [mem_erase_iff]
      refine ⟨hint q hq, ?_⟩
      intro hqp; subst hqp; exact hnotI hq
    · intro q hq
      rw [mem_erase_iff]
      refine ⟨hmnt q hq, ?_⟩
      intro hqp; subst hqp; exact hnotM hq
    · exact hmark
  | epoch_bump =>
    rcases hs with rfl
    refine ⟨hlive, hint, hmnt, ?_⟩
    exact Nat.le_succ_of_le hmark
  | reconcile p =>
    rcases hs with rfl
    refine ⟨hlive, ?_, hmnt, hmark⟩
    intro q hq
    rw [mem_erase_iff] at hq
    exact hint q hq.1
  | crash p =>
    rcases hs with rfl
    refine ⟨hlive, hint, ?_, hmark⟩
    intro q hq
    rw [mem_erase_iff] at hq
    exact hmnt q hq.1
  | recover =>
    rcases hs with rfl
    exact ⟨hlive, hint, hmnt, hmark⟩

/-- Every reachable state satisfies the GC invariant. -/
theorem inv_reachable {s : State} (h : Reachable sys s) : Inv s :=
  invariant_of_inductive (fun s h => inv_init s h) (fun _ _ _ hi hs => inv_step hi hs) h

/-- `no_live_pack_deleted`: a reachable state never holds a live pack that
    the Store has removed from its pack set. -/
theorem no_live_pack_deleted {s : State} (h : Reachable sys s) :
    ∀ p, p ∈ s.live → p ∈ s.packs :=
  (inv_reachable h).1

/-- A mount holder's pack is never physically removed while held. -/
theorem mounted_pack_held {s : State} (h : Reachable sys s) :
    ∀ p, p ∈ s.mounts → p ∈ s.packs :=
  (inv_reachable h).2.2.1

/-- An unsettled intent's pack is never physically removed. -/
theorem intent_pack_held {s : State} (h : Reachable sys s) :
    ∀ p, p ∈ s.intents → p ∈ s.packs :=
  (inv_reachable h).2.1

/-- The mark fence observed by a removal is never ahead of the epoch. -/
theorem mark_within_epoch {s : State} (h : Reachable sys s) :
    s.mark ≤ s.epoch :=
  (inv_reachable h).2.2.2

/-- Every transition preserves or advances `project_epoch`. -/
theorem epoch_monotone {s s' : State} {a : Act} (hs : sys.step s a s') :
    s.epoch ≤ s'.epoch := by
  cases a with
  | live _ => rcases hs with ⟨_, rfl⟩; exact Nat.le_refl _
  | intent_register _ => rcases hs with ⟨_, rfl⟩; exact Nat.le_refl _
  | intent_release _ => rcases hs with rfl; exact Nat.le_refl _
  | mount_enter _ => rcases hs with ⟨_, rfl⟩; exact Nat.le_refl _
  | mount_exit _ => rcases hs with rfl; exact Nat.le_refl _
  | mark _ => rcases hs with ⟨_, rfl⟩; exact Nat.le_refl _
  | remove _ => rcases hs with ⟨_, _, _, _, _, rfl⟩; exact Nat.le_refl _
  | epoch_bump => rcases hs with rfl; exact Nat.le_succ _
  | reconcile _ => rcases hs with rfl; exact Nat.le_refl _
  | crash _ => rcases hs with rfl; exact Nat.le_refl _
  | recover => rcases hs with rfl; exact Nat.le_refl _

/-- A stale mark (`mark ≠ epoch`) cannot enable physical pack removal. -/
theorem stale_mark_cannot_remove {s : State} {p : Nat} (hne : s.mark ≠ s.epoch) :
    ¬ ∃ s', sys.step s (.remove p) s' := by
  rintro ⟨s', hs⟩
  simp [sys] at hs
  exact hne hs.1

/-- A removal marker removes only a pack that no live head, intent, or mount
    holds, and only at the current epoch. -/
theorem remove_guard {s s' : State} {p : Nat}
    (_h : Reachable sys s) (hs : sys.step s (.remove p) s') :
    s.mark = s.epoch ∧ p ∈ s.packs ∧ p ∉ s.live ∧
      p ∉ s.intents ∧ p ∉ s.mounts := by
  simp [sys] at hs
  exact ⟨hs.1, hs.2.1, hs.2.2.1, hs.2.2.2.1, hs.2.2.2.2.1⟩

/-- A valid trace from an initial state ends at the invariant, so arbitrary
    interleavings and crashes keep every live pack. -/
theorem valid_trace_keeps_live_packs {s0 s1 : State} {τ : List Act}
    (ht : ValidTrace sys s0 τ s1) : ∀ p, p ∈ s1.live → p ∈ s1.packs :=
  no_live_pack_deleted (reachable_of_valid_trace ht)

end ProtocolProofs.StoreGc
