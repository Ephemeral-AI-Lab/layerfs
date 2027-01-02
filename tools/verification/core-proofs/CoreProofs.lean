/-
  Zero-Mathlib core value and accounting proofs for LayerFS.
  Run `LEAN_NUM_THREADS=1 lake build` in this directory.
-/
import FlowLean
import CoreProofs.DeltaChain
import CoreProofs.Values

#flowlean_audit CoreProofs.DeltaChain
#flowlean_audit CoreProofs.Values

#check @CoreProofs.DeltaChain.memoize_walk_exact
#check @CoreProofs.DeltaChain.memoized_depth_cap
#check @CoreProofs.DeltaChain.undercount_can_exceed_cap
#check @CoreProofs.DeltaChain.second_count_closes_gap
#check @CoreProofs.DeltaChain.undercount_witness_default_cap
#check @CoreProofs.DeltaChain.insertArith_bound
#check @CoreProofs.DeltaChain.memo_total_bytes_le_limit
#check @CoreProofs.DeltaChain.insertArith_total_le_limit
#check @CoreProofs.Values.spans_non_overlapping
#check @CoreProofs.Values.spans_tile
#check @CoreProofs.Values.demand_size_bound
#check @CoreProofs.Values.reservation_end_in_range
