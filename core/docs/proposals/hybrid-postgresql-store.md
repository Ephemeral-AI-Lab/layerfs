# Hybrid PostgreSQL Stores over Apache OpenDAL 0.60.0

> **Status:** Proposal (open decisions remain — see [§6 Open Decisions](#6-open-decisions)).
> Builds on the shared `layerfs_persistence::object_store` OpenDAL `0.60.0` layer
> proposed separately for Backup buckets and Cloudflare R2. Existing SQLite and
> inline PostgreSQL Stores keep their public contracts and schemas unchanged.

## 1. Summary

Add a dedicated, create-only **Hybrid PostgreSQL Store** mode in
`engine/crates/layerfs-persistence` powered by modular **Apache OpenDAL 0.60.0**
(`opendal-core`, `opendal-service-s3`, `opendal-http-transport-reqwest`):

- History, indexes, `pack.directory`, `pack.record_index`, and
  `PackDomain::Metadata` bodies stay inline in PostgreSQL.
- Immutable `PackDomain::Payload` (`Chunk`, `WholeFile`, `Singleton`) packs are
  stored in S3-compatible object storage (`s3://`, `minio://`, `r2://`) via the
  shared `layerfs_persistence::object_store` layer.
- `core/crates/` has **zero changes**, no new workspace crate is added, and
  guest worker builds (`layerfs-cli --no-default-features`) exclude OpenDAL and
  `reqwest`.

## 2. Problem

PostgreSQL Stores persist every `pack.body` (`bytea STORAGE EXTERNAL`) inline in
PostgreSQL *(Verified in source)*. Multi-branch agent artifacts inflate database
storage, WAL/replication traffic, TOAST autovacuum work, and full-table
compaction copies (`lfs_gc_<hex>`).

## 3. Architecture & Invariants

### 3.1 Store Mode & Security

- Existing SQLite and inline PostgreSQL (schema 8) Stores are untouched; there is
  no in-place conversion between inline and Hybrid modes.
- A Hybrid Store is created explicitly via `store connect` with `--blob-store`
  (`s3://`, `minio://`, or `r2://`) and `--blob-config-from` (private file with
  endpoint, region, access key, secret key, and optional retention seconds; see
  [`docs/architecture/engine/store/hybrid.md`](../../../docs/architecture/engine/store/hybrid.md)).
- Writable connections **require `synchronous_commit >= local`** (`off` refused at
  open) so a PostgreSQL crash cannot roll back a committed compaction swap after
  retired blobs have been deleted.
- Credentials live under `secret/login` (4,096 B cap), never enter SQL, and
  travel to Sandbox daemons via the private setup file (8,192 B cap, scrubbed
  after load; [`daemon_setup.rs:110`](../../../engine/crates/layerfs-protocol/src/provision/daemon_setup.rs#L110)).
- Transport uses the shared single-attempt OpenDAL `0.60.0` layer
  ([`object_store/client.rs`](../../../engine/crates/layerfs-persistence/src/object_store/client.rs),
  [`object_store/immutable.rs`](../../../engine/crates/layerfs-persistence/src/object_store/immutable.rs)):
  no `RetryLayer`, redirects/retries/proxy discovery disabled, ambient cloud
  credential discovery disabled, strict HTTP `206` + `Content-Range` validation.

### 3.2 Schema & Static Routing

[`hybrid.sql`](../../../engine/crates/layerfs-persistence/sql/postgresql/schema/hybrid.sql)
extends schema 8 at creation time with an immutable trigger on `store_policy`:

```text
PostgreSQL (Metadata, History & Transactions)
  store_policy          storage_mode=1, blob_namespace, store_instance_id (16 B),
                        blob_retention_seconds (-1 = indefinite), clone_guard
  pack                  domain=0 (Metadata): body inline, directory inline
                        domain=1 (Payload):  body NULL, directory + record_index inline
  object_delta_base     sparse (object_id -> base_object_id) for delta rows only
  gc_blob_retirement_*  Phase A staged batches -> Phase B O(1) swap activation
                                  │
                                  │ PackDomain::Payload (domain = 1)
                                  ▼
OpenDAL 0.60.0 (S3 / MinIO / R2)
  key: <prefix>/<store_instance_hex>/<pack_id_hex16>-<sha256_hex>.lfpack
```

**Why this structure:**
- **Static `(storage_mode, PackDomain)` routing**: avoids per-pack tier columns,
  cache invalidation, and `core/crates/layerfs-storage` descriptor changes while
  preserving single-RTT `Ordinary` metadata walks (`WHOLE_PACKS_ALL`).
- **`<pack_id>-<sha256>` under `<store_instance_hex>`**: `repack` reuses `pack_id`
  with a new digest ([`repack.rs`](../../../engine/crates/layerfs-persistence/src/backend/postgresql/compact/repack.rs));
  including both guarantees repacks never overwrite live generation-`G` blobs and
  dead-blob deletion needs no reference counting.
- **Sparse `object_delta_base` + `pack.record_index`** ([`blob_index.rs`](../../../engine/crates/layerfs-persistence/src/backend/postgresql/blob_index.rs),
  [`edges.rs:429`](../../../engine/crates/layerfs-persistence/src/gc/mark/edges.rs#L429)):
  `publish_rows.sql` already receives authoritative delta bases (`$19`). Persisting
  only delta rows (`base IS NOT NULL`) and raw-group record offset directories in
  PostgreSQL lets GC Mark compute both reachability closure and exact kept waste
  strictly inside PostgreSQL's `REPEATABLE READ` snapshot with **0 OpenDAL reads**
  and zero reliance on unauthenticated remote headers.
- **Retained 256 KiB `PACK_LIMIT` & no v1 external cache**: avoids altering
  `layerfs-storage` framing (`TIGHT_GROUPS = 16`, `GROUP_LIMIT = 64 KiB`) and
  avoids unauthenticated cache layers until larger workload measurements justify them.

### 3.3 Publication, Reads, Compaction & Doctor

1. **Two-phase publication** ([`blobs.rs`](../../../engine/crates/layerfs-persistence/src/backend/postgresql/blobs.rs),
   [`provider.rs`](../../../engine/crates/layerfs-persistence/src/backend/postgresql/objects/provider.rs),
   [`fused.rs`](../../../engine/crates/layerfs-persistence/src/backend/postgresql/history/fused.rs)):
   - Every publication (`publish`, `publish_captured`, `publish_captured_after`,
     `fused::commit`, in-lane `step_save`) uploads `Payload` packs with
     `if_not_exists(true)` **before** executing PostgreSQL writes.
   - On `ConditionNotMatch` (HTTP `412`), reads back the existing object and
     verifies full byte equality; mismatch fails `Malformed`.
   - A thread-local lexical `Receipt` (`!Send`) shares confirmed `(pack_id, digest)`
     pairs across a Fused Commit attempt and its `Fused::Race` / `Overflow`
     fallback without changing `core` traits.
   - Stage-1 upload failures occur strictly before PostgreSQL writes and return
     deterministic `ContinuityUnavailable` (not `UnknownOutcome`).
2. **Reads** ([`read.rs`](../../../engine/crates/layerfs-persistence/src/backend/postgresql/objects/read.rs),
   [`carried_packs.sql`](../../../engine/crates/layerfs-persistence/sql/postgresql/metadata/chain/carried_packs.sql)):
   - `carried_packs.sql` skips kind-3 Chunk inline reads when `body IS NULL`.
   - `read_packs` and `read_pack_selection` authenticate complete SHA-256 digests;
     `read_groups`, `read_groups_classified`, and `read_scoped_pack` preserve
     caller range plans, `short` clamping, input order, and per-pack error isolation.
   - External reads hold their PostgreSQL read transaction (`AccessShareLock` on
     `pack`) across the OpenDAL GET so compaction swaps drain conflicting readers.
3. **Compaction & deferred deletion** ([`retirement.rs`](../../../engine/crates/layerfs-persistence/src/backend/postgresql/compact/retirement.rs),
   [`swap.rs`](../../../engine/crates/layerfs-persistence/src/backend/postgresql/compact/swap.rs)):
   - Phase A stages dead Payload blobs and repacked `(pack_id, old_digest, replacement_digest)`
     items in 1,024-row pages outside exclusive locks.
   - Phase B `swap` performs one O(1) `UPDATE` activating the batch at `retired_generation = G + 1`.
   - Phase C (`drain`) deletes retired blobs only when `retired_generation <= catalog_incarnation`
     and `blob_retention_seconds >= 0` has elapsed (default `-1` defers deletion
     indefinitely so operators can align with PostgreSQL backup/PITR retention).
     Aborted Phase-A replacement uploads are cleaned up by `op_id`.
   - Ordinary upload orphans (Stage-1 PUT succeeded, Stage-2 PG failed) are never
     swept by age or `pack_id`, avoiding races with long-lived `IdBlock` reservations.
4. **Doctor** ([`diagnostic/content.rs`](../../../engine/crates/layerfs-persistence/src/backend/postgresql/diagnostic/content.rs)):
   - `PostgresHandles::verify_payloads` reads every external pack directly from
     OpenDAL and verifies SHA-256, length, `pack.directory` header match, and
     `pack.record_index` re-encoding match.

## 4. Compatibility & Migration

- **SQLite and inline PostgreSQL Stores**: Fully backward-compatible; existing
  schemas, upgrade chains, and storage profiles are unchanged.
- **Cloning & PITR**: `clone_guard` rejects differently named database or schema
  copies; operators must not run two writable copies of identically named
  physical clones against the same `<store_instance_id>` prefix. Restored backups
  must pair with bucket retention/versioning covering the same recovery window.
- **Toolchain**: Workspace `rust-version` advances from `1.85` to `1.95` to adopt
  modular OpenDAL `0.60.0` (`edition = "2024"`).

## 5. Validation & Empirical Evidence

### 5.1 Functional & Fault-Injection Verification

- **Real PostgreSQL 17.12 + MinIO**: 766 existing persistence tests passed
  (0 failed), plus new Hybrid integration suites ([`hybrid_fused.rs`](../../../engine/crates/layerfs-persistence/tests/history/hybrid_fused.rs),
  [`postgresql_gc/hybrid.rs`](../../../engine/crates/layerfs-persistence/tests/postgresql_gc/hybrid.rs)),
  API credential-rotation / daemon tests ([`changed_login.rs`](../../../api/crates/layerfs-api/tests/postgres/changed_login.rs)),
  protocol wire tests ([`daemon_setup_records.rs`](../../../engine/crates/layerfs-protocol/tests/wire/daemon_setup_records.rs)),
  Store, CLI, Sandbox daemon, and real FUSE mount tests.
- Fault injection verified invalid credentials, `Fused::Race` / `Overflow`
  deduplicated staging, multi-wave cancellation, `ConditionNotMatch` corruption
  refusal, repack + interrupted Phase A/B/C recovery, and Doctor tamper/delete
  detection.

### 5.2 Pure PostgreSQL vs Hybrid Measurement *(Measured, local dev build)*

Workload: 64 × 512 KiB files + 1 × 8 B file + 1 × 4 MiB file write (66 files,
37,748,744 logical bytes) on local PostgreSQL 17.12 and MinIO containers; object
requests counted via `mc admin trace` across two independent rounds.

| Metric | Pure PG | Hybrid (PG + MinIO) | Notes |
| --- | ---: | ---: | --- |
| PG `pg_total_relation_size` | 40,804,352 B | **1,572,864 B** | **−96.1% (25.9× smaller)** |
| PG `pack` relation | 39,510,016 B | **212,992 B** | **−99.5%** |
| Non-null PG payload bodies | 157 | **0** | 157 objects / 37,789,630 B in MinIO |
| Project Init (R1 / R2) | 684.6 / 967.3 ms | 918.2 / 775.7 ms | 139 PUTs |
| 4 MiB Write + Commit (R1 / R2) | 278.8 / 275.1 ms | **244.0 / 252.6 ms** | 18 PUTs |
| `branch fork` / `file list` / `commit list` | 93.9 / 44.9 / 8.4 ms | 104.7 / 47.4 / 8.5 ms | **0 object requests** |
| `file read` (R1 / R2) | 8.3 / 9.1 ms | 11.2 / 11.1 ms | 1 GET |
| `project export` (R1 / R2) | 273.9 / 317.0 ms | 468.5 / 477.5 ms | 214 GETs |
| `history.mark_gc()` (3 runs) | 21.7 / 16.7 / 14.7 ms | **14.9 / 9.7 / 7.7 ms** | **0 object requests** |
| `store doctor --full` (R1 / R2) | 135.5 / 125.4 ms | 826.2 / 806.2 ms | 157 GETs |

**Known verification gaps**: Live cloud transfers on AWS S3 and Cloudflare R2;
1.8 GB release-build benchmark, WAL byte accounting, and live PITR restore drill.

## 6. Open Decisions

1. **Optional Hybrid PostgreSQL Store mode alongside 3.0 Cloudflare Store**
   - *Recommendation*: Accept Hybrid as a distinct, opt-in Store mode alongside
     SQLite and inline PostgreSQL for non-Cloudflare deployments.
   - *Decisive reason*: Eliminates 96%+ of PostgreSQL relation footprint on
     payload-heavy Stores with zero regression to SQLite or inline PostgreSQL.
   - *Closing evidence*: Owner approval of the dual-service durability and
     backup/PITR operational contract in [`hybrid.md`](../../../docs/architecture/engine/store/hybrid.md).
2. **Future Payload `PACK_LIMIT` enlargement & host-local authenticated read cache**
   - *Recommendation*: Defer to follow-up proposals after release-build 1.8 GB
     benchmarks.
   - *Decisive reason*: The adapter leaves core crate code unchanged; request-count
     and export-latency trade-offs should be decided on release-build data.
