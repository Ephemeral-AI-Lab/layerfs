# Storage backend contract

> **Status:** Current architecture guide for the unified catalog and immutable pack contract (`layerfs-storage::port`).

One publication and read path serves SQLite, inline PostgreSQL, Hybrid
PostgreSQL and Cloudflare-style backends without provider-specific logic in
`Save` or `Reader`.

| | |
| --- | --- |
| Layer | [Core: Physical storage](../../core/physical-storage/README.md) and [Engine: Store](README.md) |
| Crates | `layerfs-storage`, `layerfs-persistence` |
| Source | [`port/backend.rs`](../../../../core/crates/layerfs-storage/src/port/backend.rs), [`port/persistence.rs`](../../../../core/crates/layerfs-storage/src/port/persistence.rs), [`storage/publication.rs`](../../../../engine/crates/layerfs-persistence/src/storage/publication.rs) |
| Used by | `Storage`, `Save`, `Reader`, [`StorageProvider`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/objects/provider.rs), [`PostgresStorage`](../../../../engine/crates/layerfs-persistence/src/backend/postgresql/objects/provider.rs) |

## Picture

```text
  Save seals a batch (Publication)
    |
    v
  PackPersistence
    |
    +-- Inline providers (SQLite, inline PostgreSQL):
    |     one catalog transaction (bytes + locations + dependencies)
    |
    +-- CatalogBackend<C: PackCatalog, E: ExternalPackStore>:
          1. validate batch bounds & framing before any upload
          2. Inline packs    --------------------------------+
          3. External packs  -> create_if_absent(key, body)  |
                                 Created       -> confirmed  |
                                 AlreadyExists -> read_pack  |
                                   verify exact bytes        |
                                                             v
                                    CatalogPublication -> catalog.register()
                                      inline bytes + confirmed keys/dirs
                                      + locations + dependencies + heads
```

## Components

| Type | Role | Source |
| --- | --- | --- |
| `PackPlacement` | Backend decision per pack (`Inline` or `External`) | [`port/backend.rs`](../../../../core/crates/layerfs-storage/src/port/backend.rs) |
| `ExternalPackKey` | Validated relative key (`<prefix>/<instance_hex>/<pack_id_hex16>-<sha256_hex>.lfpack`, max 512 bytes) | [`port/backend.rs`](../../../../core/crates/layerfs-storage/src/port/backend.rs) |
| `ExternalPackStore` | Write-once external object store (`pack_key`, `create_if_absent`, `read_pack`, `read_range`); no `delete` or `list` | [`port/backend.rs`](../../../../core/crates/layerfs-storage/src/port/backend.rs) |
| `ConfirmedExternalPack` | Private proof that framing passed and external bytes were created or read back equal | [`port/backend.rs`](../../../../core/crates/layerfs-storage/src/port/backend.rs) |
| `CatalogPublication` | Atomic catalog batch holding inline bodies plus confirmed external descriptors | [`port/backend.rs`](../../../../core/crates/layerfs-storage/src/port/backend.rs) |
| `PackCatalog` | Authoritative heads, object locations, dependency checks, inline pack I/O and `register` | [`port/backend.rs`](../../../../core/crates/layerfs-storage/src/port/backend.rs) |
| `CatalogBackend<C, E>` | Implements `PackPersistence` by composing `PackCatalog` and `ExternalPackStore` | [`port/backend.rs`](../../../../core/crates/layerfs-storage/src/port/backend.rs) |

Inline providers (`StorageProvider` for SQLite and `PostgresStorage` for
inline PostgreSQL) continue to implement `PackPersistence` directly: zero
object-store calls, zero extra connections, locks or background threads, and
unchanged Store formats, tree IDs, transaction counts and fused Commit support.

## Write path

1. `CatalogBackend::prepare_publication` validates the entire `Publication`
   against `catalog.publication_bytes()` and `TRANSACTION_ROW_LIMIT` before
   issuing any external upload.
2. Each pack placed `Inline` stays inside `CatalogPublication::inline_packs`.
3. Each pack placed `External` goes through `ConfirmedExternalPack::confirm`:
   - `ExternalPackWrite::Created` confirms the object at `key`.
   - `ExternalPackWrite::AlreadyExists` reads the stored object back with
     `read_pack` and accepts it only when every byte matches; any mismatch
     returns `PersistenceError::Malformed` before catalog registration runs.
   - Any error (including `PersistenceError::Uncertain`) propagates immediately
     with no retry and no deletion.
