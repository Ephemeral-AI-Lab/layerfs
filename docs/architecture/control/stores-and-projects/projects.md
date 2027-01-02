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
`project.list` and `get` read live names and identities from the Store,
including those missing from the home index. Only a matching record supplies
the creation time and manifests. Missing local SQLite manifests leave a
discoverable project `broken` `unresolved` without destructive advice.
Neither call rewrites a missing index. If a Store is blocked, its known
entries still show the blocker. Without either a local record or a readable
listing, `get` retains the public `NotFound` result. That result alone is
insufficient evidence for deletion.
Canonical construction is the engine's
[Project Init](../../engine/project-init/README.md); this page is where it
runs and how the folder gets there.

## Completeness and recovery

A local sqlite project's record is usable only when its `manifest` decodes,
and `ready` only when its `installed` manifest is present and decodes
(`ProjectRecord::complete` and `ready`). A failed manifest check names
the field and the error. It cannot establish that the project is gone.
`project.get` and `project.list` report an unusable local manifest as
`broken` with reason `failed` and no delete suggestion. `project doctor`
reports the same problem under `project.manifest`. The first mount
can rebuild an incomplete record from the local Store. If repair cannot
match the recorded Stack, the original manifest error carries no delete
suggestion either. Init recovery and first-mount repair read the named
`main` snapshot directly from a read-only SQLite handle. They verify the
Store binding and the recorded Stack, then recheck the home entry under
the home lock, including owner liveness, before replacing it. Only a whole-Store rebuild needs the
catalog of all projects.

[Project matching](../../../../control/crates/layerfs-store/src/data/project/status/live.rs)
uses the recorded Stack ID when available, otherwise the name. While an
operation is pending, a different Stack cannot supply the record's Commit
or size. A fresh local delete requires a matching recorded identity.

[Project state](../../../../control/crates/layerfs-store/src/data/project/status/state.rs)
gives a running or unresolved operation precedence over the Store's
block. An interrupted Init never suggests deletion. Its recorded phase
can be stale by the time the Store answers, and a worker can publish
after the caller exits. A later write can settle the Init against the
Store. A pending delete keeps its own recovery command.

A PostgreSQL record (its `stack` is the identity) and a sqlite record
placed on a worker are exempt from the local manifest check. The worker
writes and reads its record on its machine.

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
| Lost answer | `Unknown`; a later listing can find the committed project even without a home record | same |
| Stop on the worker route | read after the send and again before the Init request is sent: `Stopped { phase: send \| install, committed: false }`, the sent copy is discarded (recorded `init_staged` if the discard is not certain) and the home entry goes. A copy neither discarded nor recorded (or an entry that cannot be removed) still answers `Stopped`, with that failure beside it (`; settling its entry failed too: …`, `detail.settle { code, message }`), and keeps the entry, its Init owner released (`owner: null`), for another process's call to settle (`stopped_with`, the mark by `settle_init`; when even the mark cannot be written, the `op` stays this process's until it ends; layerfs-project#373 B7, review 1). An Init already sent is never cancelled: it runs to its answer | [`run.rs`](../../../../control/crates/layerfs-store/src/data/project/init/run.rs) |
| PostgreSQL | the schema's URL is the call's and never stored | [`postgresql.rs`](../../../../control/crates/layerfs-store/src/data/project/init/postgresql.rs) |

New Init records omit the uncertainty flag. A live owner holds the claim.
A released owner or a dead process leaves an unresolved Init until recovery
checks the Store. Readers still accept an explicit flag from older records.

A repeated Init from the same folder reads one named snapshot of `main`.
It answers `unchanged` only for the Stack in the caller's record. A stale
record or missing Branch cannot authorize a fork or adopt a new Stack.
The worker handles this check in the read-only mode of `project.settle`,
leaving its discovery record alone.

