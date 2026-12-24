# Projects

> **Status:** Current architecture guide for LayerFS 2.0.0; maintained with the source.

How a project is added to, exported from and removed from its Store on
whichever side runs that Store's calls, within
[Stores and projects](README.md).

| | |
| --- | --- |
| Source | [`src/data/project/`](../../../../control/crates/layerfs-store/src/data/project), [`data/project/with_users.rs`](../../../../control/crates/layerfs-store/src/data/project/with_users.rs) |

A project is always `<store>/<project>`. Its record is
`store/<store>/project/<project>/record.json`: name, creation time, a
PostgreSQL project's LayerStack and a sqlite project's manifest
([`project.rs`](../../../../control/crates/layerfs-store/src/data/project/record/project.rs)).
`project.list` and `get` read these records, by Store then name
([`run.rs`](../../../../control/crates/layerfs-store/src/data/project/init/run.rs)).
Canonical construction is the engine's
[Project Init](../../engine/project-init/README.md); this page is where it
runs and how the folder gets there.

## Completeness (`record.rs`)

A local sqlite project's record is usable only when its `manifest` decodes,
and `ready` only when its `installed` manifest is present and decodes
(`ProjectRecord::complete` and `ready`). `project.get`/`project.list`, the
home tree and `project doctor`'s `project.record` take that one decision: a
record that exists but cannot be used is `broken` `failed`, fixed by
`layerfs project delete <store>/<project>`, which retires it in its Store. A PostgreSQL
record (its `stack` is the identity) and a sqlite record placed on a worker
are exempt: the worker writes and reads that record on its machine.

## Leftover entries (`project delete`)

A real folder under `store/<store>/project/` with no record is not a
project: it is the leftover of an Init that stopped part-way, of a record
removed by hand, or of a delete from another home. `home doctor` reports it
as an error whose fix is `layerfs project delete <store>/<project>`;
`project init` of that name answers `NameTaken` with the same fix. When the
Store has no such project, `project delete` removes that folder alone
(`intent::remove_unrecorded_entry`): it decides under the home lock, so an
Init's claim, whose folder and record are written together under the same
lock, is never taken for one; a symlink, a file and an entry on record
(readable or not) are left alone. Its long `outcome` is `entry_removed`.

## Init (`family.rs`, `add.rs`, `postgres_init.rs`, `init.rs`)

```text
 project.init(<store>/<project>, folder, {timeout, on_progress})
   folder absolute? (InvalidInput)   Store record? (NotFound)  unblocked
   progress check
   PostgreSQL Store -----------> lease; live add in this process  install
                                  (postgres_init.rs); record      record
   sqlite, Executor::Local ----> lease; live add through the Store's
                                  writer lane (add.rs); record
   sqlite, Executor::Worker --> project record exists? (Exists)
                                walk + measure the folder here
                                room on the machine (Capacity)
                                project.stage x N  (<= 4 at once)  send
                                project.init -> worker adds
                                  <root>/incoming/init-<id>, removes it
                                record the project in the home     record
```

