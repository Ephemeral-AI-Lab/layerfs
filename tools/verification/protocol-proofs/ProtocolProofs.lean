import FlowLean.Protocol
import FlowLean.Audit
import ProtocolProofs.StoreGc
import ProtocolProofs.FusedCommit
import ProtocolProofs.OverlayCustody

open FlowLean.Audit

#flowlean_audit ProtocolProofs.StoreGc
#flowlean_audit ProtocolProofs.FusedCommit
#flowlean_audit ProtocolProofs.OverlayCustody

#flowlean_audit_theorems [
  ProtocolProofs.StoreGc.no_live_pack_deleted,
  ProtocolProofs.StoreGc.mounted_pack_held,
  ProtocolProofs.StoreGc.intent_pack_held,
  ProtocolProofs.StoreGc.mark_within_epoch,
  ProtocolProofs.StoreGc.epoch_monotone,
  ProtocolProofs.StoreGc.stale_mark_cannot_remove,
  ProtocolProofs.StoreGc.remove_guard,
  ProtocolProofs.StoreGc.valid_trace_keeps_live_packs,
  ProtocolProofs.FusedCommit.no_partial_commit_visible,
  ProtocolProofs.FusedCommit.staged_root_invisible,
  ProtocolProofs.FusedCommit.stale_generation_cannot_commit,
  ProtocolProofs.FusedCommit.stale_generation_write_rejected,
  ProtocolProofs.FusedCommit.epoch_monotone,
  ProtocolProofs.FusedCommit.trace_epoch_monotone,
  ProtocolProofs.FusedCommit.commit_at_current_epoch,
  ProtocolProofs.FusedCommit.crash_no_partial_commit,
  ProtocolProofs.FusedCommit.valid_trace_no_partial,
  ProtocolProofs.OverlayCustody.no_open_backing_reclaimed,
  ProtocolProofs.OverlayCustody.pinned_backing_not_reclaimed,
  ProtocolProofs.OverlayCustody.post_crash_orphan_reclaim_safe,
  ProtocolProofs.OverlayCustody.reclaim_guard,
  ProtocolProofs.OverlayCustody.post_crash_reclaim_enabled,
  ProtocolProofs.OverlayCustody.valid_trace_custody
]
