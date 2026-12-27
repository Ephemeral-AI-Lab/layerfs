# Apache OpenDAL 0.60.0 Shared Object Store, Backup Buckets, and Cloudflare R2 PoC

> **Status:** Proposal (open decisions remain — see [§7 Open Decisions](#7-open-decisions)).
> The Cloudflare section describes an engine-side proof of concept. Existing
> Store kinds and backup records keep their public contracts. Hybrid PostgreSQL
> Store support is proposed separately on top of the same shared `object_store`
> layer.

## 1. Summary

Integrate modular **Apache OpenDAL 0.60.0** (`opendal-core`, `opendal-service-s3`,
`opendal-service-gcs`, `opendal-service-azblob`, `opendal-http-transport-reqwest`)
in the host persistence layer while keeping `core/crates/` completely free of
network and transport dependencies:

1. **Shared engine object-store layer (`engine/crates/layerfs-persistence/src/object_store/`)**:
   Provide a single feature-gated (`object-store`) transport, capability check,
   ranged-read validator, page-budget listing wrapper, and conditional
   write-once object API usable by both `control/` and `engine/` consumers.
2. **Backup buckets (`control/crates/layerfs-store`)**: Replace the hand-written
   HTTP/1.1 + SigV4 + XML + multipart stack (`backup/s3_api/`) with one
   `OpenDalDriver` implementing the sealed `Driver` trait over the shared layer
   and OpenDAL-backed `probe` / `write_test` diagnostics, expanding backups from
   MinIO and Cloudflare R2 to MinIO, Cloudflare R2, S3, GCS, and Azure Blob.
3. **Cloudflare R2 object-layer proof of concept (`object_store::cloudflare`)**:
   Store immutable packs from all four lanes, catalog snapshots, and optional
   transfers in R2 via OpenDAL's `R2` preset. A SQLite test catalog models the
   Durable Object side of a cold start.

The integration adds no workspace crate. Guest worker builds
(`layerfs-cli --no-default-features`) exclude OpenDAL and `reqwest`.

## 2. Problem

1. **Hand-written backup protocol stack** *(Verified in source)*: `backup/s3_api/`
   maintained ~2,039 LOC of custom HTTP/1.1 framing, keep-alive pooling, SigV4
   signing, XML parsing, and multipart control for only MinIO and R2, blocking
   standard AWS S3, GCS, and Azure Blob support.
2. **Client placement for engine-side object stores** *(Verified in source)*:
   `backup/s3_api/` lived in `control/crates/layerfs-store`, where engine crates
   (`layerfs-persistence`, `layerfs-daemon`) cannot depend on it without
   violating the strict `core < engine < control < api` layer direction.

## 3. Shared OpenDAL 0.60.0 Contract

The [object_store module](../../../engine/crates/layerfs-persistence/src/object_store/mod.rs)
belongs to `layerfs-persistence`. Its optional `object-store` feature is enabled
by the control layer's `s3` feature (and `cloud` feature). Control may depend on
this engine module; the engine has no dependency on backup records, progress
tracking, or the control layer.

[Client construction](../../../engine/crates/layerfs-persistence/src/object_store/client.rs)
disables redirects, retries, and proxy discovery, uses native TLS, and sets
connect and read timeouts. Immutable requests also have a total timeout.
A host can supply an OpenDAL `HttpTransport` with the same one-attempt
contract. The operator checks read, write, and delete capabilities through
`op.info().capability()` (RFC 9605). Immutable writes require conditional
creation. Backup checks streaming, metadata, and recursive listing support.
A page budget counts HTTP requests, including empty continuation pages.

S3 and MinIO use path-style requests with an explicit region and a static
credential provider. The R2 preset derives the endpoint from the account ID
and optional `eu` or `fedramp` jurisdiction and signs with region `auto`.
An explicit endpoint overrides account routing for local services. Both
builders disable ambient credential discovery and EC2 metadata lookup.

[Immutable objects](../../../engine/crates/layerfs-persistence/src/object_store/immutable.rs)
use a single conditional PUT. HTTP 412 permits a GET under the same deadline
to verify equality of every byte. A mismatch returns `Integrity`. HTTP 429
returns `RateLimited` without a retry so callers retain full control over retry
policy. Backup keeps its own stop checks and provider-specific refusal details.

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
- **[Backup transport](../../../control/crates/layerfs-store/src/backup/opendal/transport.rs)**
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

## 5. Cloudflare R2 Object Layer Proof of Concept

[CloudflareObjectStore](../../../engine/crates/layerfs-persistence/src/object_store/cloudflare.rs)
uses the shared immutable operations with digest-addressed keys. The catalog
owns publication order, sequence numbers, and the decision to delete an object.

| Relative key | Contents and verification |
| --- | --- |
| `packs/<sha256_hex>` | Sealed Ordinary, WholeFile, Chunk, and Singleton packs. Whole reads authenticate the catalog length and SHA-256 with `PersistedPack::authenticate`. |
| `snapshots/<seq:020>` | Write-once catalog image. The reader checks the restored sequence. |
| `transfer/<sha256_hex>` | Optional concatenated packs. The adapter checks the aggregate digest on upload and download. |

Chunk reads issue one ranged GET per nonempty extent in order. A speculative
short read clamps at EOF. Each response must have status `206`, the requested
`Content-Range`, the catalog's total length, and exactly the requested bytes.
A full `200` response fails with `Integrity`. A range alone cannot authenticate
a pack digest; Storage must verify the reconstructed canonical object ID.

A bounded listing of `packs/` returns digests for comparison with catalog rows.
Exhausting the page budget fails the audit. An unreferenced key alone cannot
establish safe deletion while publishers may still be active. Deletes are
idempotent.

The [cold-start test](../../../engine/crates/layerfs-persistence/tests/object_store/minio.rs)
uses a local MinIO bucket and a SQLite catalog. It discards the source
directory, restores the snapshot in a fresh directory, and feeds authenticated
pack bodies to the Storage reader to verify BLAKE3 object identities.
[Wire tests](../../../engine/crates/layerfs-persistence/tests/object_store/wire.rs)
exercise throttling, redirects, malformed range replies, page bounds, and
signed R2 requests without cloud credentials.

This proof of concept adds no CLI Store kind, Durable Object service, change
log, cache, lease, or garbage collector. It does not qualify live R2 behavior
or execution inside a guest.

## 6. Compatibility and Validation

- **SQLite and PostgreSQL Stores**: Unchanged.
- **Backup records**: Existing MinIO and R2 records under `backup/<name>/record.json`
  and `secret/bucket/<name>.json` require zero migration.
- **Toolchain**: Workspace `rust-version` advances from `1.85` to `1.95` to adopt
  modular OpenDAL `0.60.0` (`edition = "2024"`).
- **Verification**:
  - Builds & guards: `cargo +1.95.0 check --workspace --tests --locked`,
    `cargo build --locked -p layerfs-cli --no-default-features` (guest worker
    tree free of OpenDAL/`reqwest`), `python3 -B tools/check_product_boundary.py`,
    `python3 -B -m unittest discover -s tools -p 'test_*.py'`.
  - Shared layer & R2 PoC: `tests/object_store` (real MinIO + SQLite cold-start
    covering all four pack lanes, `PUT 200 -> PUT 412 -> GET 200`, tamper
    rejection, R2 preset signing, `429` / `307` / `308` non-replay, strict `206`
    range checks, and page budgets).
  - Backup buckets: real MinIO + fake S3 tests (`bucket`, `backup`, API `backup`
    including `older_file.rs`, `backup_kill`, `store-fault` backup stages, Node
    addon, and `test_linux_bundle.py`).
  - **Known verification gaps**: Live cloud transfers on Cloudflare R2, AWS S3,
    GCS, and Azure Blob (covered by config/signing/operator tests only), and
    execution inside `unkernel`.

## 7. Open Decisions

1. **Workspace MSRV bump (`1.85 -> 1.95`)**
   - *Recommendation*: Accept `rust-version = "1.95"` to consume modular
     OpenDAL `0.60.0` (`opendal-core` + individual service crates).
   - *Decisive reason*: Avoids monolithic legacy storage SDK dependencies while
     keeping guest worker builds free of OpenDAL.
   - *Closing evidence*: Maintainer sign-off on release toolchain scripts
     (`tools/linux_bundle.py`, `api/scripts/`).
2. **R2 `429` retry policy in the future `cloudflare` Store kind**
   - *Recommendation*: Keep `layerfs_persistence::object_store` strictly
     one-attempt (`ObjectStoreError::RateLimited` on HTTP 429) and decide any
     caller-level retry policy inside the `cloudflare` Store kind design.
   - *Decisive reason*: Preserves LayerFS's one-attempt transport invariant
     across all object-store consumers without hidden replay.