A dead Init at `check` or `send` cannot have published a Stack. Recovery
retires the claim locally and retains the address of any staged copy for
cleanup. An unexpected Stack pin or unknown phase prevents that removal.
For install, record and legacy incomplete entries, the next write or
maintenance call uses the Store lookup and comparison in
[`settle_project`](../../../../control/crates/layerfs-store/src/data/project/record/settle.rs).
All routes pin the proposed Stack in the install claim before dispatch.
A worker accepts an optional `stack_id`. With an older caller it generates
its own identity. An older worker may ignore the pin, so its direct successful
reply determines the published identity. A lost reply cannot authorize
adopting a different Stack. The final home write publishes the project and
clears the claim. Failure of that write returns `Unknown`.

Recovery retires a reservation only when the Store confirms there is no
Stack by that name. A different Stack or missing `main` refuses repair.
The worker must also confirm the staging copy is gone and echo the pin on
absence. Older workers can report absence on mismatch, so their unqualified
absence keeps the reservation. A fresh worker delete through an interrupted
Init checks the published name against the reservation before marking it.

The home lock covers the claim and index writes. It is released while
walking, sending and importing the folder. Independent worker sends can
overlap, and unrelated project writes can finish during either send. The
engine prepares objects before publishing the Stack and main together.
The caller returns the fields from its own successful index write. A later
change to the entry cannot alter that reply.

Recovery holds a lease on the current Store through the home index update.
A changed binding or a damaged Stack pin leaves the original claim intact.
Only an unpinned legacy claim with the explicit `uncertain` flag can
authorize recovery by name. Rebuilding discovery manifests applies the
same check before copying the interrupted Init's folder.

Each Init requires a fresh directory. The caller compares the full install
record under the home lock before publishing, including when two callers
share a PID. Delete keeps an interrupted Init in its claim until admission.
A refusal without a delete receipt restores the Init and its copy address.

Only a torn Init without a recorded Stack can complete
a legacy publication missing `main`. The fork uses the Stack ID and the
result must still name that Stack. An incomplete SQLite record without an
operation can recover manifests only for its own Stack with a published
`main`. The caller completes or removes the entry under the home lock only
if the record is unchanged, otherwise it returns `Conflict`. A worker
Init whose host caller died but which still reads its copy holds it: the
worker's `project.settle` answers `held`, and the settle refuses `Busy` and
keeps the `op` and the copy. The copy of an Init that did not reach the Store
is recorded `init_staged` before its entry goes; when that record cannot be
written the entry stays with its Init owner released and the call answers the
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
| New copies use the 16 hex digits of the Init operation ID. Recovery always uses the recorded copy ID because older copies have independent IDs. The worker writes into `<root>/incoming/init-<id>`, takes no lease and opens no Store; paths stay inside the staging folder and go through no link; the folder is removed on every outcome it knows | [`staged.rs`](../../../../control/crates/layerfs-store/src/data/project/init/staged.rs) |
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
   -> depth-first walk, a window of entries at a time -> tree records
     (here, or worker op project.export streaming parts as events)
 one writer applies records strictly into <parent>/.layerfs-export-<id>
 rename staging -> destination           progress prepare/export/finalize
