# Backups

> **Status:** Current architecture guide for LayerFS 2.0.0; maintained with the source.

Whole sqlite Store backup to a bucket and restore from it, over bucket drivers
that know nothing about Stores.

| | |
| --- | --- |
| Layer | [Control](../README.md) |
| Crates | `layerfs-store` (`backup/`: the `backup` calls and the bucket drivers) |
| Source | [`layerfs-store/src/backup`](../../../../control/crates/layerfs-store/src/backup): [`jobs/`](../../../../control/crates/layerfs-store/src/backup/jobs), [`copy/`](../../../../control/crates/layerfs-store/src/backup/copy), [`bucket/`](../../../../control/crates/layerfs-store/src/backup/bucket), [`providers/`](../../../../control/crates/layerfs-store/src/backup/providers) |
| Uses | [Engine: Store](../../engine/store/README.md), [Engine: Store, SQLite](../../engine/store/sqlite.md), [Stores and projects](../stores-and-projects/README.md), [Home](../home/README.md), [Machines: workers and reach](../machines/workers-and-reach.md) |
| Used by | [SDK: backup](../../api/sdk/backup.md), [Doctor](../doctor/README.md) (bucket diagnostics) |
| Flows | [Flows](../../flows/README.md): backup and restore |

## Picture

```text
 caller process: holds the bucket key; every bucket request is sent from here
+----------------------------------------------------------------------------+
| layerfs-store backup/       backup/copy/             backup/bucket/         |
|  connect, disconnect        copies: check, list --->  Driver (sealed)       |
|  list (states) ---------->  heads digest              pieces: whole, or     |
|  create: stage on the Store's machine (store.file)    pieces + manifest     |
|    [worker: 8 MiB reads into this process] -------->  upload                |
|  restore: install, <------- load: download, verify,   download              |
|    records                  open Normal, link            |                  |
+----------------------------------------------------------|-----------------+
                                                           v once per request
     local_folder (tests)  |  minio --+--> s3_api: SigV4 over HTTP/1.1
                              r2 -----+
     bucket: <prefix>/<file>/store.sqlite  [ .piece-000000 ... ]
```

The bucket drivers in `backup/bucket/` (with `providers/` and `s3_api/`)
hold files by name and nothing else; the drivers, pieces and manifest are
on [Buckets](buckets.md). `backup/copy/` turns a Store file into one bucket
file and back; `backup/jobs/` runs the `backup` call family, and the bucket
records are `backup/bucket/record.rs`. Before #828 the drivers and copies
were the `layerfs-bucket` crate. Where each call runs
is in the [control layer table](../README.md).

## What it does

The unit is a whole sqlite Store with every project in it, held as the object
`<prefix>/<file>/store.sqlite` (`store_object(file)`). `file` defaults to the
Store's name and need not equal it. LayerFS never opens SQLite over the network.
A PostgreSQL Store is not backed up here.

