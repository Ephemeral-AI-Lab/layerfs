# Hybrid PostgreSQL Stores

A Hybrid Store uses [PostgreSQL](postgresql.md) for its catalog, history,
metadata and transactions. OpenDAL 0.60.0 stores immutable payload packs in
an existing S3-compatible bucket. Both services are required to recover the
Store. SQLite and existing inline PostgreSQL Stores keep their formats.

## Create or reconnect

Use the host CLI with its default features. The persistence feature is
`hybrid`. The default daemon includes it. The Linux guest CLI built with
`--no-default-features` excludes OpenDAL. Use Rust 1.95 or later for the
OpenDAL build.

Create a private UTF-8 file readable only by the operator. The first four
lines contain the endpoint origin, signing region, access key ID and secret
access key. An optional fifth line sets deletion retention in seconds at
creation. For MinIO the file could contain the following values.

```text
https://minio.example.org
us-east-1
ACCESS_KEY_ID
SECRET_ACCESS_KEY
```

```sh
printf '%s' "$PG_PASSWORD" | layerfs store connect team \
  'postgresql://db.example.org/team?sslmode=require' \
  --user layerfs --password-stdin --synchronous-commit local \
  --blob-store minio://layerfs-packs/team --blob-config-from /private/team.blob
layerfs project init team/web /path/to/web
layerfs store doctor team --full --fail-on error
```

The API fields are `blob_store` and `blob_config` (the file contents). Give
both for a new Hybrid connection. Omitting both on an existing connection
keeps the saved configuration. The namespace takes the form
`s3://bucket/prefix`, `minio://bucket/prefix` or `r2://bucket/prefix`. All
three use the S3 driver and an explicit endpoint and region. Use HTTPS
outside local tests. Choose an endpoint reachable from each Sandbox.
The bucket must support conditional create, whole and ranged reads and
deletion. The client uses explicit static credentials and disables redirects,
HTTP retries and ambient credential discovery.

The home saves credentials with the PostgreSQL login under `secret/login`.
The namespace plus newline and private file must fit in 4096 bytes. The
entire private daemon setup must fit in 8192 bytes. To rotate credentials,
repeat `store connect` with both blob options and the same namespace, then
restart affected Sandboxes. Connection checks validate the catalog. A
successful payload write and `store doctor --full` exercise object access.

## Storage and publication

The [Hybrid schema](../../../../engine/crates/layerfs-persistence/sql/postgresql/schema/hybrid.sql)
extends schema 8 at creation. The mode, bucket and prefix, endpoint, region,
random 16-byte instance ID and retention policy are fixed. Credentials never
enter the catalog. An inline Store cannot become Hybrid by reconnecting.
Every writable connection requires at least `synchronous_commit=local`.

Metadata bodies and all pack directories stay in PostgreSQL. Chunk, WholeFile
and Singleton payload rows have a NULL body. The existing 256 KiB pack limit
and separate Singleton limit are unchanged. Object keys are
`<prefix>/<instance-hex>/<pack-id-hex16>-<sha256-hex>.lfpack`.

Each wave confirms its payloads before issuing its PostgreSQL publication.
An existing object must match every byte. A refused upload leaves the branch
head unchanged. Earlier committed waves can remain. The synchronous fused
attempt and its fallback share confirmations for the duration of that call.
Whole reads and selections authenticate the full SHA-256 digest. Scoped and
group reads fetch only requested ranges and leave canonical verification to
the storage reader. Full Doctor compares the authenticated payload with the
PostgreSQL directory and raw record index. A quick probe checks connectivity.

## Compaction and recovery

Mark follows the sparse `object_delta_base` entries inserted atomically with
winning locations. The raw-group offsets in `pack.record_index` let Mark
account for waste without fetching payloads. Repack authenticates the old
pack and stages its replacement key before uploading. The swap moves the
three tables and activates one staged retirement batch in the same transaction.

External reads hold the PostgreSQL read transaction across the GET. The
exclusive swap waits for conflicting readers to release their locks or
refuses the swap. Cleanup runs under the Store compaction claim after commit.
The next compact resumes unfinished deletes, including after an acknowledged
object deletion whose database acknowledgement was lost. Aborted builds
can discard only their recorded replacements.

Omitting retention defers deletion of retired objects indefinitely. Set a
window at least as long as every retained PostgreSQL backup or PITR point.
Zero permits immediate cleanup and suits disposable tests only. Align
bucket versioning and lifecycle rules with the same recovery window.
Retention starts when cleanup first observes the committed retirement.
Subsequent compactions process eligible batches. Ordinary upload orphans
are never swept by age or pack ID.

Keep a restored database isolated from writers until its matching bucket
versions are available. The database/schema guard refuses a differently
named clone. It cannot distinguish a physical copy with identical names.
Never operate two writable copies of the same instance. For an independent
copy, export the project and initialize a fresh Store with a new instance.
There is no in-place conversion, automatic orphan sweep or external cache.

## Integration tests

Use a disposable PostgreSQL database and a MinIO bucket named
`layerfs-packs`. Set `LAYERFS_TEST_POSTGRES_URL`, `LAYERFS_TEST_MINIO`
(endpoint), `MINIO_ROOT_USER` and `MINIO_ROOT_PASSWORD` for the test process.
Use an isolated bucket because tests deliberately damage their own objects.

```sh
cargo test --locked -p layerfs-persistence --features hybrid \
  --test history --test postgresql_gc hybrid_ -- --nocapture
cargo test --locked -p layerfs-protocol --test wire daemon_setup
```
