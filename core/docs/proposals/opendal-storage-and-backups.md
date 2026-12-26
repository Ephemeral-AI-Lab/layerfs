# Apache OpenDAL 0.60.0 for Backup Buckets and Hybrid PostgreSQL Stores

> **Status:** Proposal (open decisions remain — see [§8 Open Decisions](#8-open-decisions)).
> Written against `main` at `269d464`; implemented by the commits on
> `xuanwo/opendal-integration` that land with this file. Where code differs
> from this text, the source and `docs/architecture/` govern.

## 1. Summary

Integrate modular **Apache OpenDAL 0.60.0** (`opendal-core`, `opendal-service-s3`,
`opendal-service-gcs`, `opendal-service-azblob`, `opendal-http-transport-reqwest`)
at two storage boundaries while keeping `core/` completely free of network and
transport dependencies:

1. **Backup buckets (`control/crates/layerfs-store`)**: Replace the hand-written
   HTTP/1.1 + SigV4 + XML + multipart stack (`backup/s3_api/`) with one
   `OpenDalDriver` implementing the sealed `Driver` trait and OpenDAL-backed
   `probe` / `write_test` diagnostics, supporting MinIO, Cloudflare R2, S3, GCS,
   and Azure Blob (`-896` production LOC).
2. **Hybrid PostgreSQL Stores (`engine/crates/layerfs-persistence`)**: Add a
   dedicated, create-only Hybrid PostgreSQL Store mode that keeps history,
   indexes, `pack.directory`, `pack.record_index`, and `PackDomain::Metadata`
   bodies inline in PostgreSQL while storing immutable `PackDomain::Payload`
   (`Chunk`, `WholeFile`, `Singleton`) packs in S3-compatible object storage via
   OpenDAL (`+1,417` production LOC, `0` changes in `core/`).

Combined net delta is `+521` production LOC (`303,103 -> 303,624`) with zero new
workspace crates and zero OpenDAL dependencies in guest worker builds
(`layerfs-cli --no-default-features`).

## 2. Problem

1. **PostgreSQL payload BLOB scaling** *(Verified in source)*: PostgreSQL Stores
   persist every `pack.body` (`bytea STORAGE EXTERNAL`) inline in PostgreSQL.
   Multi-branch agent artifacts inflate database storage, WAL/replication traffic,
   TOAST autovacuum work, and full-table compaction copies (`lfs_gc_<hex>`).
2. **Hand-written backup protocol stack** *(Verified in source)*: `backup/s3_api/`
   maintained ~2,039 LOC of custom HTTP/1.1 framing, keep-alive pooling, SigV4
   signing, XML parsing, and multipart control for only MinIO and R2, blocking
   standard AWS S3, GCS, and Azure Blob support.

## 3. Shared OpenDAL 0.60.0 Contract

Both boundaries share the same transport and security invariants:

| Invariant | Mechanism | Source |
| --- | --- | --- |
| **Strict layer direction (`core < engine < control < api`)** | No OpenDAL dependency in `core/`; no new workspace crates; verified by `tools/check_product_boundary.py` | [`Cargo.toml`](../../../Cargo.toml) |
| **One attempt, no implicit replay** | No `RetryLayer`; custom `reqwest::Client` injected via `HttpTransporter` with `redirect::Policy::none()`, `retry::never()`, `no_proxy()`, `tls_backend_native()`, and explicit connect/read timeouts | [`backup/opendal/transport.rs:11-36`](../../../control/crates/layerfs-store/src/backup/opendal/transport.rs#L11-L36), [`blobs/opendal.rs:27-57`](../../../engine/crates/layerfs-persistence/src/backend/postgresql/blobs/opendal.rs#L27-L57) |
| **Explicit static credentials only** | Ambient discovery disabled (`disable_config_load()`, `disable_ec2_metadata()`); static credentials supplied explicitly via `reqsign 0.21`; secrets never written to SQL or error strings | [`blobs/opendal.rs:30-37`](../../../engine/crates/layerfs-persistence/src/backend/postgresql/blobs/opendal.rs#L30-L37), [`blobs.rs:28-35`](../../../engine/crates/layerfs-persistence/src/backend/postgresql/blobs.rs#L28-L35) |
| **RFC-9605 capability fail-fast** | Required `op.info().capability()` flags verified before any network I/O | [`backup/opendal/driver.rs:48-61`](../../../control/crates/layerfs-store/src/backup/opendal/driver.rs#L48-L61), [`blobs/opendal.rs:51-55`](../../../engine/crates/layerfs-persistence/src/backend/postgresql/blobs/opendal.rs#L51-L55) |
| **Guest worker isolation** | `layerfs-cli --no-default-features` excludes OpenDAL and `reqwest` from normal dependencies | [`control/crates/layerfs-store/Cargo.toml`](../../../control/crates/layerfs-store/Cargo.toml), [`engine/crates/layerfs-persistence/Cargo.toml`](../../../engine/crates/layerfs-persistence/Cargo.toml) |

## 4. Backup Buckets over OpenDAL

### 4.1 Public Semantics & Delta

- Existing `http(s)://<host>/<bucket>/<prefix>` (MinIO) and
  `r2://<account>/<bucket>/<prefix>[?jurisdiction=...]` records, secrets, and
  `same_place()` key rotation semantics remain backward-compatible.
- Adds `s3://<bucket>/<prefix>[?region=...&endpoint=...]`, `gs://<bucket>/<prefix>`,
  and `azblob://<account>/<container>/<prefix>` ([`providers/cloud.rs`](../../../control/crates/layerfs-store/src/backup/providers/cloud.rs)).
- `backup/bucket/pieces.rs` (SHA-256 + manifest-last), `backup/copy/`, and
  `backup/jobs/` remain unchanged.

### 4.2 Design & Failure Semantics

- **`OpenDalDriver`** ([`backup/opendal/driver.rs`](../../../control/crates/layerfs-store/src/backup/opendal/driver.rs))
  implements the sealed `Driver` trait over a shared Tokio runtime, checking
  `progress::check_stop()` around stream reads/writes and running `writer.abort()`
  inside `progress::unstoppable(...)` on failure or stop. Azure metadata keys
  apply reversible `lf_` + `_`/`-` translation to satisfy Azure naming rules.
- **Transport wrapper (`Checked` & `Pages`)** ([`backup/opendal/transport.rs:42-135`](../../../control/crates/layerfs-store/src/backup/opendal/transport.rs#L42-L135)):
  - Re-checks `progress::check_stop()` before every HTTP request (including multipart completion).
  - Maps `reqwest::Error::is_connect()` to `Unavailable`, `5xx` and unknown I/O
    to `Uncertain`, `4xx` to `Refused` (extracting only whitelisted `probe::KNOWN`
    codes from small bodies `<= 16 KiB`), and `404` to `Missing` **except**
    `NoSuchBucket`, which stays `Refused { status: 404, code: "NoSuchBucket" }`.
  - Rejects any ranged GET whose response is not `206 PARTIAL_CONTENT` or whose
    `Content-Range` disagrees with the requested byte span (`Integrity`).
  - `Pages` bounds exact HTTP listing pages (`1` for `diagnostic_list`,
    `MAX_LIST_PAGES` for `list`), guarding against empty-page continuation loops.
- **Diagnostics** ([`backup/opendal/driver/diagnostics.rs`](../../../control/crates/layerfs-store/src/backup/opendal/driver/diagnostics.rs)):
  - Each step executes under one absolute `tokio::time::timeout_at(until)` budget.
  - `probe` sends at most one `lister_with("").limit(1)` page.
  - `write_test` creates `_layerfs_doctor/<256-bit-token>` with `if_not_exists(true)`,
    verifies exact body bytes and `layerfs-doctor` metadata, and deletes by exact
    `version` when the service returns one and supports versioned read/delete
    (or by the verified unique token key on unversioned buckets), reporting
    `retained` if cleanup cannot be confirmed.

### 4.3 Simplification & Mechanism Necessity

Retiring `backup/s3_api/` drops three mechanisms whose necessity audit showed no
end-user recovery dependency *(Verified in source)*:
- `RemoteError::PartsLeft { upload_id }`: had no structured consumer outside unit
  tests (`backup/bucket/record.rs` flattened it to generic `Failed` text).
- Mandatory `GET /<bucket>?versioning` precheck: coupled diagnostics exclusively
  to S3 admin APIs despite `_layerfs_doctor/<256-bit-token>` + `If-None-Match: *`
  already preventing overwrites of user objects.
- Per-socket byte-counting assertions locked to custom TCP buffering: replaced by
  contract tests asserting no retries/redirects, stop-before-publish, and abort
  on failure.

## 5. Hybrid PostgreSQL + OpenDAL Pack Store

### 5.1 Public Semantics & Delta

- Existing SQLite and inline PostgreSQL (schema 8) Stores are untouched; there is
  no in-place conversion between inline and Hybrid modes.
- A Hybrid Store is created explicitly via `store connect` with `--blob-store`
  (`s3://`, `minio://`, or `r2://`) and `--blob-config-from` (private file with
  endpoint, region, access key, secret key, and optional retention seconds;
  see [`docs/architecture/engine/store/hybrid.md`](../../../docs/architecture/engine/store/hybrid.md)).
- Writable connections **require `synchronous_commit >= local`** (`off` refused at
  open) so a PostgreSQL crash cannot roll back a committed compaction swap after
  retired blobs have been deleted.
- Credentials live under `secret/login` (4,096 B cap) and travel to Sandbox
  daemons via the existing private setup file (8,192 B cap, scrubbed after load;
  [`daemon_setup.rs:110`](../../../engine/crates/layerfs-protocol/src/provision/daemon_setup.rs#L110)).

### 5.2 Schema & Static Routing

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

**Why this structure (mechanism necessity):**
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

### 5.3 Write, Read, Compaction & Doctor Invariants

1. **Two-phase publication** ([`blobs.rs:133-220`](../../../engine/crates/layerfs-persistence/src/backend/postgresql/blobs.rs#L133-L220),
   [`provider.rs:594`](../../../engine/crates/layerfs-persistence/src/backend/postgresql/objects/provider.rs#L594),
   [`fused.rs:205`](../../../engine/crates/layerfs-persistence/src/backend/postgresql/history/fused.rs#L205)):
   - Every publication (`publish`, `publish_captured`, `publish_captured_after`,
     `fused::commit`, in-lane `step_save`) uploads `Payload` packs with
     `if_not_exists(true)` **before** executing PostgreSQL writes.
   - On `ConditionNotMatch`, the store reads back the existing object and verifies
     full byte equality (never length-only); mismatch fails `Malformed`.
   - A thread-local lexical `Receipt` (`!Send`) shares confirmed `(pack_id, digest)`
     pairs across a Fused Commit attempt and its `Fused::Race` / `Overflow` fallback
     without changing `core` traits.
   - Stage-1 upload failures occur strictly before PostgreSQL writes and return
     deterministic `ContinuityUnavailable` (not `UnknownOutcome`), preventing
     phantom Commit retention in `resolve.rs`.
2. **Reads** ([`provider.rs:366`](../../../engine/crates/layerfs-persistence/src/backend/postgresql/objects/provider.rs#L366),
   [`read.rs:270`](../../../engine/crates/layerfs-persistence/src/backend/postgresql/objects/read.rs#L270),
   [`carried_packs.sql`](../../../engine/crates/layerfs-persistence/sql/postgresql/metadata/chain/carried_packs.sql)):
   - `carried_packs.sql` skips kind-3 Chunk inline reads when `body IS NULL`.
   - `read_packs` and `read_pack_selection` authenticate complete SHA-256 digests;
     `read_groups`, `read_groups_classified`, and `read_scoped_pack` preserve
     caller range plans, `short` clamping, input order, and per-pack error isolation.
   - External reads hold their PostgreSQL read transaction (`AccessShareLock` on
     `pack`) across the OpenDAL GET so compaction swaps drain conflicting readers.
3. **Compaction & deferred deletion** ([`retirement.rs`](../../../engine/crates/layerfs-persistence/src/backend/postgresql/compact/retirement.rs),
   [`swap.rs:134`](../../../engine/crates/layerfs-persistence/src/backend/postgresql/compact/swap.rs#L134)):
   - Phase A stages dead Payload blobs and repacked `(pack_id, old_digest, replacement_digest)`
     items in 1,024-row pages outside exclusive locks.
   - Phase B `swap` performs one O(1) `UPDATE` activating the batch at `retired_generation = G + 1`.
   - Phase C (`drain`) deletes retired blobs only when `retired_generation <= catalog_incarnation`
     and `blob_retention_seconds >= 0` has elapsed (default `-1` defers deletion
     indefinitely so operators can align with PostgreSQL backup/PITR retention).
     Aborted Phase-A replacement uploads are cleaned up by `op_id`.
   - Ordinary upload orphans (Stage-1 PUT succeeded, Stage-2 PG failed) are never
     swept by age or `pack_id`, avoiding races with long-lived `IdBlock` reservations.
4. **Doctor** ([`diagnostic/content.rs:39-78`](../../../engine/crates/layerfs-persistence/src/backend/postgresql/diagnostic/content.rs#L39-L78)):
   - `PostgresHandles::verify_payloads` reads every external pack directly from
     OpenDAL and verifies SHA-256, length, `pack.directory` header match, and
     `pack.record_index` re-encoding match.

## 6. Compatibility and Migration

- **SQLite and inline PostgreSQL Stores**: Fully backward-compatible; existing
  schemas, upgrade chains, and storage profiles are unchanged.
- **Backup records**: Existing MinIO and R2 records under `backup/<name>/record.json`
  and `secret/bucket/<name>.json` require zero migration.
- **Hybrid Stores & Cloning**: `clone_guard` rejects differently named database or
  schema copies; operators must not run two writable copies of identically named
  physical clones against the same `<store_instance_id>` prefix. Restored backups
  must pair with bucket retention/versioning covering the same recovery window.
- **Toolchain**: Workspace `rust-version` advances from `1.85` to `1.95` to adopt
  modular OpenDAL `0.60.0` (`edition = "2024"`).

## 7. Validation & Empirical Evidence

### 7.1 Verification Executed *(Measured on real containers)*

- **Builds & guards**: `cargo +1.95.0 check --workspace --tests --locked`,
  `cargo check --workspace --tests --locked` (`rustc 1.99.1`),
  `cargo build --locked -p layerfs-cli --no-default-features` (guest worker tree
  free of OpenDAL/reqwest), `python3 -B tools/check_product_boundary.py` (2,092
  files, PASS).
- **Path 2 (real MinIO + fake S3)**: 239 Rust tests passed (including 54 bucket
  tests, 50 `store-fault` stage-stop tests, `backup_kill`, `requests`, `rotate`,
  `family`, `write_test`), 12 Node tests passed, 24 `test_linux_bundle.py` tests
  passed.
- **Path 1 (real PostgreSQL 17.12 + MinIO)**: 766 existing persistence tests
  passed (0 failed), 3 new Hybrid integration suites passed ([`hybrid_fused.rs`](../../../engine/crates/layerfs-persistence/tests/history/hybrid_fused.rs),
  [`postgresql_gc/hybrid.rs`](../../../engine/crates/layerfs-persistence/tests/postgresql_gc/hybrid.rs)),
  plus API, Store, CLI, Sandbox daemon, FUSE mount, and full CLI workflow tests.
  Fault injection verified invalid credentials, `Fused::Race` / `Overflow`
  deduplicated staging, multi-wave cancellation, `ConditionNotMatch` corruption
  refusal, repack + interrupted Phase A/B/C recovery, and Doctor tamper/delete
  detection.

### 7.2 Pure PostgreSQL vs Hybrid Measurement *(Measured, local dev build)*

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

**Known verification gaps**: Live cloud transfers on AWS S3, Cloudflare R2, GCS,
and Azure Blob (unit-tested for config/operator construction only); 1.8 GB
release-build benchmark, WAL byte accounting, and live PITR restore drill.

## 8. Open Decisions

1. **Relaxing `one database per Store` (`AGENTS.md`) for explicit Hybrid Stores**
   - *Recommendation*: Accept Hybrid as a distinct, opt-in Store mode alongside
     SQLite and inline PostgreSQL.
   - *Decisive reason*: Eliminates 96%+ of PostgreSQL relation footprint on
     payload-heavy Stores with zero regression to SQLite or inline PostgreSQL.
   - *Closing evidence*: Owner approval of the dual-service durability and
     backup/PITR operational contract in [`hybrid.md`](../../../docs/architecture/engine/store/hybrid.md).
2. **Workspace MSRV bump (`1.85 -> 1.95`)**
   - *Recommendation*: Accept `rust-version = "1.95"` to consume modular
     OpenDAL `0.60.0` (`opendal-core` + individual service crates).
   - *Decisive reason*: Avoids monolithic legacy storage SDK dependencies while
     keeping guest worker builds free of OpenDAL.
   - *Closing evidence*: Maintainer sign-off on release toolchain scripts
     (`tools/linux_bundle.py`, `api/scripts/`).
3. **Future Payload `PACK_LIMIT` enlargement & host-local authenticated read cache**
   - *Recommendation*: Defer to follow-up proposals after release-build 1.8 GB
     benchmarks.
   - *Decisive reason*: Current v1 achieves zero `core/` changes; request-count
     and export-latency trade-offs should be decided on release-build data.
   - *Closing evidence*: 1.8 GB release-build benchmark comparing 256 KiB vs larger
     payload packs and warm multi-Workspace reads.