| Rule | Detail | Source |
| --- | --- | --- |
| Live add | Init adds a folder as a new project to an existing Store through its writer; it does not seal | [`run.rs`](../../../../control/crates/layerfs-store/src/data/project/init/run.rs), [`sqlite.rs`](../../../../control/crates/layerfs-store/src/data/project/init/sqlite.rs) |
| Where | where the Store's calls run: this process for PostgreSQL and a `Local` sqlite machine, else the machine's worker; the folder is always on the caller's host, and a worker Init returns `manifest` and `installed` so the caller's project record is complete; a pair that is not a complete Normal one is left out and logged in `log/repair.jsonl`, for a move or Sandbox create to complete | same |
| Time limit | default 1 hour (`timeout` in ms) | same, `INIT_TIMEOUT_MS` |
| Progress | `{phase, done, total}`: `check`, `send` (bytes, worker route only), `install`, `record` | same |
| Lease | this process holds the Store's lease for the whole Init, on every route | same |
| Lost answer | `Unknown`; the home gains no record (`project list` does not show it; the Store may hold it) | same |
| Stop on the worker route | read after the send and again before the Init request is sent: `Stopped { phase: send \| install, committed: false }`, the sent copy is discarded (recorded `init_staged` if the discard is not certain) and the home entry goes. A copy neither discarded nor recorded (or an entry that cannot be removed) still answers `Stopped`, with that failure beside it (`; settling its entry failed too: …`, `detail.settle { code, message }`), and keeps the entry, its `op` uncertain and no longer this process's, for another process's call to settle (`stopped_with`, the mark by `settle_init`; when even the mark cannot be written, the `op` stays this process's until it ends; layerfs-project#373 B7, review 1). An Init already sent is never cancelled: it runs to its answer | [`run.rs`](../../../../control/crates/layerfs-store/src/data/project/init/run.rs) |
| PostgreSQL | the schema's URL is the call's and never stored | [`postgresql.rs`](../../../../control/crates/layerfs-store/src/data/project/init/postgresql.rs) |

A dead Init `op` is settled by the next write or maintenance call through
the settle core ([`record/settle.rs`](../../../../control/crates/layerfs-store/src/data/project/record/settle.rs)
`settle_project`): the Store's list is read once with no lock held (forking
`main` if it is missing, and discarding the Init's staged copy once the
Store holds the project: forward work the decision does before any lock,
safe to repeat; it writes no record), and the entry is completed or removed under the
home's lock only if it did not change meanwhile, else `Conflict`. A worker
Init whose host caller died but which still reads its copy holds it: the
worker's `project.settle` answers `held`, and the settle refuses `Busy` and
keeps the `op` and the copy. The copy of an Init that did not reach the Store
is recorded `init_staged` before its entry goes; when that record cannot be
written the entry stays (its `op` uncertain) and the call answers the
failure. `project delete` answers `entry_removed` only when it removed an
entry; a staged copy it cleaned alone leaves its refusal.

## Folder copy to a worker (`send.rs`, `parts.rs`, `tree.rs`, `staged.rs`)

```text
 one project.stage part = run of records (big-endian; paths are bytes)
   D path                          a directory (kept if already made)
   W path offset:u64 bytes         a file piece at its offset
   L path target                   a symbolic link
   M path mode:u32 secs:i64 ns:u32 permission bits and mtime, after
                                   content; "" is the folder itself
 D/W/L parts: up to 4 at once, each on its own connection and thread,
              applied in any order
 M parts:     their own parts, each sent after every earlier part answered
```

