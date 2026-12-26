# Buckets

> **Status:** Current architecture guide for LayerFS 2.0.0; maintained with the source.

The bucket drivers that hold whole files by name, and how a file is split,
checked and reported, within [Backups](README.md).

| | |
| --- | --- |
| Source | [`control/crates/layerfs-store/src/backup/bucket`](../../../../control/crates/layerfs-store/src/backup/bucket) and [`providers/`](../../../../control/crates/layerfs-store/src/backup/providers); features in [`Cargo.toml`](../../../../control/crates/layerfs-store/Cargo.toml) |

## Driver

```text
 trait Driver: sealed::Sealed + Send + Sync                driver.rs
   limits()                                -> Limits { max_file, max_request,
                                                       piece_size }
   upload_file(name, path, span?, metadata)   replaces <name>
   download_file(name, span?, out)         -> bytes written
   stat(name)                              -> Option<Stat { bytes, metadata,
                                                            modified }>
   delete(name)                               absent is not an error
   list(prefix)                            -> Vec<Listed>, name order
```

| Rule | Value | Source |
| --- | --- | --- |
| Sealed | This crate implements `Driver` for local folders and the shared `OpenDalDriver`. | [`driver.rs`](../../../../control/crates/layerfs-store/src/backup/bucket/driver.rs) |
| One attempt | Each call sends each of its requests once; a sent request with an unknown outcome is `Uncertain`. | same |
| Names | Slash-separated segments of `[A-Za-z0-9._-]`, none empty or starting with `.`, at most 512 bytes (`check_name`). | same |
| Metadata | Keys 1 to 64 of `[a-z0-9-]`; values at most 256 printable ASCII bytes, no space (`check_metadata`). | same |
| Span | `offset + length` within the file, else `Invalid` (`open_span`). | same |
| Listing | One paged pass, at most `MAX_LIST_PAGES` (10,000), then `Invalid`; `Listed.metadata` is `None` where a stat is needed. | same |
| Limits | `validate` refuses a zero value or `piece_size > max_file`; `pieces(bytes)` is 0 when the file fits one object, else `ceil(bytes / piece_size)`. | [`limits.rs`](../../../../control/crates/layerfs-store/src/backup/bucket/limits.rs) |
| Time | `Last-Modified` and listing `LastModified` as milliseconds since the epoch, anything else `None`. | [`modified`](../../../../control/crates/layerfs-store/src/backup/opendal/driver.rs) |

`RemoteError` ([`error.rs`](../../../../control/crates/layerfs-store/src/backup/bucket/error.rs)):

| Variant | Meaning | Sent? |
| --- | --- | --- |
| `Invalid` | bad input, configuration or excessive listing | only for the listing |
| `Unavailable` | provider not reached ("remote unavailable (nothing sent)") | no byte |
| `Refused { status, code }` | HTTP 4xx other than 404, with an optional known provider code | yes |
| `Missing` | the named file is absent ("remote file missing") | yes |
| `TooLarge { bytes, max }` | larger than the provider or layout allows | no |
| `Integrity` | bytes do not match their size or sha256 ("remote file integrity: …") | yes |
| `Local` | a local file operation failed | — |
| `Uncertain` | missing response, server error, timeout or unknown outcome, never replayed | possibly |
| `Unsupported` | missing build feature or provider capability | no |
| `Cancelled` | diagnostic step cancelled before sending | no |
| `Stopped` | transfer stopped at a checkpoint | earlier requests may have completed |

## Pieces and manifest

```text
 B <= max_file:  <name>                 whole file
                   layerfs-layout=whole, layerfs-sha256, layerfs-bytes,
                   +caller's
 B >  max_file:  <name>.piece-000000    piece_size bytes   meta layerfs-sha256
                 ...
                 <name>.piece-<n-1>     the rest           meta layerfs-sha256
                 <name>                 manifest, uploaded LAST
                   layerfs-layout=pieces, layerfs-sha256 (whole),
                   layerfs-bytes (B), +caller's

 manifest:  layerfs-pieces 1 / bytes <B> / sha256 <hex> / piece-size <P>
            piece <bytes> <hex>         one line per piece, in order
```

| Step | Upload (`pieces::upload`) | Download (`pieces::download`) |
| --- | --- | --- |
| 1 | `limits.validate()`; refuse the reserved keys `layerfs-sha256`, `layerfs-layout`, `layerfs-bytes` (`Invalid`). | `stat`: absent is `Missing`; no 64-hex `layerfs-sha256` or no `layerfs-layout` is `Integrity`. |
| 2 | Hash the whole file once (`hash`). | Whole: bytes received must equal the stat's size. |
| 3 | Fits: one `upload_file`. Larger: hash each span, upload it as `<name>.piece-NNNNNN` with its sha256. | Pieces: manifest at most 16 MiB (`MAX_MANIFEST`), UTF-8, decodes, its sha256 equals the metadata's. |
| 4 | Stage the manifest as `<path>.layerfs-manifest` (removed on drop) and upload it as `<name>`, without progress. | Each piece's bytes and sha256 equal its manifest line, streamed into the output. |
| 5 | Delete pieces from index `n` on while they exist (left by an earlier, larger upload); a failure is `Moved::cleanup`, the new file is complete. | The sha256 of everything written equals `layerfs-sha256`. |

