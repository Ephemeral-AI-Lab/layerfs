# backup family

> **Status:** Current architecture guide for LayerFS 2.0.0; maintained with the source.

The `backup` calls: connect r2 or S3-endpoint buckets, list the Store files on them, copy a sqlite Store up to a bucket or back down to the host machine, and check a bucket, within the [SDK](README.md). `backup.doctor` is one of [the doctors](../../control/doctor/README.md).

| | |
| --- | --- |
| Source | [`crates/layerfs-api/src/families/backup`](../../../../api/crates/layerfs-api/src/families/backup) (one file per call), [`layerfs-store/src/backup`](../../../../control/crates/layerfs-store/src/backup), [`backup/jobs/restore.rs`](../../../../control/crates/layerfs-store/src/backup/jobs/restore.rs), [`backup/bucket`](../../../../control/crates/layerfs-store/src/backup/bucket) |
| Runs by default | the caller's process (records, bucket I/O); `backup.create` stages its snapshot on the Store's machine (here for the host machine, else in its worker) and the bytes go machine → this computer → bucket |
| Design | [Backups](../../control/backups/README.md), [buckets](../../control/backups/buckets.md) |

## Calls

```text
 connect <name> <url> --access-key K --key-stdin   (bucket name, url, key)
    v
 list [--bucket B]  <----------------------------------+
    |   behind | changed | missing | not_listed        |
 create <store> <bucket> [--file F]  (sqlite Store -> bucket) -- link saved
    v
 restore <bucket> <file> <store>     (bucket -> sqlite Store on the host machine) -- link saved
    v
 doctor <bucket>                     (record, key, reach, one listing)
 disconnect <bucket>                 (forget bucket, key and links; files stay)
```

