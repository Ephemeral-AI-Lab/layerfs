# `merge-tx` (`MergeTx.tla`)

Models merge-on-commit custody and fallback termination on `src/layerfs` `main` (`325c8815a31d51`).

| TLA+ Action | Rust Code on `main` | Notes |
| --- | --- | --- |
| `StartMerge` / `FallbackToOurs` | `core/crates/layerfs-content/src/merge/roots.rs:132-138` (`merge_roots`) | Walking `Theirs` may fall back to `Ours` at most once; never cycles back. |
| `KernelLookup` | `engine/crates/layerfs-store-service/src/workspace/commit/live.rs:288-307` (`hold_live`) | Concurrent `LOOKUP` caches a changed regular file on writeback mounts. |
| `PublishMerge` | `engine/crates/layerfs-store-service/src/workspace/commit/merge.rs` | Publishes candidate commit before local root swap. |
| `InstallOrFold` | `live.rs:288-307`, `run.rs:716` (`kernel_checked`), `settle.rs:23-59` (`settle_failure`) | Rechecks kernel refs before install; definite post-publish refusal records `PendingMerge.merge_base = Some(ours)`. |
| `ResumeFromFold` / `ResetInstalled` | `merge.rs:64-95` (`PendingMerge`) | Next merge uses `merge_base` so published edits are never dropped or double-applied. |

## Abstracted Away

Individual inode serials, directory conflict markers, `OVERLAP_WINDOW` chunking, `settle.rs:28` (`uncertain || retired` skipping `merge_base`), non-writeback active-row `LiveConflict`, and `merge_in_lane` (`merge.rs:199-227`). `Terminates` is checked as a state invariant (`fallbackCount <= 1`), not a temporal liveness property.