| Rule | Source |
| --- | --- |
| The walk refuses before anything is sent what Init would refuse: an entry that is not a file, directory or link; a name or target LayerFS cannot hold; set-user-ID, set-group-ID or sticky bits; a file that changes while read | [`send.rs`](../../../../control/crates/layerfs-store/src/data/project/init/send.rs) |
| Room: the machine needs the copy's bytes plus `max(1 GiB, total/10)` free, else `Capacity` naming both | same, `room` |
| A request holds at most 8 MiB of records | same, `CHUNK` |
| One attempt per part; after the first failure no new part is sent, parts in flight are waited for, and that failure is the copy's. A certain failure discards the copy with one more request; a lost part answer leaves the copy and names it | [`parts.rs`](../../../../control/crates/layerfs-store/src/data/project/init/parts.rs) |
| A copy that may remain (a lost part answer during `send`, an `Unavailable` worker after staging, or a lost answer of the Init itself) is named in the home's `log/uncertain.jsonl`: `{ at, call: "project.init", store, project, machine, copy, phase: "send" \| "install", deadline, message }`, `deadline` being when the lost request went out plus the Init's `timeoutMs`. A `send` `Unknown` (or `install` `Unavailable` with a staged copy) records an `init_staged` entry in Store `leftovers` before dropping the home entry, cleaned by `project delete`, `store compact`, `store move` or `store remove`. While an uncertain or dead-owner `project.init` entry remains, write and maintenance calls forward-settle it against Store truth (deleting the home entry if no stack exists, forward-forking `main` from `head_layer` if missing and completing the record, or stripping dead `op`), while read calls (`project.get`/`list`/`export`, `store.get`/`list`, doctors) leave it untouched ([`settle.rs`](../../../../control/crates/layerfs-store/src/data/project/record/settle.rs), [Leftovers](../doctor/checks.md#leftovers)) | [`send.rs`](../../../../control/crates/layerfs-store/src/data/project/init/send.rs) `log_left`, [`parts.rs`](../../../../control/crates/layerfs-store/src/data/project/init/parts.rs), [`run.rs`](../../../../control/crates/layerfs-store/src/data/project/init/run.rs), [`settle.rs`](../../../../control/crates/layerfs-store/src/data/project/record/settle.rs) |
| The worker writes into `<root>/incoming/init-<id>`, takes no lease and opens no Store; paths stay inside the staging folder and go through no link; the folder is removed on every outcome it knows | [`staged.rs`](../../../../control/crates/layerfs-store/src/data/project/init/staged.rs) |
| Carried: kind, permission bits, mtime, link target, file bytes. Not carried: owners, access times, extended attributes, hard links. A file's copy has as its access time a hash of what git compares of the source's file with its index ([project init](../../engine/project-init/README.md)) | [`tree.rs`](../../../../control/crates/layerfs-store/src/data/project/init/tree.rs) |

Each worker frame (`project.stage`, `project.init`, `project.export`,
`project.delete`, `project.delete.admit`, `project.delete.entry`,
`project.delete.release`) is
decoded once into its typed request; the worker sets the home to its own
root
([`frame.rs`](../../../../control/crates/layerfs-store/src/data/project/frame.rs)).

## Export (`export/`)

`project.export(project, destination, {branch, at, path, build_against})` writes a project's
committed Branch snapshot (default `main`), or with `path` one folder, file
or symlink of it, to a local folder (or, for a file or symlink, a local
entry) on the caller's host, on all three routes: host-machine SQLite and PostgreSQL in this
process, SQLite behind a worker
([`export/run.rs`](../../../../control/crates/layerfs-store/src/data/project/export/run.rs)).

```text
 check destination (before any Store or staging)
 resolve, lease::claim
 pin selected snapshot and optional comparison
   -> depth-first walk on a thread of its own: a directory page's folders,
      then its files and links as jobs        (here, or worker op project.export
     -> up to 4 readers on threads of their own,   streaming parts as events)
          each through a Store session of its own:
          whole-file roots and link targets in batches, larger files streamed
     -> bounded queues of jobs and of record parts
   -> the calling thread hands the parts to one writer, in order
 one writer applies records strictly into <parent>/.layerfs-export-<id>
 rename staging -> destination           progress prepare/export/finalize
```

| Rule | Value | Source |
| --- | --- | --- |
| Destination | absolute; no `.` or `..` components; absent with a real parent directory, or an existing empty real directory | [`export/destination.rs`](../../../../control/crates/layerfs-store/src/data/project/export/destination.rs) |
| Destination refusals | `InvalidInput`, `Exists`, `NotEmpty`, `NotFound` (parent), `NotDirectory` | same |
| Staging | hidden sibling `.layerfs-export-<id>`, tracked with `flock`, owner identity and `(dev, ino)` under `store/<store>/export-staging/<id>.json` (its file created and locked under the folder's own lock, which a sweep takes before touching a `.tmp-<id>`; the folder is never removed while exports may use it); removed on drop (including 0555 folders) unless committed by the one rename, or swept on the next `project.export` or Store maintenance call when killed | same |
| Strict apply | a folder or file already there is `Conflict` (including `A` and `a` on a case-insensitive host), never merged; every folder on a record's way must already be a real directory | [`staged.rs`](../../../../control/crates/layerfs-store/src/data/project/init/staged.rs) `write_exported` |
| Walk | depth-first through `Cached` + `Memo`; one `lengths` demand per directory page names its regular files. The whole files and links of a page are one job, each file at or above the Store's whole-file threshold (128 KiB by default) a job of its own | [`export/walk.rs`](../../../../control/crates/layerfs-store/src/data/project/export/walk.rs) |
| Readers | at most 4 per export (bounded store-wide by `CALL_READERS` = 32), each on a thread of its own through a call's reader session (a `CallReader`), closed when the export ends, stops or fails. A reader takes up to 4 consecutive jobs and reads link targets 64 a demand and the whole files' roots 64 (4 MiB of roots) a demand; a larger file is streamed in ~1 MiB demands. Readers start as the queued work passes 64 whole files for each one started, or the job queue is full, never more than jobs waiting: one file or symlink, and a tree that never queues that much, open none. The walk reads a job itself when the queue is full | [`export/pipeline.rs`](../../../../control/crates/layerfs-store/src/data/project/export/pipeline.rs), [`export/read.rs`](../../../../control/crates/layerfs-store/src/data/project/export/read.rs), [`readers.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/bind/readers.rs) |
| Order | the parts come from several threads; the calling thread hands them to the writer in the strict writer's order: every folder before what is below it, and a folder's own metadata once its jobs are done and every folder below it had its own | [`export/pipeline.rs`](../../../../control/crates/layerfs-store/src/data/project/export/pipeline.rs) |
| Build times | compare files by path and bytes against the supplied immutable snapshot, each on the reader that writes the file. Only emitted regular-file and symlink mtime records change: equal entries keep the comparison time, while additions and changes use the caller's clock. | [`export/read.rs`](../../../../control/crates/layerfs-store/src/data/project/export/read.rs) |
| Bounds | part at most 2 MiB (allocated lazily so small folder pages hold no 2 MiB buffer); file piece at most 256 KiB; directory entries read 64 at a time; 16 jobs queued at most, and 8 parts (16 MiB by capacity) besides the one each of the five producing threads holds. A reader holds at most 64 link targets or 4 MiB of roots, one part and one ~1 MiB stream wave besides its call caches (3 MiB of kept reads and the decode arena), the walk the same when it reads a job itself | [`export/records.rs`](../../../../control/crates/layerfs-store/src/data/project/export/records.rs), [`export/pipeline.rs`](../../../../control/crates/layerfs-store/src/data/project/export/pipeline.rs), [`export/walk.rs`](../../../../control/crates/layerfs-store/src/data/project/export/walk.rs) |
| Failure and stop | the first failure of the walk or of a reader, the writer's own failure, or a stop between two parts ends the other threads at their next check; the refusal is that first one and staging goes, so nothing of the destination is left | [`export/pipeline.rs`](../../../../control/crates/layerfs-store/src/data/project/export/pipeline.rs) |
| Progress | `prepare`, `export`, `finalize`, at most every 200 ms | [`export/writer.rs`](../../../../control/crates/layerfs-store/src/data/project/export/writer.rs) |

## Delete (`delete/`)

`project.delete(project)` retires project `project` in its Store, here or in
the Store's worker, and removes only the caller's home entry; other projects
stay. The Stack's marker (`mark_stack_deleted`) is the commit point, so a
lost reply is finished by a same-home retry of the durable intent, whose
Store side classifies the marker as `Marked`, `Retired` or `Absent`. It is
refused `Busy` while a Sandbox of the project is recorded
(`layerfs-sandbox` passes that check in, through `StoreUsers`), and `MountsActive`/`Busy`/
`Unresolved` while a live mount or operation holds the project scope
([`run.rs`](../../../../control/crates/layerfs-store/src/data/project/init/run.rs),
[`run.rs`](../../../../control/crates/layerfs-store/src/data/project/delete/run.rs),
[`data/project/with_users.rs`](../../../../control/crates/layerfs-store/src/data/project/with_users.rs)).

A record the Store does not list is cleared by the same call: when the
Store answers `NoSuchProject` and its own list, read once more, does not
hold the record's stack id (or its name, for a record without one), the
home entry is removed and the call answers as a delete; a list that cannot
be read leaves the entry and the refusal. An Init through a machine's
worker whose outcome is not known leaves a record with no stack id: the
delete reads the Store's list once in that worker, retires the Stack it
names there, then removes the entry; a project the list does not hold only
loses its entry, and a lost answer is `Unknown` with the entry kept
([`delete/remote.rs`](../../../../control/crates/layerfs-store/src/data/project/delete/remote.rs)
`listed_on_worker`).

## Discovery (`discovery.rs`)

The side that runs a Sandbox call keeps a project's private discovery
records under the Sandbox's folder: the home a call names, the project's
folder and record, and the record file format. Calls on one folder take
turns on `serve.lock` (this process first, then the file lock), held
across a Sandbox start, a mount or a close; past 60 s the call is `Busy`,
not retried
([`discovery.rs`](../../../../control/crates/layerfs-store/src/data/project/record/discovery.rs)).

## Related

- [Stores and projects](README.md): records, routes and leases.
- [Project Init](../../engine/project-init/README.md): what the live add constructs.
- [Machines: workers and reach](../machines/workers-and-reach.md): the `project.*` worker operations.
- [API: project](../../api/sdk/project.md).