| Behaviour | Detail | Source |
| --- | --- | --- |
| `backup.connect(name, url, { access_key, secret_key })` | URL `http(s)://host:port/<bucket>/<prefix>` (MinIO) or `r2://<account>/<bucket>/<prefix>[?jurisdiction=eu\|fedramp]` (R2); the secret from stdin (`--key-stdin`). Region `us-east-1` (R2 always `auto`), part size 64 MiB. One listing proves the bucket answers with that key, then the secret goes to `secret/bucket/<name>.json` and `backup/<name>/record.json` (with the key's id, `access_key`) is written under the home lock (outcome `connected`). Under a taken name at the same URL (`BucketRecord::same_place`: provider, bucket, prefix, r2 account and jurisdiction, endpoint scheme and host, the host and account in lower case and an endpoint's default port left out) it replaces the key after the same listing: the secret by one rename, then the record's `access_key` by one record write, the old secret put back if that write fails (a put-back that fails too is said in the refusal); Store links are untouched (outcome `rotated`, spec v21). At another URL the name is `Exists` with the fix `layerfs backup disconnect <name>`, before any request. | [`connect.rs`](../../../../control/crates/layerfs-store/src/backup/bucket/connect.rs), [`record.rs`](../../../../control/crates/layerfs-store/src/backup/bucket/record.rs) |
| `backup.disconnect(name)` | Removes the bucket record and every Store's link to it; answers `{ disconnected, unlinked }`. The objects stay. | [`connect.rs`](../../../../control/crates/layerfs-store/src/backup/bucket/connect.rs) |
| `backup.list(bucket?)` | One listing per bucket. Each copy gets one item per linked Store: `current`, `store_changed` (Store heads differ from the link's), `bucket_changed` (copy sha256 differs from the link's last), `both_changed`, `unknown` with `reason` (Store not on the host machine, PostgreSQL, or a link or listing without heads or sha256), `unlinked`, or `missing` (linked, gone from the bucket). | [`list.rs`](../../../../control/crates/layerfs-store/src/backup/jobs/list.rs) |
| `backup.create(store, bucket, file?)` | Steps below. Answers `{ store, bucket, file, object, bytes, pieces, sha256, heads }`. | [`create.rs`](../../../../control/crates/layerfs-store/src/backup/jobs/create.rs) |
| `backup.restore(store, bucket, file?)` | Steps below. `file` is the argument, else the Store's link, else the Store's name. Answers `{ store, bucket, file, bytes, sha256, heads, projects }`. | [`restore.rs`](../../../../control/crates/layerfs-store/src/backup/jobs/restore.rs) |
| Store link | The Store record's `backups.<bucket>`: `file`, `heads`, `last { op, at, bytes, sha256 }`, written after each create (`op: create`) and restore (`op: restore`); `sending { file, at, bytes, sha256 }`, the copy a create is about to send, written before its first upload request and gone from the link the next create or restore that works writes. Holds no secret. | [`link.rs`](../../../../control/crates/layerfs-store/src/backup/copy/link.rs) |
| Heads digest | sha256 of the sorted `layerfs_persistence::read_heads` lines, each followed by `\n`, read on a connection of its own. It changes exactly when what a restore would bring changes: the history, or a path a project hid (`project.hide_path`), which moves no head. A link's digest covers the hidden paths; one recorded without them matches a Store whose projects hide nothing, and no Store that hides a path. | [`heads.rs`](../../../../control/crates/layerfs-store/src/backup/copy/heads.rs) |
| Copies | `check(driver, file)`: one stat, `Absent` or `Present(Copy { file, bytes, modified, sha256, heads })`. `list_stores(driver)`: one listing, every `<file>/store.sqlite` in name order, plus at most 64 stats where the listing lacks metadata; a pieced copy with unread metadata counts its pieces' sizes. | [`list.rs`](../../../../control/crates/layerfs-store/src/backup/copy/list.rs) |
| Progress | `{ phase, done, total, pieces }`. Create: `check`, `snapshot`, `send` (worker only), `check`, `hash`, `upload`. Restore: `check`, `download`, `verify`, `install`. Byte counts at most every 250 ms plus each phase's exact last count; the transfer runs on a thread of its own, admitted before the transfer: one the OS refuses is `Unavailable` ("the transfer did not start: its thread did not start (…)") and none of the work runs; a panic in the work is caught as `TransferPanic` (never resumed), so `backup.create` always runs `ended::create_failed` and `backup.restore` runs `ended::failed` once it has recorded an `op`: a known outcome clears `op` and records the attempt, an `Unknown` one leaves `op` uncertain for `settle` to turn into `last_op` (with `attempt` and any leftover) on the next call that takes the Store's record for an operation, such as the next `backup create`, a lease-taking call or `store move`; a live read never rewrites it (R4). | [`progress.rs`](../../../../control/crates/layerfs-store/src/backup/jobs/progress.rs) |
| Library `push` and `pull` | The same sequences in one process (`push` adds a `statvfs` room check and a 16 MiB manifest bound). Only tests call them; the calls above use the stage step, `pieces::upload` and `load`. | [`object.rs`](../../../../control/crates/layerfs-store/src/backup/copy/object.rs), [`load.rs`](../../../../control/crates/layerfs-store/src/backup/copy/load.rs) |
| Providers | `Provider` (MinIO, R2) builds every driver from the bucket's record; each Store's remote file is `<store>/store.sqlite` under the bucket's prefix (`store_object`). No 1.1.0 link file (`remotes`, `remote-state/<store>`) is read. | [`registry.rs`](../../../../control/crates/layerfs-store/src/backup/bucket/registry.rs) |

### `backup.test_write`

The explicit write test checks versioning, creates one object conditionally,
reads its owned version and attempts to delete only that version. Each
request has a fresh deadline. Cancellation can stop before the PUT or skip
the read after it. An uncertain PUT still gets one reconciliation read, and
a known owned version still gets one cleanup attempt. The answer carries
the key and version, when known, if cleanup remains unconfirmed.

### `backup.create`

