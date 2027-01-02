/-
  Fused Commit and the `project_epoch` fence (history/graph/fused.rs,
  gc/fence.rs, generation/capture.rs, generation/install.rs).

  Grounded in:
  - `history/graph/fused.rs` — one Workspace Commit is one write transaction:
    the held publication, the hints and `commit_branch` commit all or nothing.
    A head move or a race refusal writes nothing; the whole transaction rolls
    back.
  - `gc/fence.rs` — a writer reads `project_epoch` when its write
    transaction opens and re-checks it before COMMIT. A marker that bumped
    the epoch makes the writer refuse `Conflict("project epoch")` and write
    nothing.
  - `generation/capture.rs` / `generation/install.rs` — a capture seals the
    active generation and advances the active counter; `install` moves
    `base_root` only after history success. A stale capture is refused by
    `checked_capture` (`Stale`).

  Model: a writer stages a candidate root while the visible `head` stays the
  previous committed root; only an atomic `commit` at the current epoch
  publishes it. A stale epoch or a crash rolls the staged value back.
-/
import FlowLean.Protocol

namespace ProtocolProofs.FusedCommit

open FlowLean.Protocol FlowLean.Protocol.LTS

/-- Actions of the fused-commit transition system. -/
inductive Act where
  | beginWrite (gen : Nat)
  | stage (root : Nat)
  | bump
  | commit
  | stale_commit
  | rollback
  | crash
  | recover
  deriving DecidableEq

/-- Abstract Commit state. -/
structure State where
  head : Nat
  prevHead : Nat
  staged : Bool
  pendingRoot : Nat
  epoch : Nat
  observed : Nat
  crashed : Bool
  deriving DecidableEq

/-- The fused-commit invariant:
  - a staged write is invisible: the visible head stays the previous root;
  - a staged write differs from the current visible head;
  - a crashed state holds no live staged write. -/
def Inv (s : State) : Prop :=
  (s.staged = true → s.head = s.prevHead) ∧
  (s.staged = true → s.pendingRoot ≠ s.head) ∧
  (s.crashed = true → s.staged = false)

def sys : LTS State Act where
  init s :=
    s.staged = false ∧ s.head = 0 ∧ s.prevHead = 0 ∧
      s.epoch = 0 ∧ s.observed = 0 ∧ s.crashed = false
  step s a s' :=
    match a with
    | .beginWrite g =>
        g = s.epoch ∧ s.staged = false ∧
          s' = { s with observed := g, crashed := false }
    | .stage r =>
        s.staged = false ∧ s.crashed = false ∧ r ≠ s.head ∧
          s' = { s with staged := true, pendingRoot := r, prevHead := s.head }
    | .bump =>
        s' = { s with epoch := s.epoch + 1 }
    | .commit =>
        s.staged = true ∧ s.observed = s.epoch ∧
          s' = { s with head := s.pendingRoot, prevHead := s.pendingRoot,
                          staged := false }
    | .stale_commit =>
        s.staged = true ∧ s.observed ≠ s.epoch ∧
          s' = { s with staged := false, pendingRoot := s.prevHead }
    | .rollback =>
        s' = { s with staged := false, pendingRoot := s.prevHead }
    | .crash =>
        s' = { s with staged := false, pendingRoot := s.prevHead, crashed := true }
    | .recover =>
        s' = { s with crashed := false }

theorem inv_init : ∀ s, sys.init s → Inv s := by
  intro s h
  rcases h with ⟨hst, _, _, _, _, hc⟩
  refine ⟨?_, ?_, ?_⟩
  · intro hs; simp [hst] at hs
  · intro hs; simp [hst] at hs
  · simp [hc]

