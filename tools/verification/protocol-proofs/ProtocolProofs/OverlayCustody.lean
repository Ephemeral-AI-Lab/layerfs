/-
  Overlay custody, open handles, backing-file pins, crash/restart and orphan
  reclaim (custody/file.rs, custody/orphan.rs, custody/operation.rs,
  reclaim/sweep.rs, reclaim/ready.rs).

  Grounded in:
  - `custody/file.rs` — `retain_file` mints a descriptor owner and takes a
    reference (`file_ref`); `close_held_file` removes the descriptor and
    drops the reference. A serial with any reference cannot be released.
  - `custody/orphan.rs` — `detach_orphan` keeps orphan ownership while a
    reference or open descriptor holds the file; `orphan_layer` reads its
    retained layers. Only zero references enqueue the layer removal.
  - `reclaim/sweep.rs` — a queued `SWEEP` deletes orphan/layer rows a page
    at a time; a layer still held by an open file is not reclaimed.
  - `reclaim/ready.rs` — cleanup tasks turn one bounded item per step.
  - `custody/operation.rs` — an operation owner fences its operation record
    until `release_operation`.

  Model: serials as lists. `handles` are active open descriptors, `pins`
  are independent custody references (which may be held with or without an
  open descriptor), `orphans` are detached files waiting to reclaim,
  `reclaimed` are physically removed backing files, and `crashed` records
  an offline post-crash restart window during which multiple leftover
  orphans can be swept before `recover` accepts new handles.
-/
import FlowLean.Protocol

namespace ProtocolProofs.OverlayCustody

open FlowLean.Protocol FlowLean.Protocol.LTS

/-- Actions of the overlay custody transition system. -/
inductive Act where
  | acquire (s : Nat)
  | close (s : Nat)
  | pin (s : Nat)
  | unpin (s : Nat)
  | detach (s : Nat)
  | reclaim (s : Nat)
  | use (s : Nat)
  | crash
  | recover
  | restart_reclaim (s : Nat)
  deriving DecidableEq

structure State where
  handles : List Nat
  pins : List Nat
  orphans : List Nat
  reclaimed : List Nat
  crashed : Bool
  deriving DecidableEq

def insert (xs : List Nat) (p : Nat) : List Nat := p :: xs
def erase (xs : List Nat) (p : Nat) : List Nat := xs.filter (fun x => x != p)

/-- The custody invariant:
  - an open backing file is never reclaimed;
  - a pinned backing file is never reclaimed;
  - a crashed state holds no live handle or pin (kernel and runtime dropped
    them), and post-crash orphan sweeps stay safe;
  - a reclaimed serial is no longer listed as an orphan. -/
def Inv (s : State) : Prop :=
  (∀ p, p ∈ s.handles → p ∉ s.reclaimed) ∧
  (∀ p, p ∈ s.pins → p ∉ s.reclaimed) ∧
  (s.crashed = true → s.handles = [] ∧ s.pins = []) ∧
  (∀ p, p ∈ s.reclaimed → p ∉ s.orphans)

def sys : LTS State Act where
  init s :=
    s.handles = [] ∧ s.pins = [] ∧ s.reclaimed = [] ∧ s.crashed = false
  step s a s' :=
    match a with
    | .acquire p =>
        s.crashed = false ∧ p ∉ s.reclaimed ∧
          s' = { s with handles := insert s.handles p,
                          pins := insert s.pins p }
    | .close p =>
        s' = { s with handles := erase s.handles p,
                        pins := erase s.pins p }
    | .pin p =>
        s.crashed = false ∧ p ∉ s.reclaimed ∧
          s' = { s with pins := insert s.pins p }
    | .unpin p =>
        s' = { s with pins := erase s.pins p }
    | .detach p =>
        p ∉ s.orphans ∧ p ∉ s.reclaimed ∧
          s' = { s with orphans := insert s.orphans p }
    | .reclaim p =>
        p ∈ s.orphans ∧ p ∉ s.handles ∧ p ∉ s.pins ∧
          s' = { s with orphans := erase s.orphans p,
                          reclaimed := insert s.reclaimed p }
    | .use p =>
        p ∈ s.handles ∧ s' = s
    | .crash =>
        s' = { s with handles := [], pins := [], crashed := true }
    | .recover =>
        s' = { s with crashed := false }
    | .restart_reclaim p =>
        s.crashed = true ∧ p ∈ s.orphans ∧
          s' = { s with orphans := erase s.orphans p,
                          reclaimed := insert s.reclaimed p }