`Manifest::decode` refuses a wrong header, a missing or misordered field, a
bad number or digest, an extra word, or piece sizes that are not `piece_size`
for all but the last with the total equal to `bytes`. Nothing is atomic across
requests: because the manifest goes last it names only pieces already sent, so
a download racing an upload fails a sha256 check instead of returning mixed
bytes; a previous manifest whose pieces were overwritten fails the same way.
`pieces::delete` removes the name, then its pieces from index 0. Source:
[`pieces.rs`](../../../../control/crates/layerfs-store/src/backup/bucket/pieces.rs).

## Progress

```text
 transfer thread                          reader thread
   observe(Arc<dyn Progress>, work)         Cell::sample() -> Sample {
     begin(phase, total?) ----------------->  phase, bytes, total,
     add(bytes)    (<= 1 per 250 ms)          pieces: (done, of) }
     pieces(done, of)   (at once)
```

| Rule | Source |
| --- | --- |
| The transfer thread polls OpenDAL and reports progress in its own scope. A shared Tokio runtime drives I/O. | [`progress.rs`](../../../../control/crates/layerfs-store/src/backup/bucket/progress.rs) |
| `Cell` publishes byte counts at most once per `INTERVAL` (250 ms); a new phase or piece count at once. | same |
| Phases: `hash` and `upload` from an upload (bytes accepted by the writer), `download` from a download; `quiet` runs the manifest upload unreported. | same; [`pieces.rs`](../../../../control/crates/layerfs-store/src/backup/bucket/pieces.rs) |
| The driver checks for a stop between buffers and before each HTTP request. A failed or stopped upload calls `writer.abort()` inside `unstoppable`. Cleanup cannot establish whether a lost completion committed. | [Driver](../../../../control/crates/layerfs-store/src/backup/opendal/driver.rs), [transport](../../../../control/crates/layerfs-store/src/backup/opendal/transport.rs) |

The `backup` calls install their own `Progress` that keeps each phase's exact
last count ([Backups](README.md)).

## Credentials

```text
 backup/<b>/record.json  access_key (the key's id)
 secret/bucket/<b>.json  the key's secret (0600)
               \______________ _______________/
                              v
             Credentials { access_key, secret_key }   read by the caller
             Debug: "Credentials([redacted])"
```

| Rule | Source |
| --- | --- |
| The caller reads the key (its id from the bucket's record, its secret from the home's secret folder) and hands it to the driver; no `env:` or `file:` key reference is read. A record with no `access_key` is refused `Failed` with the fix that connects it again at its URL, which keeps its Stores' links. A new key replaces the old one by connecting again at the same URL (spec v21) | [`auth.rs`](../../../../control/crates/layerfs-store/src/backup/bucket/auth.rs), [`bucket/record.rs`](../../../../control/crates/layerfs-store/src/backup/bucket/record.rs) `credentials` |
| Keys must be non-empty printable ASCII, else `Invalid` "empty or unprintable credentials". | [`auth.rs`](../../../../control/crates/layerfs-store/src/backup/bucket/auth.rs) `checked` |
| Constructing a driver checks its configuration locally. `backup.connect` then lists the bucket before persisting credentials. | [`s3/settings.rs`](../../../../control/crates/layerfs-store/src/backup/providers/s3/settings.rs), [`r2/settings.rs`](../../../../control/crates/layerfs-store/src/backup/providers/r2/settings.rs) |

## Local folder

```text
 <root>/objects/<name>      the file's bytes
 <root>/metadata/<name>     its metadata
 upload: the data, then its metadata, each written to <name>.uploading
         (create-new) and renamed into place; a failed or stopped upload
         removes its own .uploading, so the name takes the next upload
```

A metadata file never names data that is not in place. A `.uploading` left
by a killed process still blocks its name until it is removed by hand.

`LocalFolder::new(root, limits)` takes an existing directory and any valid
`Limits`, so tests force pieces with a small `max_file`; its listing carries
metadata. Feature
`local_folder` (default). Source:
[`local_folder/driver.rs`](../../../../control/crates/layerfs-store/src/backup/providers/local_folder/driver.rs),
[`registry.rs`](../../../../control/crates/layerfs-store/src/backup/bucket/registry.rs).

