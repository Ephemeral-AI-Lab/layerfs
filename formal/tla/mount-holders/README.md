# `mount-holders` (`MountHolders.tla`)

Models mount-holder `gc_intent` rows on `src/layerfs` `main` (`325c8815a31d51`), reflecting merged fixes `#1349` (for `#1296`) and `#1422` (for `#1297`).

| TLA+ Action | Rust Code on `main` | Notes |
| --- | --- | --- |
| `MountAndRegister` | `engine/crates/layerfs-persistence/src/gc/admission/mount.rs` (placed via `control/crates/layerfs-sandbox/src/route/place.rs:35`) | Records current `machine_incarnation` and `sandbox_generation` in `gc_intent`. |
| `Unmount` | `control/crates/layerfs-store/src/admin/route/mount_intents.rs:47` (`release_or_mark`) | Ends intent on normal unmount. |
| `DaemonCrash` | `control/crates/layerfs-sandbox/src/route/place.rs:45` (`ProcessState::Gone` detection branch) | Daemon process gone while Sandbox record stays at same generation. |
| `ReclaimDaemon` | `control/crates/layerfs-sandbox/src/lifecycle/serve.rs:830-843`, `destroy.rs:466-588`, `mount_intents.rs:80-133` | `#1349` ends reclaimed Workspaces' intents via `end_reclaimed` (`built_ins::forget_gone` discards PG `HandBack` intentionally). |
| `MachineStopAndRestart` | `control/crates/layerfs-sandbox/src/lifecycle/machine_stop.rs:171-195` (`ended`), `status/inventory.rs:113-126` (`stores_on`) | Writes tombstone; SQLite reconcile runs on start (`stores_on` is SQLite-only); PostgreSQL leaves row for doctor-guided repair (`#1422`). |
| `ObserverSettle` | `core/crates/layerfs-history/src/admission/authority.rs:235-300`, `engine/crates/layerfs-persistence/src/gc/admission/place.rs:174-219` | Shared Store downgrades `Dead -> Uncertain` so cloned homes cannot kill live holders. |
| `OperatorRepair` | `control/crates/layerfs-inspect/src/doctor/probe/store/mount_holders.rs:246-304` (`judge`, `repair_by_hand`) | Doctor names plain `settle`/`release` remedy for ended PostgreSQL rows (`#1422`). |
| `RemoveBranch` / `CompactStore` | `engine/crates/layerfs-persistence/src/gc/admission/intents.rs:1-41` | Refused while any `present` row protects the target. |

## Abstracted Away

`OwnerView` PID/boot details beyond `rowOwnerAlive`, audit paging, independent bumps of `machInc` vs `sbGen`, operator misjudgment under cloned homes (`ClonedHomeExists = TRUE`), and compaction's internal rebuild (note: `intents.rs:33-36` comment is stale; compaction carries no `PlaceView`). `OnlyOwnerMutatesLive` aliases `LiveMountProtected`, and `RawPlaceLivenessAt` assumes `sbRetired <= rowSbGen[m]` (unreachable above it in this spec, whereas `authority.rs:268-270` returns `Uncertain`).
