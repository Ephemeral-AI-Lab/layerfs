# Back up a Store to MinIO or Cloudflare R2

> **Status:** Current general guide.

This guide takes a clean Linux home to a Store backed up in a bucket and
restored again with the `layerfs` CLI, on MinIO or on Cloudflare R2. The
steps were run on both providers at the commit below, except where a step
says otherwise. The command lines, answers and progress output were since
brought up to date from the source at `caa6e665e` and not run again there.

## What was tested

| Item | Value |
| --- | --- |
| LayerFS | branch `layerfs_v2_0_0`, commit `c51d04b942` (PR [#579](https://github.com/Ephemeral-AI-Lab/layerfs/pull/579)); the failure matrix ran at `282ea970e8`, and the cases the last commit affects were run again at `c51d04b942` |
| CLI build | `cargo +1.85.1 build --locked -p layerfs-cli --features tls` (debug), Linux arm64 in Docker |
| Host | Linux. Store calls (`store`, `project`, `file`, `backup`) are Linux only |
| MinIO | `cgr.dev/chainguard/minio@sha256:4692462f…`, plain HTTP on a Docker network |
| R2 | a real account, bucket `layerfs-stores`, region `auto` |
| Evidence | [backup-verify report](https://github.com/Ephemeral-AI-Lab/layerfs-benchmark/blob/main/result/2026-11-06/backup-verify/c51d04b9428c4d56df690223ced1e3fe20f73dc2/report.md) in layerfs-benchmark, with its harness `backup-verify/` |

A backup is one object, `<prefix>/<file>/store.sqlite`, holding the whole
sqlite Store (every project, branch, commit and file in it). Its metadata
records the file's sha256, the Store's heads and binding, and the home
that wrote it.

## 1. Build the CLI with TLS

R2 and any `https://` MinIO need the `tls` feature; the tested build had
it. Only plain-HTTP MinIO works without it.

```bash
cargo +1.85.1 build --locked --release -p layerfs-cli --features tls
export PATH="$PWD/target/release:$PATH"
export LAYERFS_ROOT="$HOME/.layerfs"    # any empty folder for a clean root; its home is <root>/home
export LAYERFS_CALLER="user_$USER"      # every call names its caller (or pass --caller)
```

A call with neither `LAYERFS_CALLER` nor `--caller` is refused
`InvalidInput` before it does anything (see
[naming yourself](README.md#4-put-layerfs-on-your-path-and-name-yourself)).

## 2. Prepare the bucket

### MinIO

The S3 API listens on port 9000; the admin console (9001) is not the
endpoint. Create the bucket first: LayerFS never creates or deletes buckets.

```bash
# example; the tests used the pinned image above
docker run -d --name minio -p 9000:9000 \
  -e MINIO_ROOT_USER=<admin> -e MINIO_ROOT_PASSWORD=<admin-secret> \
  minio/minio server /data
mc alias set lab http://127.0.0.1:9000 <admin> <admin-secret>
mc mb lab/layerfs-test
```

Give LayerFS its own user, not the root user. The policy below is the
smallest that lets `connect`, `list`, `create` and `restore` work (tested;
see [permissions](#permissions)); `backup test-write` also needs a bucket
with object versioning enabled and the versioned read and delete calls:

```bash
cat > layerfs-backup.json <<'EOF'
{"Version": "2012-10-17", "Statement": [{"Effect": "Allow",
  "Action": ["s3:ListBucket", "s3:GetObject", "s3:PutObject",
             "s3:AbortMultipartUpload", "s3:ListMultipartUploadParts"],
  "Resource": ["arn:aws:s3:::layerfs-test", "arn:aws:s3:::layerfs-test/*"]}]}
EOF
mc admin user add lab <access-key> <secret-key>
mc admin policy create lab layerfs-backup layerfs-backup.json
mc admin policy attach lab layerfs-backup --user <access-key>
```

For HTTPS, give MinIO a certificate (its `certs` folder) and use an
`https://` URL; the CLI checks it against the system's CA store
(`SSL_CERT_FILE` names another bundle).

### Cloudflare R2

1. In the Cloudflare dashboard, create the bucket (R2 › Create bucket).
   Note its jurisdiction if you chose EU or FedRAMP.
2. Create an R2 API token (R2 › Manage API tokens) with **Object Read &
   Write**, limited to that bucket. Copy its Access Key ID and Secret
   Access Key; Cloudflare shows the secret once.
3. Note your account ID (32 hex characters, on the R2 overview page).

The URL is `r2://<account>/<bucket>/<prefix>`; add
`?jurisdiction=eu` or `?jurisdiction=fedramp` for those buckets.

## 3. Give the CLI the key

`backup connect` takes the key's id with `--access-key` and its secret on
stdin with `--key-stdin`, and no other way. It keeps the secret in the
home's secret folder, `secret/bucket/<bucket>.json` (a `0600` file in a
`0700` folder); the bucket's record holds the key id only, and no answer
or log line shows the secret. Later `backup` calls read the kept secret,
so they need no key variables or key files.

## 4. Make a Store to back up

```bash
mkdir -p ~/demo && echo hello > ~/demo/README.md
layerfs store create shop
layerfs project init shop/api ~/demo
layerfs branch fork shop/api dev main
echo "edited on dev" | layerfs file write shop/api dev /README.md
layerfs branch publish shop/api dev
```

`store create --json` answers `{"ok":true}`; with `--detail` it adds
`"outcome":"created"`, `store`, `engine` (`sqlite`), `machine`, `profile`
(`normal`), `sqlite_version` and `created_at`.
`main` is read-only; changes go on a branch and `branch publish` moves
them to `main`.

## 5. Connect, back up, list

```bash
printf '%s' '<secret-key>' |
  layerfs backup connect lab http://127.0.0.1:9000/layerfs-test/backups \
    --access-key <access-key> --key-stdin
# R2: the same, with the URL r2://<account>/<bucket>/backups
```

The answers below are the `--json` forms; without `--json` the CLI prints
them as readable text, and `--detail` gives the long form. Connect answers
`{"ok":true}`; its long form is `ok`, `outcome` (`connected`), `bucket`,
`provider` (`minio` or `r2`), `url` and `access_key`. Connect lists the
bucket once, so a wrong key, endpoint or bucket fails here and nothing is
recorded (see [troubleshooting](#troubleshooting)).

```bash
layerfs backup create shop lab --progress
layerfs backup list --bucket lab
```

`create` answers `{"file":"shop","size":<bytes>}`; its long form is `file`,
`size`, `unchanged`, `outcome`, `store`, `bucket`, `object`
(`shop/store.sqlite`, under the prefix), `sha256` and `heads_sha256`. A
create of a Store unchanged since its link last moved that file, while the
bucket still holds that copy, uploads nothing and sends no progress: it
answers `"unchanged":true` with the copy already there. `list` shows the
copy as `{"items":[{"bucket":"lab","file":"shop","size":<bytes>,"store":"shop"}]}`;
`behind`, `changed` and `missing` appear only when true.

## 6. Restore and inspect

To check that the bucket alone is enough, restore into a fresh home.
Run the drill in a subshell so that the rollback and disconnect examples
below still address the original home, even if the drill fails. Use the
same bucket URL and key as in step 5.

On Linux, the [Store installer](../../control/crates/layerfs-store/src/backup/copy/load.rs)
requires the daemons' user (UID 0). Run the drill in a shell for that user
with the CLI on its path and `LAYERFS_CALLER` set. A successful backup as
an ordinary user does not prove that user can restore it.

```bash
(
  set -e
  LAYERFS_ROOT=$(mktemp -d "$HOME/layerfs-restore.XXXXXXXX")
  export LAYERFS_ROOT
  echo "Restore home: $LAYERFS_ROOT"
  printf '%s' '<secret-key>' |
    layerfs backup connect lab '<same URL>' --access-key '<access-key>' --key-stdin
  layerfs backup restore lab shop shop --progress    # <bucket> <file> <store>
  layerfs branch list shop/api
  layerfs file read shop/api dev /README.md
  layerfs backup disconnect lab
)
```

Check for `edited on dev`. The restored Store stays in the printed directory.
If the drill stops after connecting, disconnect in that home before discarding
it: `LAYERFS_ROOT='<printed directory>' layerfs backup disconnect lab`.

`restore` answers `{"projects":["api"]}`; its long form is `ok`, `projects`,
`projects_count` (null unless more than 20), `outcome` (`created` or
`replaced`), `store`, `bucket`, `file`, `size`, `sha256` and
`heads_sha256`.
The restored Store has the same projects, branches, commits and tree roots
as the source, and takes new commits. Restoring over an existing Store
works only for an idle Store unchanged since its last backup or restore
through that bucket, and only when the file holds all that the Store does.
Otherwise it is refused `Conflict`, nothing is replaced, and the `fix` it
answers restores the file under a new name.

To go back to an older backup on purpose, restore it under a new name too:

```bash
layerfs backup restore lab shop shop-restored
```

To have the older copy as `shop` itself, back the newer Store up under another
file name first. Remove it only once that backup has answered; `&&` sees to it:

```bash
layerfs backup create shop lab --file shop-newer &&
  layerfs store remove shop &&
  layerfs backup restore lab shop shop
```

Do not back the Store up first with a plain `backup create shop lab`: it
replaces the file `shop` you want to go back to.

`file read` answers text files only; to check binary files, compare commit
`root` hashes (`commit list --detail`), which cover every byte.

## 7. Disconnect

```bash
layerfs backup disconnect lab
```

It answers `{"unlinked":["shop"]}`: the home forgets the bucket,
its kept secret and the Stores' links to it, without contacting the
bucket. **The objects stay in the bucket**; remove them with the
provider's tools. LayerFS attempts to delete bucket objects in two cases
only. After an upload, a `backup create` deletes the pieces an earlier,
larger upload of the same file left past its own, until the first one
missing; a failed delete leaves the rest and the create still succeeds.
`backup test-write`, on a bucket with object versioning enabled, deletes
the version of the probe it wrote, and names it as `retained` when that
delete is not confirmed.

## Progress

`--progress` reports on stderr: `hash`, `upload` and `download` byte counts
at most every 250 ms, `send` counts after each chunk read from the worker,
and each phase's last count before the next phase starts.
On a terminal it is one status line, rewritten in place with `\r` and
cleared when the call ends:

```text
phase: upload  5 MiB/48.7 MiB  10%  (2.5 MiB/s, ~18s left)
```

When stderr is not a terminal, or `LAYERFS_PROGRESS_JSON` is set, each
update is one JSON line:

```text
{"phase":"upload","done":5242880,"total":51105792}
```

`done` and `total` are bytes in `send`, `hash`, `upload` and `download`,
and null in the other phases; a long `snapshot` or `verify` repeats its
line with `alive_ms` about every 3 s. Pieces are not reported.

| Call | Phases |
| --- | --- |
| `create` | `check`, `snapshot`, `send` (a Store behind a worker only), `hash`, `upload` |
| `restore` | `check`, `download`, `verify`, `install` |

A byte phase ends on its exact total. A refused call exits 125 (130 when
stopped); only exit 0 means success. A restore can move every byte
and still be refused at `verify` or `install`.

## Sizes and parts

| | MinIO | R2 |
| --- | --- | --- |
| Largest object (one multipart upload) | 48.83 TiB (10,000 × 5 GiB) | 4.995 TiB |
| Above the largest object | pieces plus a manifest | pieces plus a manifest |
| Largest tested | 1 GiB (create 31 s, restore 10 s, local Docker) | 64 MiB (create 19 s, restore 3 s) |

A file above 64 MiB goes up as a multipart upload. The part size is not an
option: it is 64 MiB, raised to the next whole MiB when the file would
otherwise need more than 10,000 parts. Create needs free local space for
about two copies of the Store (the snapshot and its upload; measured 1–2×
the Store size); restore needs one. Peak memory stayed under 30 MiB at
every tested size. Pieces were not tested at TiB scale.

## Replacing and keeping backups

`backup create shop lab` replaces `shop/store.sqlite` each time it uploads
(an unchanged Store answers `unchanged` and uploads nothing); the previous
copy is gone once the new one completes. To keep older copies,
back up to another file name (`backup create shop lab --file shop-2026-11-06`)
or turn on bucket versioning. There is no LayerFS retention policy.

Create refuses to overwrite a copy it did not expect: `Exists` when another
home wrote it, `Conflict` when it is not the copy this home last moved.
Two creates of one Store in one home: the second is refused `Busy`.

## Permissions

Tested on MinIO with scoped users:

| Key allows | connect | list | restore | create / replace |
| --- | --- | --- | --- | --- |
| `ListBucket`, `GetObject` | yes | yes | yes | refused: `HTTP 403 AccessDenied` |
| + `PutObject`, `AbortMultipartUpload`, `ListMultipartUploadParts` | yes | yes | yes | yes |
| + `DeleteObject` | yes | yes | yes | yes |

`DeleteObject` is needed only to remove pieces left by an earlier, larger
upload; without it a create still succeeds and those pieces stay. On R2,
an **Object Read only** token corresponds to the first row and **Object
Read & Write** to the others; R2 token scopes were not tested.

**Rotating a key:** create the new key, then connect the bucket again
under the same name and URL with it (`--access-key <new-id> --key-stdin`).
The one listing proves the new key first; only then are the kept secret
and the record's key id replaced. The Stores' links stay, and `--detail`
says `"outcome":"rotated"` (read from source; not run on MinIO or R2).
Then revoke the old key. A `create` or `restore` with a revoked key fails
with `Failed: remote refused: HTTP 403 InvalidAccessKeyId`, and `list` names
the bucket in `not_listed` with `reason` `refused` and a `fix` that connects
it again; the secret is never printed.

## Troubleshooting

The table shows a refusal as `Code: message`; the CLI prints it as
`error: <message>  (<Code>)`, or as one JSON line with `--json`. It lists
what `create` and `restore` answer. `connect` reports a key the bucket
refuses as `Unavailable: <name> refused the key at <url>: HTTP <status>
<code>; nothing was recorded`, a bad request as `InvalidInput`, and any
other failed listing as `Unavailable: <name> did not answer at <url>: …`.
`list` does not fail for one bucket: it names the bucket in `not_listed`
with a `reason` such as `refused`, `lost` or `timeout` and its message, and,
when the key was refused (HTTP 401 or 403), a `fix` that connects it again.

| Refusal | Meaning |
| --- | --- |
| `Failed: remote refused: HTTP 403 SignatureDoesNotMatch` | wrong secret |
| `Failed: remote refused: HTTP 403 InvalidAccessKeyId` | unknown or revoked access key |
| `Failed: remote refused: HTTP 404 NoSuchBucket` (MinIO), `HTTP 403 AccessDenied` (R2) | bucket missing, or the key cannot see it |
| `Failed: remote unavailable (nothing sent): …` | endpoint not reached (host, port, TLS); nothing was sent |
| `Failed: no Store <file> on the remote: remote file missing` | no backup of that name under the prefix |
| `Exists: … written by another home` | another home owns that file; use another file name |
| `Conflict: …` | the bucket copy or the local Store changed since this home's last transfer, or (restore) the file lacks what the Store holds: restore it [under a new name](#6-restore-and-inspect) |
| `Busy: another backup.create of Store … is running` | wait for it to finish |
| `Failed: remote file integrity: … sha256 mismatch` | the object is damaged; nothing installed, the existing Store is untouched |
| `Unknown: …` (create) | the request was sent and its answer lost; the object may or may not have been replaced. LayerFS never resends. Run `backup list` and restore the copy to check it |

A network that drops mid-transfer is noticed within the request timeout
(60 s); a server that closes the connection fails at once.

## Cleaning up

| Left behind | By | Clean up |
| --- | --- | --- |
| Incomplete multipart uploads | a create killed or cut mid-upload | `mc ls --incomplete lab/layerfs-test/backups/shop/store.sqlite` (MinIO lists them by exact key) and `mc rm --incomplete --recursive --force …`; R2 aborts them after 7 days, or add a lifecycle rule |
| `store/<store>/store.sqlite.backup` (`backup.staging` for a Store behind a worker) | a killed create | removed by the next create of that Store |
| `store/.restore-<random>/` | a killed restore | removed by the next restore in the home |
| Piece objects (`<file>/store.sqlite.piece-NNNNNN`) | only objects above the largest single object | the next create of that file tries to delete those past its own (needs `DeleteObject`); remove others only when no manifest you keep names them |

Delete test objects with `mc rm --recursive --force lab/layerfs-test/backups/`
(MinIO) or the R2 dashboard. Disconnecting a bucket deletes nothing.

## Known limits

- Two homes creating the same file at the same moment are not serialized:
  the bucket has no compare-and-swap, so the last writer wins. Use one file
  per home.
- A backup copies the Store as of one read transaction while writers carry
  on; the restored history is one consistent point (tested with 148
  concurrent commits).
- Durable Stores are not run; backups were tested on Stores of the former Disposable profile (`synchronous=OFF`); Stores now open Normal (`synchronous=NORMAL`).