| Call | Short answer | MCP |
| --- | --- | --- |
| [`backup.connect`](#backupconnect) | `{ ok }` | `admin` |
| [`backup.disconnect`](#backupdisconnect) | `{ ok }` + `unlinked` | `admin` |
| [`backup.list`](#backuplist) | `{ items: [{ bucket, file }] }` | `admin` |
| [`backup.create`](#backupcreate) | `{ file, size }` | `admin` |
| [`backup.restore`](#backuprestore) | `{ ok }` + `projects` | `admin` |
| [`backup.doctor`](#backupdoctor) | the doctor report | `admin` |
| [`backup.test_write`](#backuptest_write) | `{ ok, ... }` write probe | `admin` |

A bucket is an r2 or S3-endpoint bucket and prefix, recorded by name in
`backup/<name>/record.json`; each Store keeps one link per bucket in its
record (its file, heads, last transfer and last attempt, as
[`store get`](store.md#storeget) shows them). The connected buckets, each
with its provider, URL and key id (never the secret), are read with
[`home get --with tree --detail`](home.md#homeget). An object is
`<prefix>/<file>/store.sqlite` (whole, or a manifest) plus its pieces.
LayerFS attempts to delete bucket objects in two places only: after an
upload, a create deletes the pieces an earlier, larger upload of that file
left past its own, until the first one missing, and a failed delete does
not fail the create
([`bucket/pieces.rs`](../../../../control/crates/layerfs-store/src/backup/bucket/pieces.rs));
[`backup.test_write`](#backuptest_write), on a versioned bucket, deletes
the version of the probe it wrote, or names it in `retained`. It never
creates or deletes a bucket, and `disconnect` deletes nothing in it. A folder scope refuses every
`backup` call.

### backup.connect

Connect a bucket (r2, or an S3 endpoint) for Store backups.

```text
CLI     layerfs backup connect <name> <url> --access-key K --key-stdin
Node    await layerfs.backup.connect(name, url, { access_key, secret_key })
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `name` | name | the bucket's name in this home |
| `url` | text | the bucket's address: `r2://...`, or an S3 endpoint `http(s)://<host:port>/<bucket>/<prefix>` |
| `access_key` option | text | the key's id; required |
| `secret_key` option | content | the key's secret; required; the shell reads it from stdin with `--key-stdin` |

| Answer | Keys |
| --- | --- |
| short | `ok` |
| long | `ok, outcome, bucket, provider, url, access_key` |
| call | writes one call-log line; MCP `admin` |

Records a bucket after listing it once with the key
([`bucket/record.rs`](../../../../control/crates/layerfs-store/src/backup/bucket/record.rs)).
`url` names the provider, the bucket and the prefix:
`r2://<account>/<bucket>/<prefix>` (with `?jurisdiction=eu|fedramp`) or an
S3 endpoint `http(s)://<host:port>/<bucket>/<prefix>`; the prefix may be
empty, the bucket may not. An r2 bucket's region is `auto` and an S3
endpoint's `us-east-1`. `--access-key` is the key's id; its secret comes on
stdin with `--key-stdin` and no other way (Node passes
`secret_key`). Both are required: a command line without one is exit 2, and
a Node or MCP call without one is refused `InvalidInput` before
anything runs. The secret is kept in the home's secret folder
(`secret/bucket/<bucket>`, `0600`), never answered, and the call log records
its byte count only, as it does for the URL. The long form is `ok, outcome,
bucket, provider, url, access_key`, with `outcome` `connected`.

Connected again under a taken name at the same URL (the same provider,
bucket and prefix after parsing, with r2's account and `?jurisdiction=`
and an endpoint's scheme and host, the host and r2's account in lower
case and an endpoint's default port left out; `BucketRecord::same_place`),
it replaces
the key (spec v21): the one listing proves the new key first, and on
`Unavailable` the old secret and the record stay byte for byte. Then, under
the home lock, the secret is saved by one rename and the record's
`access_key` by one record write (`with_access_key`; every other field is
kept); if that write fails the old secret is put back. Store links live in
the Stores' records and are not read or written. `outcome` is `rotated`;
the short form is a first connect's. A record written before 2.0 has no
`access_key`: every call that needs its key is refused `Failed` with the
fix that connects it again at its URL.

| Refusal | When |
| --- | --- |
| `InvalidInput` | a bad URL or name; an empty key or secret |
| `Exists` | the name is taken by a bucket at another URL, before any request; the fix is `layerfs backup disconnect <name>`, and a new name works too |
| `Unavailable` | the bucket cannot be reached or refuses the key (the one listing failed) |

```bash
printf '%s' "$SECRET" | layerfs backup connect r2-main r2://<account>/backups/shop --access-key "$KEY_ID" --key-stdin    # (not run)
```

### backup.disconnect

Forget a bucket; its files stay.

```text
CLI     layerfs backup disconnect <bucket>
Node    await layerfs.backup.disconnect(bucket)
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `bucket` | name | a connected bucket's name |

| Answer | Keys |
| --- | --- |
| short | each when set: `ok`, `unlinked`, `unlinked_count` |
| long | `ok, unlinked, unlinked_count, outcome, bucket` |
| `unlinked[]` short | each a `store` |
| call | writes one call-log line; MCP `admin` |

Forgets a bucket, its key and every Store's link to it. Nothing in the
bucket is deleted and the bucket is not contacted. `unlinked` lists the
Stores whose link was removed (the first 20, `unlinked_count` only past
those). A failure part way leaves some links removed and the record in
place; calling again finishes it. No outcome is uncertain
([`bucket/connect.rs`](../../../../control/crates/layerfs-store/src/backup/bucket/connect.rs)).

### backup.list

The Store files in the connected buckets, with the Store each is linked to.

```text
CLI     layerfs backup list [--bucket B]
Node    await layerfs.backup.list({ bucket })
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `bucket` option | name | list only this bucket |

| Answer | Keys |
| --- | --- |
| short | `items`; when set: `not_listed` |
| long | `items, not_listed` |
| `items[]` short | `bucket`, `file`; when set: `size`, `store`, `behind`, `changed`, `missing` |
| `items[]` long | `bucket, file, size, store, behind, changed, missing, message, modified_at, sha256, heads_sha256` |
| `not_listed[]` short | `bucket`; when set: `blocked_by`, `reason`, `message` |
| `not_listed[]` long | `bucket, blocked_by, reason, message` |
| call | writes one call-log line; MCP `admin` |

One row per Store file in each connected bucket (or the one `--bucket`
names), and one per link whose file the bucket does not hold
(`missing: true`). `store` is the Store of this home linked to the file; an
unlinked file has none. `behind: true` says the Store changed since its last
backup (its heads read where it lives: in this process on this computer,
through the machine's worker otherwise); `changed: true` says the file in
the bucket is not the one the link last moved; each is null with a `message`
when it could not be read. A bucket that cannot be listed does not fail the
call: it is named in `not_listed` with `reason` `lost` or `timeout` (the
message says which), and the others are still listed. Not paged: a row per
Store file under each bucket's prefix; `sha256` is read for at most 64 files
of one listing and is null past that
([`jobs/list.rs`](../../../../control/crates/layerfs-store/src/backup/jobs/list.rs)).

```console
$ layerfs backup list
{"items":[]}
```

### backup.create

Back up a sqlite Store to a bucket.

```text
CLI     layerfs backup create <store> <bucket> [--file F] [--progress]
Node    await layerfs.backup.create(store, bucket, { file, on_progress })
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `store` | name | a sqlite Store |
| `bucket` | name | a connected bucket's name |
| `file` option | name | the file's name in the bucket; the Store's name when left out |
| `on_progress` option | function |  |

| Answer | Keys |
| --- | --- |
| short | `file`, `size`; when set: `unchanged` |
| long | `file, size, unchanged, outcome, store, bucket, object, sha256, heads_sha256` |
| call | sends progress; writes one call-log line; MCP `admin` |

Uploads a consistent snapshot of a sqlite Store and links the two, refusing
to overwrite a copy this home did not last write there
([`jobs/create.rs`](../../../../control/crates/layerfs-store/src/backup/jobs/create.rs)).
A Store unchanged since its link last moved that file (its heads, history
and the paths its projects hide, are the link's, the rule a restore uses
to replace a Store) is not sent again when the bucket still holds that copy,
written by this home with the Store's binding and the link's sha256, heads
and logical length. The layout must agree with the provider's limits.
A whole object's length must match the file. For pieces the object holds
the bounded manifest. These checks use the metadata from a single stat.
They cannot detect changed bytes under identical metadata and length.
The create records no `op`, sends no progress and answers
`unchanged: true` with `outcome: "unchanged"` and the link's copy
(#1240). A recorded `sending` or failed transfer (`attempt`) on the link
requires the full backup path. A Store-wide `last_op` alone does not.
A failed stat is the call's answer. A
`store upgrade` moves no head: a create after an upgrade alone answers
`unchanged`, and a restore brings that copy to the latest format.
`--file` defaults to the Store's name: `[A-Za-z0-9._-]`, at most 128, no
leading dot ([`registry.rs`](../../../../control/crates/layerfs-store/src/backup/bucket/registry.rs)).
It is recorded as the Store's `op` (`backup`), so every client reads the
Store `busy`; it runs beside the Store's readers. Progress is `{phase, done,
total}`: `check` (the bucket holds what this home expects), `snapshot`
(staged on the Store's machine), `send` (from a machine to this computer,
bytes), `hash`, `upload` (bytes); at most one byte update per 250 ms, each
phase's exact last count before the next starts
([`jobs/progress.rs`](../../../../control/crates/layerfs-store/src/backup/jobs/progress.rs)).
The upload hash and size must match the staged snapshot on either machine.
The provider verifies the outgoing buffers against that hash before it
finishes a PUT, completes a multipart upload or renames a local file.
For a segmented Store, the initial pass also hashes each piece. The provider
checks each piece before publishing the manifest, whose body has its own
digest. A failed replacement can leave numbered pieces from different
attempts. Downloads still check each piece and the complete Store.

The stage is removed afterwards. A staged snapshot or local staging file a
failed or killed `backup.create` left past `check` stays in
the fixed staging slots. The next `backup.create` clears them under
`backup.lock`. A move sweeps host slots and worker retirement removes
its folder. Older `backup_staged` entries still name their original machine. Before its first upload request the
link names the copy it is about to send (`sending`), so a backup killed,
or whose answer is lost, after its upload replaced the bucket's copy
leaves that copy known. On a later explicit create, the last stat before
upload can identify the pending copy by digest. A conflicting writer or
Store binding still prevents replacement. The create records the observed
copy as `last` alongside its new `sending` in one write. This preserves
both possible outcomes if the new reply is lost too. The observed time
is the object's modification time, or null if unknown. A known digest
from either field permits replacing a legacy copy. Incomplete evidence
leaves heads and logical size unknown and cannot qualify for unchanged.
A failed transfer records an `attempt`. The long form is `file,
size, unchanged, outcome, store, bucket, object, sha256, heads_sha256`.

| Refusal | When |
| --- | --- |
| `InvalidInput` | a PostgreSQL Store (back it up with PostgreSQL's tools); a bad `--file` |
| `Busy` | a move or remove runs on the Store, or another backup of it runs in this home |
| `Exists` | another home wrote the object |
| `Conflict` | the object is neither the copy this home last moved nor the one an earlier create of this Store began to send, or exists when none was expected; nothing is uploaded |
| `Failed` | the snapshot, a piece read or the upload failed; the staged size or digest changed before or during upload |
| `Stopped` | stopped by the caller (`detail { phase, committed, where }`: `committed: false` before `upload`, or `committed: true` if interrupted on post-upload Store lock wait, settling `op` into `last_op { outcome: "stopped" }` while preserving `sending`; `where` is the Store's machine) |
| `Unavailable` | the OS refused to start the thread of the transfer (`hash`, `upload`): the transfer did not start, and nothing was uploaded |
| any code, `detail.committed: true` | the upload committed but the create's end could not be written: `backup <file> is in bucket <bucket> as <object>, but its end was not written: …`, with `detail.file` and `detail.object` (the backup is in the bucket) |
| `Unknown` | the reply to the upload was lost, or the transfer thread panicked after `sending` was recorded: the file may or may not be replaced, and nothing is resent. The Store stays `ready` and settles into `last_op` (plus `attempt` with `"its outcome is not known: its process ended in phase <phase>"` and any legacy `backup_staged` leftover; a stopped create without `Unknown` writes `"stopped in phase <phase>"`) on the next call that takes its record for an operation, such as `backup create` (which clears `backup.create`'s `last_op` once it succeeds) |

### backup.restore

Restore a Store file from a bucket as a sqlite Store on this computer.

```text
CLI     layerfs backup restore <bucket> <file> <store> [--progress]
Node    await layerfs.backup.restore(bucket, file, store, { on_progress })
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `bucket` | name | a connected bucket's name |
| `file` | name | a Store file in the bucket, as `backup list` names it |
| `store` | name | the sqlite Store it becomes on this computer |
| `on_progress` option | function |  |

| Answer | Keys |
| --- | --- |
| short | each when set: `ok`, `projects`, `projects_count` |
| long | `ok, projects, projects_count, outcome, store, bucket, file, size, sha256, heads_sha256` |
| `projects[]` short | each a `project` |
| call | sends progress; writes one call-log line; MCP `admin` |

Reads `file` from the bucket into the sqlite Store `store` on this computer:
a new Store (`outcome` `created`), or a replacement for an idle Store on
the host machine unchanged, in history and in the paths its projects hide,
since its last backup or restore through this bucket, when `file` holds all
that the Store does (`outcome` `replaced`), held as the Store's `op` (`restore`). Replacing an
existing Store hands off any idle host worker lease via `handoff` (`store.close`
allowing `backup.restore`) and settles the Store lease before checking `replaceable`
and cleaning `restore_staging`. If
`store/<name>/` already exists, the kernel guard runs before anything is
staged and again under the home lock before the install. Progress phases:
`check`, `download` (bytes), `verify` (the bytes open as a Store),
`install`. Replacement persists `install` once, with the verified file identity
before emitting install progress and taking the home lock. Home and Store lock waits wake cooperatively on stop.
`projects` lists the projects the restored file holds (the first
20); each project's record is rebuilt as `project init` writes it, and
records of projects it lacks are removed
([`record/restored.rs`](../../../../control/crates/layerfs-store/src/data/project/record/restored.rs)).
After a complete, verified download the home lock protects publication.
For a new name, restore hard-links the file without overwriting a destination,
writes project records, then publishes the Store record with the bucket link.
A lost reply grants no overwrite permission. A retry that finds an existing
Store must pass the replacement checks, including history coverage. Replacement
records `op` (`restore`, `install`, `op.args.staged` holding `(dev, ino)` and
link metadata), rechecks the binding, operation and link and runs `replaceable`
under the Store lock before renaming the file. It then writes the
project records before `ended::finished` drops `op`, clears any prior `last_op` for `backup.restore`, and sets the link (or returns `Stopped` with `committed: true` if interrupted while waiting on the Store lock after install, settling `op` into `last_op { outcome: "stopped" }` and writing the link via `intent::end_refusal`, or retiring `op` in-process if the Store lock stays held so the Store immediately reads `ready` and the next call that takes the record for an operation settles it via `settle::touch` into `last_op`). `restore::settle`
compares `store.sqlite`'s `(dev, ino)` against `op.args.staged` (older records without this
identity cannot establish a rename from heads): before install (`!op.uncertain()`, absent target file, or mismatched `staged`) it drops `op` and writes
`attempt` (`"stopped in phase <phase>"` when stopped or resolved not installed
via `op.args.staged` / absent target file, or `"its outcome is not known: its process ended in phase <phase>"`
when `Unknown` before `install` or when a legacy record lacking `op.args.staged`
cannot prove an `uncertain` `install` did not happen), and after install it rebuilds project records from the local Store's
catalog (`projects_in_diagnostic`), writes the link from `op.args` (keeping any
previous link on legacy records without transfer metadata) and drops
`op`. The next `backup.restore` sweeps ended staging folders by their locks,
and `store.remove` checks those naming its Store even without a legacy
`restore_staging` entry. The sweep also removes what a new-Store restore killed between `hard_link` and
`record.write` left: its project records, then the link and the folder
([`jobs/restore.rs`](../../../../control/crates/layerfs-store/src/backup/jobs/restore.rs)).
A restore holds the lock of its staging folder until it ends, and
`home.move` refuses `InUse` while it is held.

The heads a link records cover the paths its projects hide. A link recorded
without them matches a Store whose projects hide nothing (a hidden path is
never unhidden) and no Store that hides a path: restore the file under a new
name.

A file that lacks something the Store holds never replaces it: a project, a
Branch, Commits of a Branch, a removal of either, or a hidden path. That is an
older file, a bucket's file rolled back to an earlier version, or one that went
another way since. A file that goes on from the Store, such as a newer backup
from another computer, replaces it, and what that computer removed or hid
since is then removed or hidden here too. The comparison runs after the
download and before anything is replaced
([`jobs/restore_lost.rs`](../../../../control/crates/layerfs-store/src/backup/jobs/restore_lost.rs)).
To go back on purpose, restore the file under a new name. No refusal says to
back the Store up first: under the file's own name that would replace the file.

Some files are refused though nothing would be missed: one whose Branch a
`commit --force` moved off the Store's head; one from which a removed project
or Branch was also collected (`store compact`) on another computer; one that
hides a path this Store hides too, but hid it at an earlier point; one with a
new Branch under a name this Store removed; and, when this Store was compacted
since, one with a new project or Branch that the Store cannot tell from one it
removed and collected (the message says it "may have removed it"), and one that
removed a Branch whose head here is not a Commit made on it.

Some removals can come back unseen, because a compaction forgets what was
removed and compactions are only counted: what only this Store removed and
collected returns from a file whose Store was compacted at least as often as
this one since the two were one. A Branch it removed and collected also returns
when the file has newer Commits on it, or when this Store made a new Branch of
that name and has no Commit on it yet.

A Branch is known by its project and its name. When both computers made one of
the same name and the other removed its own, this Store's is removed too if it
has no Commit of its own and the Store was not compacted since. In all these
cases the file holds every Commit of this Store's Branches.

A Store of an older format than this build's cannot be compared: a different
file over it is `Failed`. The message says how to upgrade the Store, and the
`fix` restores the file under a new name.

| Refusal | When |
| --- | --- |
| `Unsupported` | the Store to replace is not on the host machine (move it there first); `store/<name>/` exists and is not a private `0700` folder of this user |
| `InUse` | a process holds the Store, a Sandbox of it is recorded (the next field `sandboxes` names them; when no process holds it the `fix` removes them, as `store.move`'s), or its `-wal`/`-shm` exists |
| `Conflict` | the Store changed since its last transfer through this bucket (a path hidden since included), has no link, or was replaced during the download; or `file` lacks what the Store holds (the message names the first 5 losses). The `fix` restores the file under a new name when a free one fits; a Store that changed during the download has none |
| `Exists` | a Store of that name was made during the download |
| `Stopped` | stopped by the caller (`detail { phase, committed, where }`: `committed: false` before `install` / `rename`, or `committed: true` after the new Store record appears or during the post-replacement Store lock wait. Only replacement needs recovery, settling `op` into `last_op { outcome: "stopped" }` and writing the link or retiring `op` in-process if the lock stays held; `where` is the Store's machine or target in-process host machine) |
| `Busy` | another writer held the Store when the two were compared; nothing was replaced |
| `Failed` | the download or its checks failed; the Store and the file could not be compared, as when the Store is of an older format (the message says how to upgrade it); the backup's binding is another Store's; the restored Store's projects cannot be read; the home moved (`home.move`) before the staging folder was made |
| `Unavailable` | the OS refused to start the thread of the download: the transfer did not start, and nothing was downloaded |
| record failure, `detail.committed: true` | the Store was installed but its records were not all written: `Store <name> was replaced` `by the restore, but its records were not all written: …`; the restore is left uncertain for the next call to settle, and only when that write fails too does `detail.settle` say the record still names it |

### backup.doctor

```text
layerfs backup doctor <bucket>
layerfs.backup.doctor("bucket")
```

Check that the bucket answers one signed read with the saved credentials.

The [finding contract](../../control/doctor/findings.md) defines status, rollup, evidence and
remedies. `--detail` includes all checked nodes. In the CLI, `--fail-on`
sets which finding status exits 1.

Source: [`backup.doctor`](../../../../api/crates/layerfs-api/src/families/backup/doctor.rs).

### backup.test_write

```text
layerfs backup test-write <bucket>
layerfs.backup.test_write("bucket")
```

This call changes the bucket. With object versioning enabled, it writes a
small object, reads it back, then deletes its exact version. The answer
contains `ok`, the attempted `steps` with their outcomes and evidence, and
`retained` with the key and version when cleanup could not be confirmed.
The CLI prints this report and exits 1 when `ok` is false. Ctrl-C, SIGTERM
and a Node `AbortSignal` stop the probe at a step boundary. The skipped
step has outcome `cancelled`. If the PUT may
have created a version, reconciliation and cleanup still run once, within
their own deadlines, and the report names anything potentially retained.

Source: [`backup.test_write`](../../../../api/crates/layerfs-api/src/families/backup/test_write.rs).

## Family errors

`InvalidInput` (a bad name, URL or `file`; a folder scope), `NotFound` (no
bucket or Store of that name), `Busy` (a live operation on the Store; dead Store ops settle into `last_op`), `Unavailable` (a bucket that does not answer or refuses the key; the
Store's machine is stopped or its worker gone,
[`executor.rs`](../../../../control/crates/layerfs-store/src/admin/route/executor.rs)),
`Failed` (a bucket or step failure that ran once), `Unknown` (an uncertain
upload, or a lost worker answer). New backups of a Store on a removed
platform's machine are `Unsupported`
([`guard/platform_policy.rs`](../../../../api/crates/layerfs-api/src/dispatch/guard/platform_policy.rs)).

## Related

- [Backups](../../control/backups/README.md), [buckets](../../control/backups/buckets.md).
- [store family](store.md), [Doctors](../../control/doctor/README.md).
- [Errors and events](../calls/errors-and-events.md).
