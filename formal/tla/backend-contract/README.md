# TLA+ Formal Verification for `#525` Storage & Distributed Plugin Coordination

This directory holds the bounded TLA+ specifications and TLC v1.8.0 model
configurations for the `#525` unified storage backend contract (`CatalogBackend`,
`ExternalPackStore`, Hybrid PostgreSQL Schema 9) and distributed database plugin
coordination (`catalog_outbox`, `CommitWake`, `PluginCursor`, `CircuitBreaker`,
`LanceDbDriver`).

## Models and Verified Results (TLC v1.8.0)

| Spec | Config | Expected | States Generated | Distinct States | Trace | What it proves / exposes |
| --- | --- | --- | ---: | ---: | ---: | --- |
| `HybridStorageContract.tla` | `HybridStorageSafe.cfg` | `pass` | 38,076 | 11,212 | — | All 7 storage & Schema-9 invariants hold across concurrent writers, lost acks, corrupt keys, slot aliasing, compactions, retries, and aborts |
| `HybridStorageContract.tla` | `HybridStorageMutSeparateTx.cfg` | `violates:NoCrashSplitCommitAndOutbox` | 11,044 | 5,294 | 6 states | **Gap 4**: separate `register` / `append_outbox` / `bind_attempt` transactions split on crash; fixed by `PostgresHybridCatalog::register_committed_with_outbox` |
| `HybridStorageContract.tla` | `HybridStorageMutNoGenFence.cfg` | `violates:NoCrossGenRegister` | 9,459 | 4,753 | 7 states | Skipping `CatalogPublication.catalog_generation` fence permits stale-generation registration |
| `HybridStorageContract.tla` | `HybridStorageMutSkipReadback.cfg` | `violates:NoMismatchedExternalBytes` | 11,376 | 5,411 | 8 states | Skipping bounded `read_pack` verification on `AlreadyExists` registers corrupted bytes |
| `HybridStorageContract.tla` | `HybridStorageMutDeleteOnAbort.cfg` | `violates:NoDanglingExternalRef` | 15,857 | 7,573 | 7 states | Deleting an external blob on abort breaks another writer sharing the same content-addressed key (`DisabledRetirement`) |
| `HybridStorageContract.tla` | `HybridStorageMutNoStoreIdCheck.cfg` | `violates:NoCrossStoreConfirmation` | 3,951 | 2,427 | 4 states | Omitting `ExternalStoreId` check at `register` permits cross-store confirmation |
| `HybridStorageContract.tla` | `HybridStorageMutNoUniqueSlot.cfg` | `violates:NoDuplicateSlot` | 38,048 | 11,224 | 7 states | Omitting unique `object_location_slot` check permits cross-batch slot aliasing |
| `HybridStorageContract.tla` | `HybridStorageMutNoAttemptFinality.cfg` | `violates:AttemptFinalityMonotonic` | 1,517 | 1,097 | 6 states | Omitting `attempt_binding` finality check allows `Aborted`/`Committed` mutation |
| `OutboxAndCursorCoord.tla` | `OutboxAndCursorSafe.cfg` | `pass` | 17,333,498 | 2,616,814 | — | Advisory-locked PG outbox MVCC + rollback gaps + unrelated open cluster tx + `CommitWake` + `PluginCursor` satisfy all 4 invariants |
| `OutboxAndCursorCoord.tla` | `OutboxAndCursorMutNoAdvisoryLock.cfg` | `violates:NoOutboxGap` | 45,772 | 13,804 | 9 states | Without `pg_advisory_xact_lock`, `xid8` vs `commit_seq` inversion permanently skips committed outbox rows even with `pg_snapshot_xmin` |
| `OutboxAndCursorCoord.tla` | `OutboxAndCursorMutGenRewindCursor.cfg` | `violates:CursorCommitSeqMonotonic` | 2,056 | 1,030 | 5 states | **Gap 1**: `PluginCursor::validate_and_advance` rewound `commit_seq` across a `catalog_generation` bump; fixed in `plugin/cursor.rs` |
| `OutboxAndCursorCoord.tla` | `OutboxAndCursorMutCommitWakeOrder.cfg` | `violates:CommitWakeNoLostSignal` | 51,959 | 15,267 | 9 states | Flipping `pending.swap(true)` before `latest_seq.fetch_max` loses wakeups |
| `OutboxAndCursorCoord.tla` | `OutboxAndCursorMutClusterXminStall.cfg` | `violates:NoUnrelatedTxOutboxStall` | 3,215 | 1,406 | 5 states | **Gap 5**: gating `poll_outbox_contiguous` on cluster-wide `pg_snapshot_xmin` stalled outbox delivery behind unrelated open transactions; fixed in `hybrid_helpers.rs` (relying on `pg_advisory_xact_lock` + PG `ProcArrayEndTransaction < LockReleaseAll` commit ordering) |
| `PluginDriverAndBreaker.tla` | `PluginDriverSafe.cfg` | `pass` | 20,485 | 4,680 | — | Epoch-guarded `CircuitBreaker` (incl. `HalfOpen` probe expiry & fail-trip epoch bump) + serialized, version-reserving, generation-fenced `LanceDbDriver` satisfy all 6 invariants |
| `PluginDriverAndBreaker.tla` | `PluginDriverMutNoBreakerEpoch.cfg` | `violates:NoStaleBreakerClose` | 1,572 | 670 | 7 states | **Gap 2**: stale pre-`Open` caller closed `HalfOpen` prematurely; fixed with `try_acquire`/`record_ok_epoch`/`record_failure_epoch` in `plugin/runtime.rs` |
| `PluginDriverAndBreaker.tla` | `PluginDriverMutNoAdvancePutVer.cfg` | `violates:NoManifestLivelock` | 675 | 281 | 3 states | **Gap 3a**: `Uncertain` S3 PUT left `manifest_version` stuck, causing permanent `412 Conflict` livelock; fixed with pre-PUT `next_put_version` reservation |
| `PluginDriverAndBreaker.tla` | `PluginDriverMutLanceOutOfOrder.cfg` | `violates:NoTornReadBarrier` | 2,039 | 875 | 4 states | **Gap 3b**: concurrent `apply_delta` advanced `applied_seq` out of order, tearing `ReadBarrier` and dropping older fork-visible `branch_refs`; fixed with armed `ApplyInFlightGuard` serialization, same-batch last-wins coalescing, and sorted history insertion |
| `PluginDriverAndBreaker.tla` | `PluginDriverMutNoPostGenFence.cfg` | `violates:NoStaleGenManifestApply` | 1,723 | 654 | 5 states | **Gap 3c**: post-PUT check verified only `store_id`, not `generation`; fixed in `plugin/drivers/lancedb.rs` |

Total Safe states explored: **17,392,059 states generated / 2,632,706 distinct states**, 0 invariant violations, 0 deadlocks.

## Running Locally

```bash
JAVA_BIN=/path/to/java TLA_JAR=/path/to/tla2tools.jar bash formal/tla/backend-contract/check.sh
```

Verified with OpenJDK 21 and `tla2tools.jar` v1.8.0 (SHA-256
`31fe0a81bb10c68f42b1a3fbfb9b3134122e866bfe6191869291b4d41a55191c`).
