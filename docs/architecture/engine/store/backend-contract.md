# Storage backend contract

> **Status:** Current architecture guide (`layerfs-storage::port::backend`, Hybrid PostgreSQL schema 9 `PostgresHybridCatalog`, and `layerfs-persistence::plugin`). Inline providers (`StorageProvider` SQLite Format 5, `PostgresStorage` PostgreSQL Schema 8) continue to implement `PackPersistence` directly and are **not** wrapped in `CatalogBackend`. Cloudflare (`layerfs-project#294`) and external S3/R2 object stores remain future live transports over `ExternalPackStore`.

One publication and read path serves SQLite, inline PostgreSQL, Hybrid
PostgreSQL and Cloudflare-style backends without provider-specific logic in
`Save` or `Reader`.

| | |
| --- | --- |
| Layer | [Core: Physical storage](../../core/physical-storage/README.md) and [Engine: Store](README.md) |
| Crates | `layerfs-storage`, `layerfs-persistence` |
| Source | [`port/backend/`](../../../../core/crates/layerfs-storage/src/port/backend/mod.rs) ([`external.rs`](../../../../core/crates/layerfs-storage/src/port/backend/external.rs), [`catalog.rs`](../../../../core/crates/layerfs-storage/src/port/backend/catalog.rs), [`adapter.rs`](../../../../core/crates/layerfs-storage/src/port/backend/adapter.rs)), [`port/persistence.rs`](../../../../core/crates/layerfs-storage/src/port/persistence.rs), [`storage/publication.rs`](../../../../engine/crates/layerfs-persistence/src/storage/publication.rs) |
| Used by | `Storage`, `Save`, `Reader`; inline providers [`StorageProvider`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/objects/provider.rs) and [`PostgresStorage`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/objects/provider.rs) implement `PackPersistence` directly and share [`validate_publication`](../../../../core/crates/layerfs-storage/src/port/backend/catalog.rs) |

## Picture

```text
  Save seals a batch (Publication)
    |
    v
  PackPersistence
    |
    +-- Inline providers (SQLite, inline PostgreSQL — direct, unwrapped):
    |     validate_publication() -> one catalog transaction
    |       (bytes + locations + dependencies)
    |
    +-- CatalogBackend<C: PackCatalog, E: ExternalPackStore>:
          1. validate_publication() & pre-derive ALL external keys
             (verify store_id binding & unique keys before any upload)
          2. Inline packs    ----------------------------------------+
          3. External packs  -> create_if_absent(key, body)          |
                                 Created       -> confirmed          |
                                 AlreadyExists -> read_pack(key, len)|
                                   verify exact byte equality        |
                                                                     v
                                    CatalogPublication -> catalog.register()
                                      inline bytes + confirmed keys/dirs
                                      + locations + dependencies + ordinals
                                      (head/epoch/gen fences live above in
                                       the history / fused-Commit layer)
```

## Components