4. `catalog.register(&prepared)` commits inline pack bytes, confirmed external
   keys and directories, insert-if-absent object locators (first writer wins),
   delta-base/dependency checks, inode value blocks, signature-ring rows and
   optional ordinal tail release atomically in one catalog transaction.
5. Callers that fuse the last publication with a Commit call
   `prepare_publication` once; if the fused transaction loses a race, the
   fallback registers the same `CatalogPublication` without re-uploading.

## Read path

1. Readers resolve object IDs to pack IDs through `locate` / `locate_chains`.
2. `CatalogBackend::read_packs` resolves pack IDs through
   `catalog.locate_packs`. A bucket listing never establishes reachability.
3. Inline packs are fetched through `catalog.read_inline_packs`.
4. External packs are fetched through `external.read_pack` and authenticated
   with `PersistedPack::authenticate` (exact length and SHA-256 check).
5. Selection and scoped reads resolve the single pack through `locate_packs`,
   delegate inline packs to the catalog, and drive `PersistedPackRead::acquire`
   or `AcquiredPackRead::acquire` over `external.read_range` with exact range
   length enforcement (`PersistenceError::Malformed` on short or long replies).

## Failure and visibility matrix

| Scenario | Contract outcome | Catalog / head state | External bytes |
| --- | --- | --- | --- |
| Invalid batch (duplicate ID, bad header, oversized) | `Malformed` before upload | Unchanged | No upload issued |
| Same-key race, identical bytes | `AlreadyExists` -> verified equal -> registered | Reference committed atomically | Existing object kept |
| Same-key race, mismatched bytes | `Malformed` during `confirm` | `register` not called; no dangling reference | Existing object untouched |
| Lost upload acknowledgement | `Uncertain` propagated; no replay | `register` not called; object unreachable | May exist as unreferenced garbage |
| Crash between upload and registration | Writer stops before `register` | Winning head and tree intact | Orphan bytes left for future GC |
| Lost catalog reply after commit | `Uncertain` propagated; no replay | May have committed; fresh reader sees winner | Preserved (never deleted by writer) |
| Duplicate `object_id` across writers | First writer wins; loser receives `Published::lost` | Winner unchanged; Save checks bytes (`Collision` on mismatch) | Preserved |
| Missing dependency (delta base or signature target) | Refused (`LostBase` / `Refused` / `Malformed`) | Whole catalog transaction rolls back | Preserved |
| Stale expected head, epoch or generation | `HeadMoved` or `Fused::Race` | Winning head left untouched; earlier waves stay valid | Preserved |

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
| SQLite | `StorageProvider` (direct `PackPersistence`) | None | Always `Inline` |
| Inline PostgreSQL | `PostgresStorage` (direct `PackPersistence`) | None | Always `Inline` |
| Hybrid PostgreSQL (`layerfs#1693`) | PostgreSQL catalog, heads, transactions, `pack.directory` | OpenDAL S3-compatible bucket | `Metadata => Inline`, `Payload => External` |
| Cloudflare Store (`layerfs-project#294`) | Durable Object catalog, heads, serialized transactions | R2 bucket | Always `External` |

In both Hybrid PostgreSQL and Cloudflare layouts, `Save` continues to emit
the same `Publication` batches through `PackPersistence`. Conditional create,
read-back confirmation, key derivation, and range verification stay behind
`CatalogBackend` and its `PackCatalog` / `ExternalPackStore` implementations.

## Demonstration

| Test | Command | Covers |
| --- | --- | --- |
| [`backend_contract.rs`](../../../../core/crates/layerfs-storage/tests/port/backend_contract.rs) | `cargo +1.85.1 test --locked --workspace --test port backend_contract` | Key rules, inline/hybrid/all-external parity, same-key races, lost upload ack, crash before register, lost catalog reply, fused race reuse, missing deps |
| [`backend_contract.rs`](../../../../engine/crates/layerfs-persistence/tests/postgresql_gc/backend_contract.rs) | `cargo +1.85.1 test --locked --workspace --test postgresql_gc backend_contract` | Shared inline contract on SQLite (`Normal`) and PostgreSQL: atomicity, duplicate IDs, missing dependencies, stale heads, interrupted publication, reopen and `diagnose` |
