import FlowLean
import ValuesExtracted
open FlowLean.Aeneas FlowLean.Aeneas.Std

namespace CoreValueProofs

/-!
# Pack layout values over the live Aeneas extraction

Every theorem in this file is stated directly over the functions
`ValuesExtracted` extracts from `layerfs-storage`'s pack layout, and
`#flowlean_audit_bound` (run by `flowlean aeneas-check`) rejects any
theorem whose statement does not mention an extracted constant.
No hand-written copy of the layout arithmetic lives here.
-/

open ValuesExtracted.layerfs_storage

theorem entry_ordinary : pack.layout.directory_entry_len pack.layout.PackLane.Ordinary = .ok (16#usize) := by decide
theorem entry_wholefile : pack.layout.directory_entry_len pack.layout.PackLane.WholeFile = .ok (4#usize) := by decide
theorem cap_ordinary : pack.layout.directory_capacity pack.layout.PackLane.Ordinary = .ok (256#usize) := by decide
theorem area_ordinary : pack.layout.body_area_offset pack.layout.PackLane.Ordinary = .ok (280#usize) := by decide
theorem area_wholefile : pack.layout.body_area_offset pack.layout.PackLane.WholeFile = .ok (88#usize) := by decide
theorem area_singleton : pack.layout.body_area_offset pack.layout.PackLane.Singleton = .ok (40#usize) := by decide
theorem gcl_singleton : pack.layout.PackLane.group_count_limit pack.layout.PackLane.Singleton = .ok (1#usize) := by decide
theorem pack_singleton : pack.layout.PackLane.pack_limit pack.layout.PackLane.Singleton = .ok (16781312#usize) := by decide

theorem sized_16 (lane : pack.layout.PackLane) (g res : Std.Usize)
    (hentry : pack.layout.directory_entry_len lane = .ok (16#usize))
    (h : pack.layout.sized_body_offset lane g = .ok res) :
    res.val = 24 + 16 * g.val := by
  unfold pack.layout.sized_body_offset at h
  rw [hentry] at h
  simp only [Bind.bind, RustM.bind] at h
  cases hm : (16#usize * g : RustM Std.Usize) with
  | fail _ => simp [hm] at h
  | div => simp [hm] at h
  | ok b =>
    rw [hm] at h
    have h1 := uMul_sound hm
    have h2 := uAdd_sound h
    simp [Unsigned.mkLit, pack.layout.HEADER_LEN] at h1 h2
    omega

theorem sized_whole (g res : Std.Usize)
    (h : pack.layout.sized_body_offset pack.layout.PackLane.WholeFile g = .ok res) :
    res.val = 24 + 4 * g.val := by
  have hentry : pack.layout.directory_entry_len pack.layout.PackLane.WholeFile = .ok (4#usize) := by decide
  unfold pack.layout.sized_body_offset at h
  rw [hentry] at h
  simp only [Bind.bind, RustM.bind] at h
  cases hm : (4#usize * g : RustM Std.Usize) with
  | fail _ => simp [hm] at h
  | div => simp [hm] at h
  | ok b =>
    rw [hm] at h
    have h1 := uMul_sound hm
    have h2 := uAdd_sound h
    simp [Unsigned.mkLit, pack.layout.HEADER_LEN] at h1 h2
    omega

theorem sized_ordinary_props (g res : Std.Usize)
    (h : pack.layout.sized_body_offset pack.layout.PackLane.Ordinary g = .ok res) :
    res.val = 24 + 16 * g.val ∧ 24 ≤ res.val ∧ res.val % 8 = 0 ∧ res.val % 16 = 8 := by
  have h16 := sized_16 _ _ _ (by decide) h
  omega

theorem append_zero (lane : pack.layout.PackLane) (assembled : Std.Usize)
    (group : pack.layout.EncodedGroup) :
    pack.layout.append_fits lane assembled 0#usize group = .ok (core.result.Result.Ok false) := by
  unfold pack.layout.append_fits
  simp

theorem body_size_eq (group : pack.layout.EncodedGroup) (lane : pack.layout.PackLane) :
    pack.layout.EncodedGroup.body_size group lane =
      .ok (core.result.Result.Ok (alloc.vec.Vec.len group.bytes)) := rfl


theorem entry_chunk : pack.layout.directory_entry_len pack.layout.PackLane.Chunk = .ok (16#usize) := by decide
theorem entry_singleton : pack.layout.directory_entry_len pack.layout.PackLane.Singleton = .ok (16#usize) := by decide
theorem cap_chunk : pack.layout.directory_capacity pack.layout.PackLane.Chunk = .ok (256#usize) := by decide
theorem cap_wholefile : pack.layout.directory_capacity pack.layout.PackLane.WholeFile = .ok (64#usize) := by decide
theorem cap_singleton : pack.layout.directory_capacity pack.layout.PackLane.Singleton = .ok (16#usize) := by decide
theorem area_chunk : pack.layout.body_area_offset pack.layout.PackLane.Chunk = .ok (280#usize) := by decide
theorem gcl_ordinary : pack.layout.PackLane.group_count_limit pack.layout.PackLane.Ordinary = .ok (16#usize) := by decide
theorem gcl_chunk : pack.layout.PackLane.group_count_limit pack.layout.PackLane.Chunk = .ok (16#usize) := by decide
theorem gcl_wholefile : pack.layout.PackLane.group_count_limit pack.layout.PackLane.WholeFile = .ok (16#usize) := by decide
theorem pack_ordinary : pack.layout.PackLane.pack_limit pack.layout.PackLane.Ordinary = .ok (262144#usize) := by decide
theorem pack_chunk : pack.layout.PackLane.pack_limit pack.layout.PackLane.Chunk = .ok (262144#usize) := by decide
theorem pack_wholefile : pack.layout.PackLane.pack_limit pack.layout.PackLane.WholeFile = .ok (262144#usize) := by decide
theorem body_ordinary : pack.layout.PackLane.body_limit pack.layout.PackLane.Ordinary = .ok (65536#usize) := by decide
theorem body_chunk : pack.layout.PackLane.body_limit pack.layout.PackLane.Chunk = .ok (65536#usize) := by decide
theorem body_wholefile : pack.layout.PackLane.body_limit pack.layout.PackLane.WholeFile = .ok (262144#usize) := by decide
theorem body_singleton : pack.layout.PackLane.body_limit pack.layout.PackLane.Singleton = .ok (16781312#usize) := by decide

theorem body_limit_le_pack_limit (lane : pack.layout.PackLane) :
    ∃ b p, pack.layout.PackLane.body_limit lane = .ok b ∧
      pack.layout.PackLane.pack_limit lane = .ok p ∧ b.val ≤ p.val := by
  cases lane with
  | Ordinary => exact ⟨65536#usize, 262144#usize, by decide, by decide, by decide⟩
  | Chunk => exact ⟨65536#usize, 262144#usize, by decide, by decide, by decide⟩
  | WholeFile => exact ⟨262144#usize, 262144#usize, by decide, by decide, by decide⟩
  | Singleton => exact ⟨16781312#usize, 16781312#usize, by decide, by decide, by decide⟩

theorem group_count_limit_bounds (lane : pack.layout.PackLane) :
    ∃ c, pack.layout.PackLane.group_count_limit lane = .ok c ∧ 0 < c.val ∧ c.val ≤ 16 := by
  cases lane with
  | Ordinary => exact ⟨16#usize, by decide, by decide, by decide⟩
  | Chunk => exact ⟨16#usize, by decide, by decide, by decide⟩
  | WholeFile => exact ⟨16#usize, by decide, by decide, by decide⟩
  | Singleton => exact ⟨1#usize, by decide, by decide, by decide⟩

theorem sized_at_limit (lane : pack.layout.PackLane) {lim : Std.Usize}
    (hlim : pack.layout.PackLane.group_count_limit lane = .ok lim) :
    pack.layout.sized_body_offset lane lim = pack.layout.body_area_offset lane := by
  cases lane with
  | Ordinary => rw [gcl_ordinary] at hlim; injection hlim with h; subst h; decide
  | Chunk => rw [gcl_chunk] at hlim; injection hlim with h; subst h; decide
  | WholeFile => rw [gcl_wholefile] at hlim; injection hlim with h; subst h; decide
  | Singleton => rw [gcl_singleton] at hlim; injection hlim with h; subst h; decide

theorem append_fits_at_or_above_limit (lane : pack.layout.PackLane) (assembled group_count : Std.Usize)
    (group : pack.layout.EncodedGroup) {lim : Std.Usize}
    (hlim : pack.layout.PackLane.group_count_limit lane = .ok lim)
    (hge : lim.val ≤ group_count.val) :
    pack.layout.append_fits lane assembled group_count group = .ok (core.result.Result.Ok false) := by
  unfold pack.layout.append_fits
  rw [hlim]
  simp only [Bind.bind, RustM.bind]
  by_cases hz : group_count = 0#usize
  · simp [hz]
  · have hg : group_count ≥ lim := hge
    simp [hz, hg]

theorem append_fits_true (lane : pack.layout.PackLane) (assembled group_count : Std.Usize)
    (group : pack.layout.EncodedGroup) {lim limP : Std.Usize}
    (hlim : pack.layout.PackLane.group_count_limit lane = .ok lim)
    (hlp : pack.layout.PackLane.pack_limit lane = .ok limP)
    (h : pack.layout.append_fits lane assembled group_count group = .ok (core.result.Result.Ok true)) :
    0 < group_count.val ∧ group_count.val < lim.val ∧
      assembled.val + (alloc.vec.Vec.len group.bytes).val ≤ limP.val := by
  have hbs : pack.layout.EncodedGroup.body_size group lane =
      .ok (core.result.Result.Ok (alloc.vec.Vec.len group.bytes)) := rfl
  unfold pack.layout.append_fits at h
  rw [hlim, hlp, hbs] at h
  simp only [Bind.bind, RustM.bind, core.result.Result.Insts.CoreOpsTry.branch,
    core.option.Option.ok_or] at h
  by_cases hz : group_count = 0#usize
  · rw [ite_eq_left hz] at h; simp at h
  by_cases hg : group_count ≥ lim
  · rw [ite_eq_right hz, ite_eq_left hg] at h; simp at h
  · have hlt : group_count.val < lim.val := Nat.lt_of_not_ge hg
    have hpos : 0 < group_count.val := by
      rcases Nat.eq_zero_or_pos group_count.val with hz0 | hpos
      · exfalso
        apply hz
        have hv : group_count.val = 0 := hz0
        cases group_count with
        | mk v b =>
          cases v with
          | zero => rfl
          | succ n => simp at hv
      · exact hpos
    rw [ite_eq_right hz, ite_eq_right hg] at h
    cases hca : Usize.checked_add assembled (alloc.vec.Vec.len group.bytes) with
    | none =>
      rw [hca] at h
      simp only [core.result.Result.Insts.CoreOpsTry_traitFromResidualResult.from_residual,
        core.convert.FromSame] at h
      injection h with h2
      cases h2
    | some val1 =>
      have hval : val1.val = assembled.val + (alloc.vec.Vec.len group.bytes).val := by
        simp only [Usize.checked_add, uCheckedAdd] at hca
        split at hca
        · injection hca with hv; rw [← hv]
        · simp at hca
      rw [hca] at h
      have hdec : decide (val1 ≤ limP) = true := by
        injection h with h2
        injection h2 with h3
      have hle : val1.val ≤ limP.val := of_decide_eq_true hdec
      exact ⟨hpos, hlt, by rw [hval] at hle; exact hle⟩


theorem sized_mono_16 (lane : pack.layout.PackLane) {g1 g2 r1 r2 : Std.Usize}
    (hentry : pack.layout.directory_entry_len lane = .ok (16#usize))
    (h1 : pack.layout.sized_body_offset lane g1 = .ok r1)
    (h2 : pack.layout.sized_body_offset lane g2 = .ok r2)
    (h : g1.val ≤ g2.val) : r1.val ≤ r2.val := by
  rw [sized_16 lane g1 r1 hentry h1, sized_16 lane g2 r2 hentry h2]; omega

theorem sized_ordinary_mono {g1 g2 r1 r2 : Std.Usize}
    (h1 : pack.layout.sized_body_offset pack.layout.PackLane.Ordinary g1 = .ok r1)
    (h2 : pack.layout.sized_body_offset pack.layout.PackLane.Ordinary g2 = .ok r2)
    (h : g1.val ≤ g2.val) : r1.val ≤ r2.val :=
  sized_mono_16 _ (by decide) h1 h2 h

theorem sized_ordinary_all {g r : Std.Usize}
    (h : pack.layout.sized_body_offset pack.layout.PackLane.Ordinary g = .ok r) :
    r.val = 24 + 16 * g.val ∧ 24 ≤ r.val ∧ r.val % 8 = 0 ∧ r.val % 16 = 8 :=
  sized_ordinary_props g r h

theorem sized_chunk_all {g r : Std.Usize}
    (h : pack.layout.sized_body_offset pack.layout.PackLane.Chunk g = .ok r) :
    r.val = 24 + 16 * g.val ∧ 24 ≤ r.val ∧ r.val % 8 = 0 ∧ r.val % 16 = 8 := by
  have h16 := sized_16 _ _ _ (by decide) h
  omega

theorem sized_singleton_all {g r : Std.Usize}
    (h : pack.layout.sized_body_offset pack.layout.PackLane.Singleton g = .ok r) :
    r.val = 24 + 16 * g.val ∧ 24 ≤ r.val ∧ r.val % 8 = 0 ∧ r.val % 16 = 8 := by
  have h16 := sized_16 _ _ _ (by decide) h
  omega

theorem sized_wholefile_all {g r : Std.Usize}
    (h : pack.layout.sized_body_offset pack.layout.PackLane.WholeFile g = .ok r) :
    r.val = 24 + 4 * g.val ∧ r.val % 4 = 0 := by
  have hw := sized_whole g r h
  omega

theorem sized_wholefile_mono {g1 g2 r1 r2 : Std.Usize}
    (h1 : pack.layout.sized_body_offset pack.layout.PackLane.WholeFile g1 = .ok r1)
    (h2 : pack.layout.sized_body_offset pack.layout.PackLane.WholeFile g2 = .ok r2)
    (h : g1.val ≤ g2.val) : r1.val ≤ r2.val := by
  rw [sized_whole g1 r1 h1, sized_whole g2 r2 h2]; omega

theorem sized_at_limit_all (lane : pack.layout.PackLane) :
    pack.layout.sized_body_offset lane (match lane with
      | pack.layout.PackLane.Ordinary => (16#usize)
      | pack.layout.PackLane.Chunk => (16#usize)
      | pack.layout.PackLane.WholeFile => (16#usize)
      | pack.layout.PackLane.Singleton => (1#usize)) =
    pack.layout.body_area_offset lane := by
  cases lane with
  | Ordinary => decide
  | Chunk => decide
  | WholeFile => decide
  | Singleton => decide

theorem append_zero_all (lane : pack.layout.PackLane) (assembled : Std.Usize)
    (group : pack.layout.EncodedGroup) :
    pack.layout.append_fits lane assembled 0#usize group = .ok (core.result.Result.Ok false) :=
  append_zero lane assembled group

theorem append_at_limit_ordinary (assembled group_count : Std.Usize)
    (group : pack.layout.EncodedGroup) (hge : 16 ≤ group_count.val) :
    pack.layout.append_fits pack.layout.PackLane.Ordinary assembled group_count group =
      .ok (core.result.Result.Ok false) :=
  append_fits_at_or_above_limit _ _ _ _ (lim := 16#usize) (by decide) hge

theorem append_at_limit_singleton (assembled group_count : Std.Usize)
    (group : pack.layout.EncodedGroup) (hge : 1 ≤ group_count.val) :
    pack.layout.append_fits pack.layout.PackLane.Singleton assembled group_count group =
      .ok (core.result.Result.Ok false) :=
  append_fits_at_or_above_limit _ _ _ _ (lim := 1#usize) (by decide) hge

theorem append_true_bounds (lane : pack.layout.PackLane) (assembled group_count : Std.Usize)
    (group : pack.layout.EncodedGroup) {lim limP : Std.Usize}
    (hlim : pack.layout.PackLane.group_count_limit lane = .ok lim)
    (hlp : pack.layout.PackLane.pack_limit lane = .ok limP)
    (h : pack.layout.append_fits lane assembled group_count group = .ok (core.result.Result.Ok true)) :
    0 < group_count.val ∧ group_count.val < lim.val ∧
      assembled.val + (alloc.vec.Vec.len group.bytes).val ≤ limP.val :=
  append_fits_true lane assembled group_count group hlim hlp h


end CoreValueProofs