| Type / Function | Role | Source |
| --- | --- | --- |
| `PackPlacement` | Backend decision per pack (`Inline` or `External`) | [`external.rs`](../../../../core/crates/layerfs-storage/src/port/backend/external.rs) |
| `ExternalStoreId` | 32-byte identity of one external namespace/bucket, bound into every `ConfirmedExternalPack` and checked by `CatalogBackend::new` and `CatalogPublication::validate` | [`external.rs`](../../../../core/crates/layerfs-storage/src/port/backend/external.rs) |
| `ExternalPackKey` | Validated relative key (`<prefix>/<instance_hex>/<pack_id_hex16>-<sha256_hex>.lfpack`, max 512 bytes); every `/`-separated segment must be non-empty, not `.` or `..`, no leading/trailing `.`, and ASCII `[A-Za-z0-9._-]` only | [`external.rs`](../../../../core/crates/layerfs-storage/src/port/backend/external.rs) |
| `ExternalPackStore` | Write-once external object store (`store_id`, `pack_key`, `create_if_absent(..., deadline)`, bounded `read_pack(..., deadline)`, bounded `read_range(..., expected_total_len, deadline)`); no `delete` or `list` | [`external.rs`](../../../../core/crates/layerfs-storage/src/port/backend/external.rs) |
| `ExternalPackRetirement` / `DisabledRetirement` | Privileged GC-only deletion trait separated from `ExternalPackStore`; external retirement/repacking stays hard-disabled via `DisabledRetirement` | [`external.rs`](../../../../core/crates/layerfs-storage/src/port/backend/external.rs) |
| `ConfirmedExternalPack` | Non-`Clone` linear proof with private fields (`store_id`, `info`, `key`, `directory`, `record_index`), built only by `confirm` / `prepare_publication_with_deadline` after full `directory_group_views` + `record_index` check and exact byte verification | [`external.rs`](../../../../core/crates/layerfs-storage/src/port/backend/external.rs) |
| `CatalogPackLocation` | `Inline { info }` or `External { info, key, directory: Option<Arc<[u8]>>, record_index: Option<Arc<[u8]>> }` returned by `locate_packs` (enabling zero-GET split-pack verification) | [`catalog.rs`](../../../../core/crates/layerfs-storage/src/port/backend/catalog.rs) |
| `protocol.rs` helpers | `CatalogFence`, `AttemptBinding`, `OperationLookup`, `DupCheckState`, `head_publish_allowed`, `encode_pack_record_index`, `verify_pack_record_index`, `verify_split_pack_record`, and `WholePackReclamationEstimate` | [`protocol.rs`](../../../../core/crates/layerfs-storage/src/port/backend/protocol.rs) |
| `PostgresHybridCatalog` | Hybrid PostgreSQL schema 9 (`hybrid_v9.sql`) implementing `PackCatalog` with `body IS NULL` for `domain=1`, `external_key`, canonical pack-identity-bound `record_index` (verified for both same-batch and cross-batch objects), preparation `catalog_generation` fencing on `register`, `object_delta_base`, `attempt_binding`, advisory-lock commit-ordered `catalog_outbox` (with crash-atomic `register_committed_with_outbox` fusing pack registration, outbox append, and pre-bound `attempt_binding(Committed)` in one PostgreSQL transaction alongside standalone `register`/`bind_attempt`/`append_outbox`; full `commit_branch` head fusion remains tracked under `layerfs-project#525` alongside `#1693`), and named schema 8/9 cross-mode refusals; releases DB locks before external I/O | [`hybrid_schema.rs`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/hybrid_schema.rs) |
| `layerfs_persistence::plugin` | Unified non-authoritative database plugin layer: 13 `EngineFamily` paradigms (incl. `CustomSidecar` UDS IPC; stdio process launcher planned), `sanitize.rs`, `NamespaceSandbox`, `PluginCursor` + `contiguous_hwm`, `O(1)` `BranchForkMap`, `ReadBarrier`, `CommitWake`, `BoundedSpillOutbox`, `CircuitBreaker`, `0600` `PluginSecretBroker`, `probe_plugin`, and 10 integrated drivers (live local transports: `PostgresExtDriver::connect_live` via `Connector` TLS/timeout, `RedisValkeyDriver` TCP RESP2 subset, and `UnixSidecarClient` UDS IPC; protocol drivers over `PluginWireExchange`: `LanceDB`, `Apache Druid`, `ClickHouse`, `DuckDB`, `Qdrant` [per-point sequence-ordered coalescing], `Elasticsearch/OpenSearch` [strict `_bulk` per-item JSON acknowledgment], `MySqlTiDb`, `MongoDB`; live cloud/DB clusters untested locally) | [`plugin/mod.rs`](../../../../engine/crates/layerfs-persistence/src/plugin/mod.rs) |
| `CatalogPublication` | Non-`Clone` atomic batch with private fields + getters, constructed and validated with `external_store_id` binding, unique pack IDs/keys, `bases`/`depths` length matching and `release_ordinals` non-overlap | [`catalog.rs`](../../../../core/crates/layerfs-storage/src/port/backend/catalog.rs) |
| `validate_publication` | Shared `Publication` validator reused by both `CatalogBackend::prepare_publication` and `layerfs-persistence` inline providers | [`catalog.rs`](../../../../core/crates/layerfs-storage/src/port/backend/catalog.rs) |
| `PackCatalog` | Authoritative object locations, dependency checks, `external_store_id`, inline pack/group I/O, `register`, `register_captured`, `register_captured_tail` and `publication_peer` | [`catalog.rs`](../../../../core/crates/layerfs-storage/src/port/backend/catalog.rs) |
| `CatalogBackend<C, E>` | Implements `PackPersistence` by composing `PackCatalog` and `Arc<E>` (`ExternalPackStore`), checking matching `store_id` on construction and on `publication_peer` | [`adapter.rs`](../../../../core/crates/layerfs-storage/src/port/backend/adapter.rs) |

Inline providers (`StorageProvider` for SQLite and `PostgresStorage` for
inline PostgreSQL) continue to implement `PackPersistence` directly: zero
object-store calls, zero extra connections, locks or background threads, and
unchanged Store formats, tree IDs, transaction counts and fused Commit support.
Their `storage::publication::validate` helper now delegates directly to
`layerfs_storage::port::validate_publication`, adding checks that non-empty
`bases`/`depths` match `objects.len()` and `release_ordinals` does not overlap
`inode_values`.