| # | Step | Source |
| --- | --- | --- |
| 1 | Read the bucket and Store records, refusing PostgreSQL and any live blocking operation (`unblocked()`). Hold the Store's lease, then take `store/<s>/backup.lock` (`flock`, no wait). Then, in this order, before `op`: `leftovers::clean` (`When::Before`, holding `backup.lock`) settles any dead `backup.create` (recording `attempt` when past `check` or `Unknown` — `"stopped in phase <phase>"` when stopped without `Unknown`, or `"its outcome is not known: its process ended in phase <phase>"` when `Unknown` — and `backup_staged` when staged files may remain) or any other dead Store operation into `last_op` (that settle's failure, a live operation holding the Store and a stop are the call's answer), then deletes what the record names on other machines, each failure in `sweep.jsonl` with the entry kept; the staged copy on the Store's own machine, recorded or not, is unstaged (`leftovers::unstage_backup`) and only then leaves the record, and a failure there refuses the call. Read the record again and compute `expected`: the link's last sha256 when the link names this `file`, else the object must be absent; or the link's `sending` sha256 for this `file`, the copy an earlier create began to send. Then begin `op` (`check`). | [`create.rs`](../../../../control/crates/layerfs-store/src/backup/jobs/create.rs), [`leftovers.rs`](../../../../control/crates/layerfs-store/src/admin/record/leftovers.rs) |
| 2 | `check`: one stat. The object must match `expected`, and its `layerfs-exported-from` must name this home. | same, `check` |
| 3 | Stage (`snapshot`) on the Store's machine (in process on the host machine, else the worker's `store.file` step): remove any old `<store>.backup`, copy the live Store with `VACUUM INTO` in one read transaction, answer `{ bytes, sha256, heads, sqlite }`. | [`step_run.rs`](../../../../control/crates/layerfs-store/src/backend/sqlite/step_run.rs) |
| 4 | Worker only (`send`): read the copy in 8 MiB steps into `store/<s>/backup.staging` and compare its sha256 with the worker's. | [`create.rs`](../../../../control/crates/layerfs-store/src/backup/jobs/create.rs), `fetch_staged` |
| 5 | Metadata: `layerfs-sqlite`, `layerfs-binding` (hex; not a secret; the cursor key never leaves its holder), `layerfs-exported-from` (`<home id>/<machine>`), `layerfs-heads` when readable. | same; [`create.rs` (bucket)](../../../../control/crates/layerfs-store/src/backup/copy/object.rs) |
| 6 | `check` again, `op` to `hash`, then `pieces::upload_announced` (`hash`, `upload`): once the copy is hashed and before any request, one record write under the Store's lock names it as `sending` in the link and moves `op` to `upload`, so a create killed while hashing records `hash`, as a stop there answers (B9). A create killed, or whose answer is lost, after its upload replaced the object leaves the link naming that copy, so the next create's `check` takes it as this home's. | [`pieces.rs`](../../../../control/crates/layerfs-store/src/backup/bucket/pieces.rs) |
| 7 | Remove the staged copies (`unstage`) whatever happened; on success save the link and clear any prior `last_op` for `backup.create` (`ended::finished`). Failures settle through `ended::create_failed`: a cooperative stop settles `op` into `last_op { outcome: "stopped" }` via `intent::end_refusal`, and an ordinary failure drops `op` without writing `last_op`; both record `attempt` on the link and `backup_staged` in `leftovers` when staged copies may still exist. An end that cannot be written goes beside the call's refusal as `detail.settle { code, message }` (`intent::with_settle`, layerfs-project#373 B6), its `op` retired in this process. After the upload, a failure of that save answers `backup <file> is in bucket <bucket> as <object>, but its end was not written: …` with `detail.committed: true`, `file` and `object` (`ended::uploaded`, layerfs-project#373 review 4). An `Unknown` failure only leaves `op` marked uncertain, for `settle` to turn into `last_op` (recording `attempt` and any `backup_staged`) on the next call that takes the Store's record for an operation, such as the next `backup create`, a lease-taking call or `store move`. | [`create.rs`](../../../../control/crates/layerfs-store/src/backup/jobs/create.rs), [`ended.rs`](../../../../control/crates/layerfs-store/src/backup/jobs/ended.rs) |

### `backup.restore`