## Cloud providers

Host builds use Apache OpenDAL 0.60.0 from crates.io. The `cloud` feature
enables the S3, GCS and Azure Blob services. The existing `tls` build flag
enables the same set. The CLI guest build (`--no-default-features`) has
no OpenDAL dependency. Only the caller contacts the bucket.

| Provider | URL (prefix optional) | Access key | Secret on stdin |
| --- | --- | --- | --- |
| MinIO or compatible service | `http(s)://host[:port]/bucket/prefix` | key ID | secret key |
| Cloudflare R2 | `r2://account/bucket/prefix[?jurisdiction=eu\|fedramp]` | key ID | secret key |
| S3 | `s3://bucket/prefix[?region=eu-west-1&endpoint=https://host]` | key ID | secret key |
| Google Cloud Storage | `gs://bucket/prefix` | nonempty token label | OAuth bearer token |
| Azure Blob | `azblob://account/container/prefix` | storage account name | account shared key |

The bucket or container must already exist. S3 uses path-style addressing.
Its default region is `us-east-1` and the default endpoint is
`https://s3.<region>.amazonaws.com`. An explicit endpoint accepts HTTP
or HTTPS and an optional port. MinIO keeps its existing region field.
R2 uses `auto` and the account's jurisdiction-specific endpoint.
[URL parsing](../../../../control/crates/layerfs-store/src/backup/providers/cloud.rs)
and [provider selection](../../../../control/crates/layerfs-store/src/backup/bucket/registry.rs)
use static credentials. Rotate an expired token by reconnecting at the
same URL. Azure metadata keys use an `lf_` prefix and replace hyphens
with underscores on the wire. The driver reverses this mapping on read.

| Provider | One object | Request limit | Piece size |
| --- | --- | --- | --- |
| MinIO | 10,000 × 5 GiB | 5 TiB | 5 TiB |
| R2 | 5 TiB − 5 GiB | 5 GiB − 5 MiB | 5 TiB − 5 GiB |
| S3 and GCS | 5 TiB | 5 GiB | 5 TiB |
| Azure Blob | 5 TiB | 4,000 MiB | 5 TiB |

These are LayerFS limits. The default upload chunk is 64 MiB. The driver
increases it in whole MiB as needed to fit 10,000 parts. The file is
read in 1 MiB buffers. OpenDAL manages multipart and block uploads.
An interrupted process can leave incomplete uploads for provider cleanup.

## Transport and diagnostics

The [transport](../../../../control/crates/layerfs-store/src/backup/opendal/transport.rs)
injects a Reqwest client with native TLS and system roots. Redirects,
automatic retries and proxy discovery are disabled. The connect timeout
is 5 seconds for MinIO and S3 and 10 seconds for other services. The read
timeout is 60 seconds. A ranged read requires HTTP 206 with the requested
offsets and the exact byte count. The transport counts listing requests,
including pages without entries.

[Doctor](../doctor/README.md) requests at most one authenticated listing
page. The [write test](../../../../control/crates/layerfs-store/src/backup/bucket/write_test.rs)
requires conditional creation and uses a random key under `_layerfs_doctor/`.
It checks the token in the bytes and metadata, using a stat when a read
omits metadata. A usable version identifies the exact object to delete.
Otherwise the test requires successful verification before deleting by key.
A lost PUT response triggers one reconciliation read. An unconfirmed
cleanup reports the key and the version, or `null` for an unknown version.
[Absolute deadlines](../../../../control/crates/layerfs-store/src/backup/opendal/driver/diagnostics.rs)
cover each step including response body I/O.

## S3 permissions

| Call | Requests | Actions |
| --- | --- | --- |
| `backup.connect`, `backup.list` | ListObjectsV2, HEAD | `s3:ListBucket`, `s3:GetObject` |
| `backup.restore` | HEAD, GET | `s3:GetObject` |
| `backup.create` | HEAD, PUT or multipart create, part, complete, abort on failure | `s3:GetObject`, `s3:PutObject`, `s3:AbortMultipartUpload` |
| `backup.test_write` | conditional PUT, GET, optional HEAD, DELETE | `s3:PutObject`, `s3:GetObject`, `s3:DeleteObject`, plus `s3:GetObjectVersion` and `s3:DeleteObjectVersion` for versioned operations |
| stale-piece removal after a smaller upload | HEAD, DELETE | `s3:DeleteObject` |

A key with read access only connects, lists and restores; its create is
refused `Failed: remote refused: HTTP 403 AccessDenied`.

## Related

- [Backups](README.md): the Store-level calls that use these drivers.
- [Home](../home/README.md): where bucket records and credential files live.
- [Doctor](../doctor/README.md): the bucket diagnostics.
- [SDK: backup](../../api/sdk/backup.md): the call contract.