## Layer boundary: fences vs. pack registration

Expected-head, project-epoch and Store-generation fences belong to the history
and fused-Commit layer **above** `PackCatalog`. `PackCatalog::register` handles
atomic pack/location/dependency/ordinal registration within one attempt; when a
fused attempt loses a head race before committing, callers reuse the already
prepared `CatalogPublication` without re-uploading external bytes.

## Write path

1. `CatalogBackend::prepare_publication` validates the entire `Publication`
   with `validate_publication` against `catalog.publication_bytes()` and
   `TRANSACTION_ROW_LIMIT`, checks `catalog.external_store_id() ==
   Some(external.store_id())` whenever any pack is placed `External`, and
   pre-derives and de-duplicates **all** external keys before issuing any
   external upload. Empty batches are valid no-op registrations.
2. Each pack placed `Inline` stays inside `CatalogPublication::inline_packs`.
3. Each pack placed `External` goes through `ConfirmedExternalPack::confirm`:
   - `ExternalPackWrite::Created` confirms the object at `key`.
   - `ExternalPackWrite::AlreadyExists` calls `read_pack(key, body.len())` and
     accepts it only when the length-bounded read matches every byte; a short,
     long or mismatched reply returns `PersistenceError::Malformed` before
     catalog registration runs.
   - Any error (including `PersistenceError::Uncertain`) propagates immediately
     with no retry and no deletion. Partial failure after an earlier pack in the
     same batch succeeded leaves the earlier external object as unreferenced
     orphan bytes for future GC.
4. `prepare_publication` seals `external_store_id` and `catalog_generation` via `from_prevalidated` (direct callers on fenced catalogs must use `CatalogPublication::new_with_generation`);
   `catalog.register(&prepared)` (and `register_captured*`) re-validates
   `batch.validate(self.publication_bytes(), self.external_store_id())` and
   commits inline pack bytes, confirmed external keys and directories,
   insert-if-absent object locators (first writer wins), delta-base/dependency
   checks, inode value blocks, signature-ring rows and optional ordinal tail
   release atomically in one catalog transaction.
5. `publish_captured_after` calls `prepare_publication` (uploading external
   packs) **before** waiting on the previous wave's `after` channel; it calls
   `register_captured` only after `after` sends `true`, and returns
   `PersistenceError::Refused { status: "Cancelled" }` without registering
   otherwise.
6. `publication_peer` wraps an optional peer `Arc<dyn PackCatalog>` with the
   same `Arc<E>` external store after verifying matching `external_store_id`.

## Read path

1. Readers resolve object IDs to pack IDs through `locate` / `locate_chains`.
2. `CatalogBackend::read_packs` resolves pack IDs through
   `catalog.locate_packs`. Absent pack IDs are omitted by `locate_packs` and
   reported as `PersistenceError::Missing`. Before fetching any inline or
   external body, `read_packs` sums catalog-reported descriptor lengths and
   refuses multi-pack demands above `DEPENDENCY_PACK_CACHE_BYTES` (or single
   packs above `SINGLETON_PACK_LIMIT`) with `Refused { status: "Capacity" }`
   (or `Malformed` for an invalid single-pack bound). A bucket listing never
   establishes reachability.
3. Inline packs are fetched through `catalog.read_inline_packs` and checked
   against the catalog-reported `PackInfo`.
4. External packs are fetched through `external.read_pack(key, info.length)`
   and authenticated with `PersistedPack::authenticate` (exact length and
   SHA-256 check).
5. `read_groups` and `read_groups_classified` enforce
   `DEPENDENCY_PACK_CACHE_BYTES` / `GROUP_READ_BYTES`, verify `loc.info() ==
   read.pack`, dispatch inline reads through `catalog.read_inline_groups*`, and
   serve external ranged reads via `external.read_range` (`read_groups`
   clamps for `short = true` and rejects overflow when `short = false`;
   `read_groups_classified` enforces `allow_short = false` matching
   `PostgresStorage`). Classified reads report `Missing` and `Malformed`
   (including descriptor mismatches) per pack entry while propagating
   transport and other call-level errors after clearing `out`.
6. `read_pack_selection` and `read_scoped_pack` resolve the single pack through
   `locate_packs`, delegate inline packs to the catalog, and drive
   `PersistedPackRead::acquire` or `AcquiredPackRead::acquire` over
   `external.read_range` capped at `SINGLETON_PACK_LIMIT`
   (`PersistenceError::Malformed` on short or long replies).