```

| Rule | Value | Source |
| --- | --- | --- |
| Destination | absolute; no `.` or `..` components; absent with a real parent directory, or an existing empty real directory | [`export/destination.rs`](../../../../control/crates/layerfs-store/src/data/project/export/destination.rs) |
| Destination refusals | `InvalidInput`, `Exists`, `NotEmpty`, `NotFound` (parent), `NotDirectory` | same |
| Staging | hidden sibling `.layerfs-export-<id>`, tracked with `flock`, owner identity and `(dev, ino)` under `store/<store>/export-staging/<id>.json` (its file created and locked under the folder's own lock, which a sweep takes before touching a `.tmp-<id>`; the folder is never removed while exports may use it); removed on drop (including 0555 folders) unless committed by the one rename, or swept on the next `project.export` or Store maintenance call when the export was killed or could not remove it. A removal has a few folders open at once, however deep the copy is, and goes through no link. It lists the staging folder without an extra slash so a path at the system limit can still be removed | same, [`staged.rs`](../../../../control/crates/layerfs-store/src/data/project/init/staged.rs) `remove` |
| Strict apply | a folder or file already there is `Conflict` (including `A` and `a` on a case-insensitive host), never merged; every folder on a record's way must already be a real directory. A folder is opened from the one above it and through no link; the last 8 on the way to the current one stay open and are not checked again. A path that is too long for the system below the staging folder, or below the destination when its name is longer, is `Failed` and names it | [`staged.rs`](../../../../control/crates/layerfs-store/src/data/project/init/staged.rs) `Writer` |
| Walk | The shared depth-first walk of a search, in name order. Open folders wait on a stack for their own metadata, written after their last entry. Visibility checks use the full path and records use the suffix below the selected folder. | [`export/walk.rs`](../../../../control/crates/layerfs-store/src/data/project/export/walk.rs) |
| Read together | On PostgreSQL, where a demand takes a round trip, a window is up to 1,024 entries. One lookup answers the lengths of its files and symlink targets; they are then read and held a run at a time, at most 4 MiB. A file in chunks still reads its chunks as it is written. On SQLite a window is 64 entries and each file is read as it is written. A damaged or missing file or folder page refuses where the walk comes to it, after a stop asked for before it; a damaged page of inode records where the walk reads it, up to 256 names of a folder early. What failed is not read again. A lost connection can show up to one run earlier than the file it was needed for. One reader, no other thread or connection. | [`export/walk.rs`](../../../../control/crates/layerfs-store/src/data/project/export/walk.rs) |
| Build times | compare files by path and bytes against the supplied immutable snapshot, found a window at a time. Equal directory roots reuse the inode numbers in the window. Each snapshot supplies its own inode values. Only emitted regular-file and symlink mtime records change: equal entries keep the comparison time, while additions and changes use the caller's clock. | [`export/walk.rs`](../../../../control/crates/layerfs-store/src/data/project/export/walk.rs) |
| Bounds | part at most 2 MiB; file piece at most 256 KiB; one window of paths and one run of file bytes at a time. For a single file the stream consumes the authenticated file root already opened for the progress total. | [`export/walk.rs`](../../../../control/crates/layerfs-store/src/data/project/export/walk.rs) |
| Progress | `prepare`, `export`, `finalize`, at most every 200 ms | [`export/writer.rs`](../../../../control/crates/layerfs-store/src/data/project/export/writer.rs) |

## Delete (`delete/`)

`project.delete(project)` retires project `project` in its Store, here or in
the Store's worker, and removes only the caller's home entry; other projects
stay. An older caller may omit its name hint. The worker still requires a
matching Stack ID in the index. A legacy entry named like the Store with
no identity could belong to a new project. The worker leaves it in place,
along with malformed or contradictory identity fields
([delete/worker.rs](../../../../control/crates/layerfs-store/src/data/project/delete/worker.rs)).
The Stack's marker (`mark_stack_deleted`) is the commit point, so a
lost reply is finished by a same-home retry of the durable intent, whose
Store side classifies the marker as `Marked`, `Retired` or `Absent`. It is
refused `Busy` while a Sandbox of the project is recorded
(`layerfs-sandbox` passes that check in, through `StoreUsers`), and `MountsActive`/`Busy`/
`Unresolved` while a live mount or operation holds the project scope
([`run.rs`](../../../../control/crates/layerfs-store/src/data/project/init/run.rs),
[`run.rs`](../../../../control/crates/layerfs-store/src/data/project/delete/run.rs),
[`data/project/with_users.rs`](../../../../control/crates/layerfs-store/src/data/project/with_users.rs)).

The live delete claim omits empty arguments and the default false
`uncertain` flag. Older home readers already supply both defaults. The
owner still blocks a second caller. A lost answer explicitly sets
`uncertain` and releases the owner. A saved Init remains in the arguments
so a failed delete can restore its claim and staging address.

The worker checks the requested name against the live Stack ID before
admission. It returns the checked name with `Admitted`. With an older
worker that omits this field, the caller checks the ID against that
worker's listing before sending a marker. The Store checks the name again
in the marker transaction, using the Stack row it already reads. A legacy
request with no name can still operate by ID. Worker cleanup and repair
take the project discovery guard before the home lock. Repair verifies
the live Stack after taking its turn. Cleanup leaves claimed entries alone.
If cleanup fails after the marker commits, a caller advertising
`can_defer_cleanup` receives `cleanup_pending`, releases the admission and
retains a `marked` receipt. Its next delete finishes cleanup only. If the
caller cannot take its own home lock after confirmation, it reports the
committed deletion with `home_entry_kept` and preserves the original
receipt and admission identity for an explicit retry. Older
callers receive `Unknown` with explicit notice of the committed marker
and keep their pending receipt. Older callers read only `kind` and `stack_id` from
`Admitted`, so the name is additive. An older worker retains its own
legacy index cleanup behavior until upgraded.

For a newly minted operation ID the caller attempts one release even after
a lost admission reply. A retry with a saved ID releases only after successful
admission. Otherwise it keeps the receipt and leaves any earlier holder alone.
Current callers send `fenced` on admission and echo the returned `generation`
on the marker and release. A missing answer allows only legacy generation-zero
cleanup. The receipt recovers a newer registration on explicit retry. Each registration renews that value, even for the same saved
ID. The marker transaction checks both values before it writes. Older callers
use generation zero. Upgrade both ends before relying on retry fencing.
A missing or mismatched `Released` acknowledgement leaves the operation ID
in the pending receipt for explicit retry. The marker transaction settles
dead conflicting owners and commits the marker together. The caller's own
admission spans worker calls, so it must still be recoverable until release.
If ending a claim fails, the caller records that exact operation as ended
in its process. Another process still needs proof that the owner is gone.
Get and list compare the recorded Stack with the live listing once per
entry. A dead, certain delete on a different Stack cannot mask the current
head or supply the replacement's creation time.

A delete retry without a home entry pins its exact receipt under the home lock.
A changed receipt or recreated entry refuses admission. Entry cleanup rechecks
the receipt and unlinks it under the same lock as the home entry.
A fresh delete with a live name but no home record or only a name in the
record refuses `Unresolved`. Even a dead Init requires a recorded
Stack identity or a matching delete receipt before retiring a live Stack.
So does a local listing whose Stack conflicts with the record. The caller
cannot infer the intended identity from the current name alone. The caller keeps the
`pending` receipt through marker publication and admission release, then
unlinks it directly after successful entry cleanup. If the caller dies
before unlink, the next explicit delete checks the same Stack and reuses
the saved admission identity. A retry reuses its durable receipt without
rewriting it. Only a missing legacy operation ID needs a write. An invalid
ID refuses recovery and leaves the receipt untouched. Without an entry,
a nonblocking lock on the receipt prevents two retries from releasing
each other's admission. A second caller in the same process
must respect a live claim. Successful unlink ends the claim. The caller
does not open the name again because a different Init can already own it.
After an error, even after partial entry removal, ending the claim, marking
it uncertain and clearing an unlisted entry all require the exact delete
operation ID under the home lock. A shared process ID cannot authorize them.
Only deferred or failed entry removal writes
`marked` so the next call can finish cleanup without another admission. A legacy `done` receipt finishes local cleanup without another
Store call. Repeating a completed delete with no entry or live name answers
`NotFound`. Without a matching index, reimporting a live name answers
`Exists`. A retry with a matching record and the same folder can return
the existing commit unchanged.

A record the Store does not list is cleared by the same call: when the
Store answers `NoSuchProject` and its own list, read once more, does not
hold the record's stack id (or its name, for a record without one), the
home entry is removed and the call answers as a delete; a list that cannot
be read leaves the entry and the refusal. After an interrupted worker Init, delete checks
the worker's listing. On absence it first asks the worker to discard the
staged copy. A held copy returns `Busy`. After discard it checks again for
a concurrent publication. A stale receipt cannot clear an interrupted Init
on a mismatched live name. A live name must match the pinned Stack. A legacy Init without an ID needs a matching receipt to delete a
live project. A mismatch is `Unresolved`. A lost listing reply is
`Unknown` and keeps the entry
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