| # | Step | Source |
| --- | --- | --- |
| 1 | Existing `store/<name>` folder (if present): `store.create`'s kernel guard requires a real `0700` directory of this user (`Unsupported`, `chmod 700` before any staging). Existing Store: refuse PostgreSQL; recover any stale `worker-close` fence (`handoff::recover`), settle dead `op`s and delete recorded leftovers (`leftovers::clean`, `restore_staging` among them). Under the home and Store locks via `family::begin_maintenance`, check `unheld()`, on the machine whose calls run in this process (`macos-host` on macOS and `linux-host` on Linux; `Unsupported` on a host with none), and no non-worker lease holder or running Sandbox, exempting a live compatible host worker via `handoff::finish` (`store.close` allowlisting `backup.restore`). Then take the Store lease (`family::settle`), re-check `replaceable` (heads equal to the link's, no `-wal` or `-shm`) under the home and Store locks, and drop stale create staging (`stale_here`). A new Store gets a fresh cursor key. | [`restore.rs`](../../../../control/crates/layerfs-store/src/backup/jobs/restore.rs), [`handoff.rs`](../../../../control/crates/layerfs-store/src/admin/host_worker/handoff.rs), [`inventory.rs`](../../../../control/crates/layerfs-sandbox/src/status/inventory.rs) |
| 2 | Make `store/.restore-<random>/` with a held `lock` file under a stoppable home lock, then its `store-name` file naming the Store (so `store.remove` counts only its own Store's folders, and a folder naming none counts for no Store: the name is written under the home lock before any download, and a sweep empties a folder before its name and lock go, layerfs-project#373 review item 6); first remove older restore folders whose lock can be taken, along with what a killed new-Store restore left in a Store folder with no record: once its `store.sqlite` proves to be a hard link to that restore's download, the project records it wrote first, then the link, then the folder (a project folder or link that cannot go keeps the restore folder, for the next sweep). `store.create` and the first `store.connect` of a PostgreSQL Store run the same sweep under the home lock when the Store's folder exists without a record, and refuse `Exists` while project records stay there, naming what the folder holds, so a new Store never takes them over. The held lock is what `home.move` reads under the home lock: it refuses `InUse` while one is. A home that moved before this step (no `layerfs.json`, checked before and under the home lock) refuses `Failed`. | [`staging.rs`](../../../../control/crates/layerfs-store/src/backup/jobs/staging.rs) `Staging`, `sweep`, `remove_folder`, `downloading` |
| 3 | `load` into it: `installer_user` (daemons' user), make the destination directory `0700` when absent (`install::make_private_directory`), `kernel_guard` on the Store file (a guard refusal removes only the still-empty directory this call's `mkdir` made; installer-user or `mkdir` failure removes nothing), no Store at the target, no sidecars; stat the object and take `layerfs-binding` and `layerfs-sqlite`; download to `<target>.pulling` (0600, create-new) through `pieces::download`. | [`restore.rs` (bucket)](../../../../control/crates/layerfs-store/src/backup/copy/load.rs) |
| 4 | `verify`: bring the private download to the latest format with the chain `store upgrade` runs (`layerfs_persistence::upgrade::upgrade_sqlite`, #804; a current copy is left as it is; a format the chain does not take, such as schema version 1 or a newer build's, is refused in the engine's words, so a 1.x backup no longer restores), then open the bytes as a Normal Store with that binding and cursor key, close, read heads, require no `-wal`/`-shm` left; `install`: `Shown::transfer_with` advances the overwrite `op` to `install` as `load` enters `install` before taking the stoppable home lock, and `load` hard-links the verified copy into place inside staging. | same |
| 5 | The binding must be the existing Store's. Read the Store's projects and each one's `main` Branch on a connection of the call's own. | [`restore.rs`](../../../../control/crates/layerfs-store/src/backup/jobs/restore.rs), `projects_in` |
| 6 | Under the stoppable home lock: plan each project's record before the install (rebuilt as `project.init` writes it with `manifest` and `installed` from `main`, binding, cursor key, file length and `layerfs-sqlite` version; complete records kept, incomplete ones completed, no `main` keeps the listing record; an unencodable manifest refuses here). Record `op` (`restore`, `install`, `uncertain: true`) with `op.args.staged` (`dev`, `ino`) and link metadata before `install`. Then `backup::restore::install` re-checks the target's folder with the kernel guard, so a folder that appeared or lost its privacy during the download is refused `Unsupported` with nothing installed. A new Store is hard-linked (never over one that appeared), its project records written, then its record with `op`, so a read that sees the Store sees its projects (a kill between the two leaves project records with no Store record, which step 2's sweep removes; a record that cannot be written removes the project records and the link, a path already gone being no failure, and what it could not remove goes beside the refusal as `; cleaning up failed too: …` and `detail.cleanup { code, message }`, layerfs-project#373 N4); replacing an existing Store takes the stoppable Store lock to re-check binding and `replaceable` and rename over, then drops it. Next `Records::write` writes the planned project records and removes records of absent projects under the home lock, and `ended::finished` takes the stoppable Store lock to drop `op`, clear any prior `last_op` for `backup.restore`, and set the bucket link in one Store record write (returning `Stopped` with `committed: true` if interrupted on that post-install lock wait without rolling back, settling `op` into `last_op { outcome: "stopped" }` and writing the link via `intent::end_refusal`; any other failure of the record writes after the install answers `Store <name> was replaced by the restore, but its records were not all written: …` with `detail.committed: true`, the `op` left uncertain and no longer this process's for the next call to settle (`ended::replaced`, `intent::leave`), and only when that write fails too `detail.settle` beside it, saying the record still names the restore, its `op` retired in this process; layerfs-project#373 review 3). The staging folder goes when the call ends. | [`restore.rs`](../../../../control/crates/layerfs-store/src/backup/jobs/restore.rs), [`restored.rs`](../../../../control/crates/layerfs-store/src/data/project/record/restored.rs), [`ended.rs`](../../../../control/crates/layerfs-store/src/backup/jobs/ended.rs) |

The download, its checks and reading the Store's projects run before the home
lock; the stoppable home lock covers planning each project's record (without the Store
lock), recording `install` `op`, the install (taking the stoppable Store lock only to re-check and rename over an
existing Store), writing the project records (without the Store lock) and
`ended::finished` (dropping `op`, clearing any prior `last_op` for `backup.restore`, and writing the link under the stoppable Store lock); refusals before return route through `ended::failed` or `ended::restore_committed_stopped` (`intent::end_refusal`, taking the Store lock with its ordinary bounded wait on `Stopped` too, and retiring `op` in-process only if the Store lock stays held past it), settling a cooperative `Stopped` into `last_op { outcome: "stopped" }` and dropping `op` on ordinary failures while recording `attempt` on pre-install failures or the restored link when already committed.
When a `backup.restore` is interrupted and settled later (`settle::touch` -> `restore::settle`),
`store.sqlite`'s `(dev, ino)` is compared
against `op.args.staged` (falling back to heads on legacy records, or returning `BeforeKnown` directly when `!op.uncertain()`): before
install it drops `op` and writes `attempt` (`"stopped in phase <phase>"` when stopped
or resolved not installed via `op.args.staged` / absent target file, or
`"its outcome is not known: its process ended in phase <phase>"`
when `Unknown` before `install` or when a legacy record lacking `op.args.staged`
cannot prove an `uncertain` `install` did not happen), while after install it reads
the restored Store's projects via `projects_in_diagnostic` with no lock held and,
under the home and Store locks, reads the project entries again and rebuilds them
(`restore_settle::Rebuild`: `records` + `Records::write`), never from entries read
before those locks; an entry a live project operation holds that this would rewrite
or remove refuses the settle `Busy` naming that operation, writing nothing and
keeping `op` until it ends (S3, layerfs-project#373 B5), on a write call; a lease or
mount (`settle_dead`) is not refused for it and goes on, the `op` kept (#373 review F7); it writes the link
from `op.args` (keeping any previous link on legacy records without transfer metadata) and drops `op`, recording `restore_staging` in `leftovers`.
A restore opens the bytes
with the Normal profile (WAL, `synchronous=NORMAL`), the only SQLite Store
profile; Durable execution is `NOT_RUN — disabled by owner until explicit
reauthorization`.

## Invariants

| Rule | Enforced by |
| --- | --- |
| Every bucket request is sent from the caller's process; a worker stages and serves bytes but never sees the key. | [`create.rs`](../../../../control/crates/layerfs-store/src/backup/jobs/create.rs) |
| Records hold the key's id, never its secret, which is in the home's secret folder and read on each call; a record with no `access_key` (written before 2.0) is refused `Failed` with the fix that connects it again at its URL, and no `env:` or `file:` key reference is read. To change a key, connect again at the same URL: the Stores' links stay. | [`record.rs`](../../../../control/crates/layerfs-store/src/backup/bucket/record.rs) `credentials`, [`secret.rs`](../../../../control/crates/layerfs-store/src/backup/bucket/secret.rs) |
| Each request is attempted once; an unknown outcome is reported, never resent. | [`error.rs`](../../../../control/crates/layerfs-store/src/backup/bucket/error.rs) |
| A create overwrites only the copy this home last moved through the link, the copy an earlier create of this Store began to send to that file (`sending`), or nothing; a copy another home wrote is never overwritten. Not compare-and-swap: a write between the check and the upload is not detected. | `check` in [`create.rs`](../../../../control/crates/layerfs-store/src/backup/jobs/create.rs) |
| One create of a Store at a time per home (`backup.lock`). | `Creating` in [`create.rs`](../../../../control/crates/layerfs-store/src/backup/jobs/create.rs) |
| Restored bytes pass every sha256 check and open as a Normal Store with the right binding before they are installed. | `fetch` in [`restore.rs` (bucket)](../../../../control/crates/layerfs-store/src/backup/copy/load.rs) |
| A restore replaces only an idle Store on the machine whose calls run in this process unchanged, in history and in the paths its projects hide, since its last transfer through that bucket; a new Store never replaces one that appeared meanwhile. | `replaceable` in [`restore.rs`](../../../../control/crates/layerfs-store/src/backup/jobs/restore.rs) |
| Disconnect deletes no object; the only deletes are stale pieces beyond a new upload's count. | [`connect.rs`](../../../../control/crates/layerfs-store/src/backup/bucket/connect.rs), [`pieces.rs`](../../../../control/crates/layerfs-store/src/backup/bucket/pieces.rs) |

## Limits and failures

Bucket errors map to call refusals: `Uncertain` is `Unknown`, `Invalid` is
`InvalidInput`, every other driver error is `Failed` with its text
(`remote_error` in [`record.rs`](../../../../control/crates/layerfs-store/src/backup/bucket/record.rs)).
A transfer worker panic caught by `Shown::transfer` is mapped to `RemoteError::Uncertain` if `backup.create` already recorded `sending` and `Failed` otherwise (and `Failed` in `backup.restore`). `backup.create` therefore always runs `ended::create_failed`: a certain failure records `attempt` on the link (and a `backup_staged` leftover when staged copies may remain), while an `Unknown` outcome only leaves `op` marked uncertain, for `settle` to turn into `last_op` (recording `attempt` and any `backup_staged`) on the next call that takes the Store's record for an operation, such as the next `backup create`, a lease-taking call or `store move`. `backup.restore` runs `ended::failed` once it has recorded an `op` (a new Store records one only at `install`); `restore::settle` decides an `Unknown` one by comparing `store.sqlite`'s `(dev, ino)` with `op.args.staged`: before the install it writes `attempt` and records `restore_staging`, while after it rebuilds the project records and writes the link from `op.args` (keeping any previous link on legacy records without transfer metadata).

| Limit or failure | Value or error | Source |
| --- | --- | --- |
| Bucket file name | 1 to 128 of `[A-Za-z0-9._-]`, not starting with `.`; else `InvalidInput` | `store_object` in [`registry.rs`](../../../../control/crates/layerfs-store/src/backup/bucket/registry.rs) |
| No such bucket or Store | `NotFound` | [`record.rs`](../../../../control/crates/layerfs-store/src/backup/bucket/record.rs) |
| Connect a name already connected | `Exists` | [`connect.rs`](../../../../control/crates/layerfs-store/src/backup/bucket/connect.rs) |
| PostgreSQL Store | `InvalidInput` ("back it up with PostgreSQL's tools") | [`create.rs`](../../../../control/crates/layerfs-store/src/backup/jobs/create.rs), [`restore.rs`](../../../../control/crates/layerfs-store/src/backup/jobs/restore.rs) |
| Store record holds a live operation | `Busy` (dead Store ops settle into `last_op` without blocking) | [`intent.rs`](../../../../control/crates/layerfs-home/src/record/intent.rs) |
| Create: another create of the Store runs | `Busy`; nothing changed | [`create.rs`](../../../../control/crates/layerfs-store/src/backup/jobs/create.rs) |
| Create: object written by another home | `Exists`; back up to another file | same, `check` |
| Create: object is not the copy this home last moved | `Conflict`; nothing uploaded | same |
| Create: snapshot fails | `Failed` "snapshot: …" | [`step_run.rs`](../../../../control/crates/layerfs-store/src/backend/sqlite/step_run.rs) |
| Create: fetched worker copy differs | `Failed` "the staged copy is not the snapshot the worker made" | [`create.rs`](../../../../control/crates/layerfs-store/src/backup/jobs/create.rs) |
| Create: a request's answer is lost | `Unknown`; the object may or may not be replaced; not resent | [`record.rs`](../../../../control/crates/layerfs-store/src/backup/bucket/record.rs) |
| Restore over a Store not on the machine whose calls run in this process (`macos-host` on macOS and `linux-host` on Linux), on a host with no such machine, or into a non-private `store/<name>` folder | `Unsupported`; move to that machine or `chmod 700` the Store's folder (checked before staging and again under the home lock before install) | `replaceable`, `install` in [`restore.rs`](../../../../control/crates/layerfs-store/src/backup/jobs/restore.rs) |
| Restore over a changed Store | `Conflict`; back it up first or restore under a new name | same |
| Restore over an open Store (lease holder, Sandbox, `-wal`/`-shm`) | `InUse` | same; [`inventory.rs`](../../../../control/crates/layerfs-sandbox/src/status/inventory.rs) |
| Restore: any load check (missing object, no binding, sha256, open) | `Failed` naming the check, e.g. "no Store `<file>` on the remote: remote file missing"; the staging folder is removed. A stop asked meanwhile does not change it: only the stop's own refusal (a stop checkpoint or a stopped download) answers `Stopped` | [`restore.rs` (bucket)](../../../../control/crates/layerfs-store/src/backup/copy/load.rs) |
| Restore: another binding | `Failed` "… has another binding" | [`restore.rs`](../../../../control/crates/layerfs-store/src/backup/jobs/restore.rs) |
| Restore: projects unreadable or rebuilt manifest does not encode | `Failed` naming the project and field; nothing installed and no record written | [`restore.rs`](../../../../control/crates/layerfs-store/src/backup/jobs/restore.rs), [`restored.rs`](../../../../control/crates/layerfs-store/src/data/project/record/restored.rs) |
| Restore: a Store appeared, vanished or was replaced during the download | `Exists`, `NotFound`, `Conflict` | same |
| Stats per listing | 64 (`MAX_LIST_STATS`); further copies show no sha256 or heads (`unknown`) | [`list.rs`](../../../../control/crates/layerfs-store/src/backup/copy/list.rs) |
| Local space | Create: the snapshot beside the Store, plus a second copy in the caller for a worker's Store. Restore: one copy in the staging folder | [`step_run.rs`](../../../../control/crates/layerfs-store/src/backend/sqlite/step_run.rs), [`restore.rs`](../../../../control/crates/layerfs-store/src/backup/jobs/restore.rs) |
| Left by a killed call | `<store>.backup` and `store/<s>/backup.staging`: recorded as `backup_staged` in `leftovers` by `ended::settle` / `ended::create_failed` when a backup fails or is killed past `check` without unstaging, and removed lazily by the next maintenance call (`leftovers::clean`; `leftovers::unstage_backup` in `backup.create`); the entry stays until the bytes are gone. A create killed after its upload replaced the object: the link's `sending` names that copy, and the next create replaces it. `store/.restore-*/` (and any orphan hard link left before `record.write`): recorded as `restore_staging` in `leftovers` on settle and removed by `sweep` on the next `backup.restore` or maintenance call (`leftovers::clean`, `store.remove`); `sweep` logs each folder to `sweep.jsonl`, and the entry leaves the record only when no ended folder was left (F6; `store.remove` counts only the folders naming its Store, N3; one naming none counts for no Store, layerfs-project#373 review item 6). Incomplete multipart uploads: removed with the provider's tools | same, [`leftovers.rs`](../../../../control/crates/layerfs-store/src/admin/record/leftovers.rs) |
| Object, request, part and manifest limits | per provider | [Buckets](buckets.md) |

## Demonstration

| Test or example | Command | Platform | Shows |
| --- | --- | --- | --- |
| [`folder_pieces.rs`](../../../../control/crates/layerfs-store/tests/bucket/folder_pieces.rs) | `cargo +1.85.1 test --locked -p layerfs-store --test bucket folder_pieces` | any | Folder driver (whole, ranged, stat, delete); a file over `max_file` goes up as pieces with a manifest and is verified; manifest refusals; reserved metadata keys refused; a stopped upload leaves no `.uploading` or metadata and the name takes the next upload. |
| [`copies.rs`](../../../../control/crates/layerfs-store/tests/backup/copies.rs) | `cargo +1.85.1 test --locked -p layerfs-store --test backup copies` | any | One stat tells a copy's size, sha256 and heads; one listing finds every Store copy, pieced ones at whole size. |
| [`outcomes.rs`](../../../../control/crates/layerfs-store/tests/bucket/outcomes.rs), [`keep_alive.rs`](../../../../control/crates/layerfs-store/tests/bucket/keep_alive.rs) | `cargo +1.85.1 test --locked -p layerfs-store --test bucket outcomes --test bucket keep_alive` | any (local fake server) | A lost completion stays `Uncertain`; a lost part with a lost abort is `PartsLeft`; a 403 sent before the body is read is definite; a stop after a part still sends the abort and answers `Stopped`; a stop after the last body byte does not hide the upload; a closed kept connection is not reused and nothing is resent. |
| [`minio.rs`](../../../../control/crates/layerfs-store/tests/bucket/minio.rs) | `control/crates/layerfs-store/tests/minio_service.sh start NAME`, eval its exports, then `cargo +1.85.1 test --locked -p layerfs-store --test bucket minio -- --ignored` | Docker host | The S3 driver against MinIO: PUT, ranged GET, HEAD, DELETE, multipart, aborted failures. `part_sizes_and_config_refusals` runs without MinIO. |
| [`refusals.rs`](../../../../api/crates/layerfs-api/tests/backup/refusals.rs) | `cargo +1.85.1 test --locked -p layerfs-api --test backup refusals` | Linux | Restore over a Store with a running Sandbox is `InUse` before any request; a second create is `Busy`; the next restore removes a killed restore's folder. |
| [`restored_records.rs`](../../../../control/crates/layerfs-store/tests/backup/restored_records.rs) | `cargo +1.85.1 test --locked -p layerfs-store --test backup restored_records` | any | Restored project records planned and written: `discovery::project` reads `manifest` and `installed`, complete records are kept, incomplete ones completed, unencodable manifests refuse before install, projects without `main` keep listing records, absent projects are removed. |
| [`family.rs`](../../../../api/crates/layerfs-api/tests/backup/family.rs) | `cargo +1.85.1 test --locked -p layerfs-api --test backup family` with the `minio_service.sh` exports | Linux, MinIO | connect, another URL under a taken name `Exists`, create, a key rotation keeping the link, list states, restore `Conflict`, restore as a new Store, a Store behind a worker, concurrent restores, foreign copies, disconnect keeping objects. Prints NOT_RUN and passes without the exports. |
| [`backup_kill.rs`](../../../../api/crates/layerfs-cli/tests/store_process/backup_kill.rs) | `cargo +1.85.1 test --locked -p layerfs-cli --test store_process backup_kill` with the `minio_service.sh` exports | any, MinIO | The real `layerfs backup create` process is `SIGKILL`ed after its upload replaced the bucket's copy and before its link names it (the test holds the Store's lock); the next create replaces that copy and the Store reads `ready`. Prints NOT_RUN and passes without the exports. |
| [`stage_stop/backup_stages.rs`](../../../../api/crates/layerfs-cli/tests/stage_stop/backup_stages.rs) | `cargo +1.85.1 test --locked -p layerfs-cli --features store-fault --test stage_stop` (`create_` or `restore_`) with the `minio_service.sh` exports; restore as uid 0 | Linux, MinIO | The real `layerfs backup create` (a Store on this host and one on a worker) and `backup restore` (a new Store and an overwrite) parked at each stage boundary of `layerfs-store`'s `admin/stage.rs` (`store-fault` only), then `SIGKILL`ed or sent `SIGINT`; #225 I1–I5, and I7 for `SIGINT`. Prints NOT_RUN and passes without the exports, and for a restore without uid 0. |
| [`rotate.rs`](../../../../api/crates/layerfs-api/tests/backup/rotate.rs) | `cargo +1.85.1 test --locked -p layerfs-api --test backup rotate` | any (local fake S3 endpoint) | A key rotation at the same URL keeps the Store's link and the record's other fields and leaves only the new key in the home; a refused or unanswered proof changes nothing; another URL under a taken name is `Exists` with the disconnect fix, before any request; the same place compares the parsed URL (r2 jurisdiction, trailing slash); the call log keeps the secret's byte count only. |
| [`progress.rs`](../../../../api/crates/layerfs-api/tests/backup/progress.rs) | `cargo +1.85.1 test --locked -p layerfs-api --test backup progress` with the exports | Linux, MinIO | Create and restore send their phases in order, ending on the bytes moved. |

## Pages

| Page | What it covers |
| --- | --- |
| [Buckets](buckets.md) | The driver contract, pieces and manifest, progress, credentials, the local folder, MinIO, R2 and S3 API drivers, and the tested providers. |