## New-path costs on `CatalogBackend`

These costs apply only to callers that wrap a split backend in `CatalogBackend`
(not to direct inline `StorageProvider` / `PostgresStorage` paths):

- **Extra `locate_packs` round trip** on `read_packs`, `read_groups*`,
  `read_pack_selection` and `read_scoped_pack` to resolve placement and
  descriptors before body I/O.
- **Sequential external I/O**: `prepare_publication`, `read_packs` and
  `read_external_group` issue external uploads and reads sequentially in one
  call (no internal batching or concurrency yet).
- **Metadata cloning**: `prepare_publication` clones inline `PublishedPack`
  handles (`Arc` bodies) and metadata row vectors (`objects`, `bases`, `depths`,
  `inode_values`, `signatures`) into `CatalogPublication`.
- **Repeated validation**: `prepare_publication` runs `validate_publication`
  and builds `record_index` before upload (passing `from_prevalidated`), and
  `PackCatalog::register` validates again before acquiring the catalog lock.
- **Orphan bytes on partial batch failure**: if pack N fails upload or
  `register` fails after pack 1..N-1 succeeded, earlier external objects remain
  unreferenced until offline/online GC runs.

## Failure and visibility matrix

| Scenario | Contract outcome | Catalog / head state | External bytes |
| --- | --- | --- | --- |
| Invalid batch (duplicate ID, bad header, oversized, mismatched `bases`/`depths`, overlapping `release_ordinals`) | `Malformed` before upload | Unchanged | No upload issued |
| Key derivation failure or duplicate key on any pack in batch | `Malformed` before upload | Unchanged | No upload issued |
| Cross-store `ConfirmedExternalPack` or mismatched `ExternalStoreId` | `Malformed` at `new` / `validate` / `register` | Unchanged | Untouched |
| Empty batch | Valid no-op | Unchanged | No upload issued |
| Same-key race, identical bytes | `AlreadyExists` -> bounded `read_pack` equal -> registered | Reference committed atomically | Existing object kept |
| Same-key race, mismatched or oversized reply | `Malformed` during `confirm` | `register` not called; no dangling reference | Existing object untouched |
| Lost upload acknowledgement | `Uncertain` propagated; no replay | `register` not called; object unreachable | May exist as unreferenced garbage |
| Partial batch failure or crash between upload and registration | Error propagated or writer stops before `register` | Winning head and tree intact | Earlier packs left as orphan bytes for GC |
| Lost catalog reply after commit | `Uncertain` propagated; no replay | May have committed; fresh reader sees winner | Preserved (never deleted by writer) |
| Duplicate `object_id` across writers | First writer wins; loser receives `Published::lost` | Winner unchanged; Save checks bytes (`Collision` on mismatch) | Preserved |
| Missing dependency (delta base or signature target) | Refused (`LostBase` / `Refused` / `Malformed`) | Whole catalog transaction rolls back | Preserved |
| Absent pack ID in `locate_packs` | `Missing` (or per-entry `Err(Missing)` in `read_groups_classified`) | Unchanged | Not fetched |
| Read demand exceeding `DEPENDENCY_PACK_CACHE_BYTES` (multi-pack) | `Refused { status: "Capacity" }` before body reads | Unchanged | Not fetched |
| Inline pack descriptor mismatch | `Malformed` | Unchanged | Not fetched |
| Stale expected head, epoch or generation (history / fused layer above port) | `HeadMoved` or `Fused::Race` | Winning head left untouched; earlier waves stay valid | Preserved |

## External reclamation (GC)

Writers never delete external objects on failure. Unreferenced bytes are
treated as possible garbage. `ExternalPackStore` exposes no delete or list
operation so external deletion stays disabled until GC enforces all four
preconditions:

1. No live catalog reference reaches the pack key.
2. No pending publication can still commit a reference to the key.
3. No active reader holds a snapshot that can read the key.
4. No retiring key can be reused by a later write.

## Mapping Hybrid PostgreSQL and Cloudflare

| Layout | `PackCatalog` | `ExternalPackStore` | `placement(info)` |
| --- | --- | --- | --- |
| SQLite (current) | `StorageProvider` (direct `PackPersistence`) | None | Always `Inline` |
| Inline PostgreSQL (current) | `PostgresStorage` (direct `PackPersistence`) | None | Always `Inline` |
| Hybrid PostgreSQL (schema 9, implemented) | `PostgresHybridCatalog` (`hybrid_v9.sql`: heads, `attempt_binding`, `xid8` `catalog_outbox`, `pack.record_index`) | `ExternalPackStore` (OpenDAL S3/R2 adapter pending) | `Metadata => Inline`, `Payload => External` |
| Cloudflare Store (`layerfs-project#294`, planned) | Durable Object catalog, heads, serialized transactions | R2 bucket | Always `External` |