theorem inv_step {s : State} {a : Act} {s' : State}
    (hi : Inv s) (hs : sys.step s a s') : Inv s' := by
  rcases hi with ⟨hvis, hfresh, hcrash⟩
  cases a with
  | beginWrite g =>
    rcases hs with ⟨_, hst, rfl⟩
    refine ⟨?_, ?_, ?_⟩
    · intro h; simp [hst] at h
    · intro h; simp [hst] at h
    · intro _; exact hst
  | stage r =>
    rcases hs with ⟨_, hc, hne, rfl⟩
    refine ⟨?_, ?_, ?_⟩
    · intro _; rfl
    · intro _; exact hne
    · intro h; simp [hc] at h
  | bump =>
    rcases hs with rfl
    exact ⟨hvis, hfresh, hcrash⟩
  | commit =>
    rcases hs with ⟨_, _, rfl⟩
    refine ⟨?_, ?_, ?_⟩
    · intro h; simp at h
    · intro h; simp at h
    · intro _; rfl
  | stale_commit =>
    rcases hs with ⟨_, _, rfl⟩
    refine ⟨?_, ?_, ?_⟩
    · intro h; simp at h
    · intro h; simp at h
    · intro _; rfl
  | rollback =>
    rcases hs with rfl
    refine ⟨?_, ?_, ?_⟩
    · intro h; simp at h
    · intro h; simp at h
    · intro _; rfl
  | crash =>
    rcases hs with rfl
    refine ⟨?_, ?_, ?_⟩
    · intro h; simp at h
    · intro h; simp at h
    · intro _; rfl
  | recover =>
    rcases hs with rfl
    refine ⟨hvis, hfresh, ?_⟩
    intro h; simp at h

theorem inv_reachable {s : State} (h : Reachable sys s) : Inv s :=
  invariant_of_inductive (fun s h => inv_init s h) (fun _ _ _ hi hs => inv_step hi hs) h

/-- `no_partial_commit_visible`: a staged (not yet committed) write never
    changes the visible head. -/
theorem no_partial_commit_visible {s : State} (h : Reachable sys s) :
    s.staged = true → s.head = s.prevHead :=
  (inv_reachable h).1

/-- A staged candidate root differs from the visible head until committed. -/
theorem staged_root_invisible {s : State} (h : Reachable sys s) :
    s.staged = true → s.pendingRoot ≠ s.head :=
  (inv_reachable h).2.1

/-- Every single step preserves or increments the fence epoch (`project_epoch`). -/
theorem epoch_monotone {s s' : State} {a : Act} (hs : sys.step s a s') :
    s.epoch ≤ s'.epoch := by
  cases a with
  | beginWrite _ => rcases hs with ⟨_, _, rfl⟩; exact Nat.le_refl _
  | stage _ => rcases hs with ⟨_, _, _, rfl⟩; exact Nat.le_refl _
  | bump => rcases hs with rfl; exact Nat.le_succ _
  | commit => rcases hs with ⟨_, _, rfl⟩; exact Nat.le_refl _
  | stale_commit => rcases hs with ⟨_, _, rfl⟩; exact Nat.le_refl _
  | rollback => rcases hs with rfl; exact Nat.le_refl _
  | crash => rcases hs with rfl; exact Nat.le_refl _
  | recover => rcases hs with rfl; exact Nat.le_refl _

/-- `project_epoch` never decreases along any valid trace. -/
theorem trace_epoch_monotone {s0 s1 : State} {τ : List Act}
    (ht : ValidTrace sys s0 τ s1) : s0.epoch ≤ s1.epoch := by
  induction ht with
  | nil _ => exact Nat.le_refl _
  | snoc _ hs ih => exact Nat.le_trans ih (epoch_monotone hs)

/-- `stale_generation_cannot_commit`: when the writer's observed epoch is stale,
    no `commit` transition is enabled at all. -/
theorem stale_generation_cannot_commit {s : State} (hne : s.observed ≠ s.epoch) :
    ¬ ∃ s', sys.step s .commit s' := by
  rintro ⟨s', hs⟩
  simp [sys] at hs
  exact hne hs.2.1

/-- `stale_generation_write_rejected`: a `stale_commit` occurs only when
    `observed ≠ epoch` and leaves the visible `head` unchanged. -/
theorem stale_generation_write_rejected {s s' : State}
    (_h : Reachable sys s) (hs : sys.step s .stale_commit s') :
    s.observed ≠ s.epoch ∧ s'.head = s.head := by
  simp [sys] at hs
  rcases hs with ⟨_, hne, rfl⟩
  exact ⟨hne, rfl⟩

/-- Any enabled `commit` step requires the writer's observed generation to
    equal the current fence. -/
theorem commit_at_current_epoch {s s' : State}
    (_h : Reachable sys s) (hs : sys.step s .commit s') :
    s.observed = s.epoch := by
  simp [sys] at hs
  exact hs.2.1

/-- A crash discards the staged value and leaves the visible head intact. -/
theorem crash_no_partial_commit {s s' : State}
    (_h : Reachable sys s) (hs : sys.step s .crash s') :
    s'.head = s.head ∧ s'.staged = false := by
  simp [sys] at hs
  rcases hs with rfl
  exact ⟨rfl, rfl⟩

/-- A valid trace from an initial state never exposes a partial commit and
    preserves monotone `project_epoch`. -/
theorem valid_trace_no_partial {s0 s1 : State} {τ : List Act}
    (ht : ValidTrace sys s0 τ s1) :
    (s1.staged = true → s1.head = s1.prevHead) ∧ s0.epoch ≤ s1.epoch :=
  ⟨(inv_reachable (reachable_of_valid_trace ht)).1, trace_epoch_monotone ht⟩

end ProtocolProofs.FusedCommit