theorem mem_insert_iff (xs : List Nat) (p q : Nat) :
    q ∈ insert xs p ↔ q = p ∨ q ∈ xs := List.mem_cons

theorem mem_erase_iff (xs : List Nat) (p q : Nat) :
    q ∈ erase xs p ↔ (q ∈ xs ∧ q ≠ p) := by
  simp [erase, List.mem_filter, bne_iff_ne, ne_comm]

theorem inv_init : ∀ s, sys.init s → Inv s := by
  intro s h
  rcases h with ⟨hh, hp, hr, hc⟩
  refine ⟨?_, ?_, ?_, ?_⟩
  · intro p h; simp [hh] at h
  · intro p h; simp [hp] at h
  · simp [hc]
  · intro p h; simp [hr] at h

theorem inv_step {s : State} {a : Act} {s' : State}
    (hi : Inv s) (hs : sys.step s a s') : Inv s' := by
  rcases hi with ⟨hopen, hpin, hcrash, horphan⟩
  cases a with
  | acquire p =>
    rcases hs with ⟨hc, hnr, rfl⟩
    refine ⟨?_, ?_, ?_, ?_⟩
    · intro q hq hr
      change q ∈ insert s.handles p at hq
      change q ∈ s.reclaimed at hr
      rw [mem_insert_iff] at hq
      rcases hq with rfl | hq
      · exact hnr hr
      · exact hopen q hq hr
    · intro q hq hr
      change q ∈ insert s.pins p at hq
      change q ∈ s.reclaimed at hr
      rw [mem_insert_iff] at hq
      rcases hq with rfl | hq
      · exact hnr hr
      · exact hpin q hq hr
    · intro h; simp [hc] at h
    · exact horphan
  | close p =>
    rcases hs with rfl
    refine ⟨?_, ?_, ?_, ?_⟩
    · intro q hq hr
      change q ∈ erase s.handles p at hq
      rw [mem_erase_iff] at hq
      exact hopen q hq.1 hr
    · intro q hq hr
      change q ∈ erase s.pins p at hq
      rw [mem_erase_iff] at hq
      exact hpin q hq.1 hr
    · intro h
      have hc := hcrash (by simpa using h)
      change erase s.handles p = [] ∧ erase s.pins p = []
      rw [hc.1, hc.2]
      simp [erase]
    · exact horphan
  | pin p =>
    rcases hs with ⟨hc, hnr, rfl⟩
    refine ⟨hopen, ?_, ?_, horphan⟩
    · intro q hq hr
      change q ∈ insert s.pins p at hq
      change q ∈ s.reclaimed at hr
      rw [mem_insert_iff] at hq
      rcases hq with rfl | hq
      · exact hnr hr
      · exact hpin q hq hr
    · intro h; simp [hc] at h
  | unpin p =>
    rcases hs with rfl
    refine ⟨hopen, ?_, ?_, horphan⟩
    · intro q hq hr
      change q ∈ erase s.pins p at hq
      rw [mem_erase_iff] at hq
      exact hpin q hq.1 hr
    · intro h
      have hc := hcrash (by simpa using h)
      change s.handles = [] ∧ erase s.pins p = []
      rw [hc.1, hc.2]
      simp [erase]
  | detach p =>
    rcases hs with ⟨_, hnr, rfl⟩
    refine ⟨?_, ?_, ?_, ?_⟩
    · exact hopen
    · exact hpin
    · intro h
      exact hcrash (by simpa using h)
    · intro q hq ho
      change q ∈ s.reclaimed at hq
      change q ∈ insert s.orphans p at ho
      rw [mem_insert_iff] at ho
      rcases ho with rfl | ho
      · exact hnr hq
      · exact horphan q hq ho
  | reclaim p =>
    rcases hs with ⟨_, hnh, hnp, rfl⟩
    refine ⟨?_, ?_, ?_, ?_⟩
    · intro q hq hr
      change q ∈ insert s.reclaimed p at hr
      rw [mem_insert_iff] at hr
      rcases hr with rfl | hr
      · exact hnh hq
      · exact hopen q hq hr
    · intro q hq hr
      change q ∈ insert s.reclaimed p at hr
      rw [mem_insert_iff] at hr
      rcases hr with rfl | hr
      · exact hnp hq
      · exact hpin q hq hr
    · intro h
      exact hcrash (by simpa using h)
    · intro q hq ho
      change q ∈ insert s.reclaimed p at hq
      change q ∈ erase s.orphans p at ho
      rw [mem_insert_iff] at hq
      rw [mem_erase_iff] at ho
      rcases hq with rfl | hq
      · exact ho.2 rfl
      · exact horphan q hq ho.1
  | use p =>
    rcases hs with ⟨_, rfl⟩
    exact ⟨hopen, hpin, hcrash, horphan⟩
  | crash =>
    rcases hs with rfl
    refine ⟨?_, ?_, ?_, ?_⟩
    · intro q hq; simp at hq
    · intro q hq; simp at hq
    · intro _; exact ⟨rfl, rfl⟩
    · exact horphan
  | recover =>
    rcases hs with rfl
    refine ⟨?_, ?_, ?_, ?_⟩
    · exact hopen
    · exact hpin
    · intro h; simp at h
    · exact horphan
  | restart_reclaim p =>
    rcases hs with ⟨hc, _, rfl⟩
    have c := hcrash hc
    refine ⟨?_, ?_, ?_, ?_⟩
    · intro q hq; simp [c.1] at hq
    · intro q hq; simp [c.2] at hq
    · intro _; exact c
    · intro q hq ho
      change q ∈ insert s.reclaimed p at hq
      change q ∈ erase s.orphans p at ho
      rw [mem_insert_iff] at hq
      rw [mem_erase_iff] at ho
      rcases hq with rfl | hq
      · exact ho.2 rfl
      · exact horphan q hq ho.1

theorem inv_reachable {s : State} (h : Reachable sys s) : Inv s :=
  invariant_of_inductive (fun s h => inv_init s h)
    (fun _ _ _ hi hs => inv_step hi hs) h

/-- `no_open_backing_reclaimed`: an open handle keeps its backing file. -/
theorem no_open_backing_reclaimed {s : State} (h : Reachable sys s) :
    ∀ p, p ∈ s.handles → p ∉ s.reclaimed :=
  (inv_reachable h).1

/-- A custody pin keeps its backing file even when no open handle remains. -/
theorem pinned_backing_not_reclaimed {s : State} (h : Reachable sys s) :
    ∀ p, p ∈ s.pins → p ∉ s.reclaimed :=
  (inv_reachable h).2.1

/-- `post_crash_orphan_reclaim_safe`: after a crash no handle or pin
    survives, so the orphan reclaim guard (not open, not pinned) always
    holds for every orphan. -/
theorem post_crash_orphan_reclaim_safe {s : State} (h : Reachable sys s)
    (hc : s.crashed = true) :
    s.handles = [] ∧ s.pins = [] ∧
      (∀ p, p ∈ s.orphans → p ∉ s.handles ∧ p ∉ s.pins) := by
  have hi := inv_reachable h
  have c := hi.2.2.1 hc
  exact ⟨c.1, c.2, by simp [c.1, c.2]⟩

/-- A reclaim step only removes an orphan that no handle or pin holds. -/
theorem reclaim_guard {s s' : State} {p : Nat}
    (_h : Reachable sys s) (hs : sys.step s (.reclaim p) s') :
    p ∈ s.orphans ∧ p ∉ s.handles ∧ p ∉ s.pins := by
  simp [sys] at hs
  exact ⟨hs.1, hs.2.1, hs.2.2.1⟩

/-- After a crash, every detached orphan is safely reclaimable. -/
theorem post_crash_reclaim_enabled {s : State} {p : Nat}
    (h : Reachable sys s) (hc : s.crashed = true) (hp : p ∈ s.orphans) :
    ∃ s'', sys.step s (.reclaim p) s'' := by
  have safe := post_crash_orphan_reclaim_safe h hc
  have hnh := (safe.2.2 p hp).1
  have hnp := (safe.2.2 p hp).2
  refine ⟨{ s with orphans := erase s.orphans p,
                   reclaimed := insert s.reclaimed p }, ?_⟩
  simp [sys, hp, hnh, hnp]

/-- A valid trace ends with every open and pinned backing file kept. -/
theorem valid_trace_custody {s0 s1 : State} {τ : List Act}
    (ht : ValidTrace sys s0 τ s1) :
    (∀ p, p ∈ s1.handles → p ∉ s1.reclaimed) ∧
    (∀ p, p ∈ s1.pins → p ∉ s1.reclaimed) := by
  have hi := inv_reachable (reachable_of_valid_trace ht)
  exact ⟨hi.1, hi.2.1⟩

end ProtocolProofs.OverlayCustody