In both Hybrid PostgreSQL and Cloudflare layouts, `Save` continues to emit
the same `Publication` batches through `PackPersistence`. Conditional create,
length-bounded read-back confirmation, key derivation, store-ID binding and
range verification stay behind `CatalogBackend` and its `PackCatalog` /
`ExternalPackStore` implementations.

## Demonstration

| Test | Command | Covers |
| --- | --- | --- |
| [`backend_contract.rs`](../../../../core/crates/layerfs-storage/tests/port/backend_contract.rs) | `cargo +1.85.1 test --locked --workspace --test port backend_contract` | Key rules (incl. ASCII charset & seeded oracle), `ExternalStoreId` isolation, inline/hybrid/all-external parity, capacity refusal, inline auth, `Missing` propagation, ranged `read_groups*`, overlapped `publish_captured_after`, `publication_peer`, same-key races, oversized replies, lost upload ack, crash before register, lost catalog reply, fused race reuse, pre-upload key/bounds checks, seeded randomized fault-injection sequence (`0x5250_0001`) |
| [`contract_protocol.rs`](../../../../core/crates/layerfs-storage/tests/port/contract_protocol.rs) | `cargo +1.85.1 test --locked -p layerfs-storage --test port contract_protocol` | S2/S3 validation, `out.clear()`, `short` parity, default `read_inline_groups` dedup/singleton refusal, pre-PUT corrupt dir check, `publication_peer` mismatch, chunked `locate_packs`, `DisabledRetirement`, split-pack verify, `head_publish_allowed`, `AttemptBinding`, and reclamation ratios |
| [`plugin_layer.rs`](../../../../engine/crates/layerfs-persistence/tests/plugin_layer.rs) | `cargo +1.85.1 test --locked -p layerfs-persistence --test plugin_layer` | All 13 `EngineFamily` paradigms, all 10 integrated drivers (incl. local TCP RESP mock for Redis/Valkey and real UDS Sidecar IPC for LanceDB & Druid), `NamespaceSandbox`, `contiguous_hwm`, `BranchForkMap`, `ReadBarrier`, `CommitWake`, `BoundedSpillOutbox`, epoch-guarded `CircuitBreaker`, `0600` secrets, `probe_plugin`, and TLA+ Gap 1–3c regressions |
| [`formal/tla/backend-contract/`](../../../../formal/tla/backend-contract/README.md) | `JAVA_BIN=... TLA_JAR=... bash formal/tla/backend-contract/check.sh` | 3 TLA+ specs (`HybridStorageContract`, `OutboxAndCursorCoord`, `PluginDriverAndBreaker`) with 3 exhaustive Safe configs (2,632,706 distinct states, 0 violations) and 15 Mutant configs proving crash-atomic `register_committed_with_outbox`, advisory-locked stall-free outbox MVCC, monotonic `PluginCursor`, epoch-safe `CircuitBreaker`, and livelock/barrier/fork/generation-safe `LanceDbDriver` |
| [`backend_contract.rs`](../../../../engine/crates/layerfs-persistence/tests/postgresql_gc/backend_contract.rs) | `cargo +1.85.1 test --locked -p layerfs-persistence --test postgresql_gc -- backend_contract` | Shared inline contract on SQLite (`Normal`) and PostgreSQL: atomicity, duplicate IDs, missing dependencies, stale heads, interrupted publication, reopen and `diagnose` |
| [`hybrid_and_plugin_pg.rs`](../../../../engine/crates/layerfs-persistence/tests/postgresql_gc/hybrid_and_plugin_pg.rs) | `cargo +1.85.1 test --locked -p layerfs-persistence --test postgresql_gc -- hybrid_and_plugin` | SQLite external-endpoint refusal, live PG 17 Hybrid schema 9 create/open, schema 8/9 cross-mode refusals, zero open PG tx during external I/O, split-pack reopen, `attempt_binding`, advisory-lock commit-ordered `catalog_outbox`, crash-atomic `register_committed_with_outbox` + rollback atomicity + unrelated-tx non-stalling (Gap 4/5), `DisabledRetirement`, catalog-only reclamation estimate, and live PG 17 `PostgresExtDriver` |
