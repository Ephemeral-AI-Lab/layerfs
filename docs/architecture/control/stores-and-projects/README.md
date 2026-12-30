# Stores and projects

> **Status:** Current architecture guide for LayerFS 2.0.0; maintained with the source.

`layerfs-store` keeps each Store's and project's record in the home,
decides from those records where every Store call runs, holds the Stores
this process has open, and moves or removes a sqlite Store's file.

| | |
| --- | --- |
| Layer | [Control](../README.md) |
| Crates | `layerfs-store` (everything but `backup/`); [`with_users.rs`](../../../../control/crates/layerfs-store/src/admin/with_users.rs) and [`with_users.rs`](../../../../control/crates/layerfs-store/src/data/project/with_users.rs) run the calls whose checks read Sandbox records, through `StoreUsers` (implemented in `layerfs-sandbox` `users.rs`) |
| Source | [`layerfs-store/src`](../../../../control/crates/layerfs-store/src) |
| Uses | [Home](../home/README.md), [Machines: workers](../machines/workers-and-reach.md), [Store calls](../../engine/store-calls/README.md), [Store](../../engine/store/README.md), [Project Init](../../engine/project-init/README.md) |
| Used by | [Sandboxes](../sandboxes/README.md), [Backups](../backups/README.md), [Doctor](../doctor/README.md), [API: store](../../api/sdk/store.md), [branch](../../api/sdk/branch.md), [commit](../../api/sdk/commit.md), [file](../../api/sdk/file.md), [project](../../api/sdk/project.md) |
| Flows | [Call](../../flows/call.md), [Init](../../flows/init.md), [Commit](../../flows/commit.md) |

Release builds compile `layerfs-store` as one code generation unit to
reduce the executable pages touched during maintenance. The SQLite
page cache, transfer buffers and on-disk format are unchanged.

## Native Windows project bootstrap

The native SQLite backend does not implement Store moves. The
[staged piece close](../../../../control/crates/layerfs-store/src/admin/stage.rs)
and its fault injection compile only on Unix, where the
[transfer step](../../../../control/crates/layerfs-store/src/backend/sqlite/step_run.rs)
uses them. The operation stage hooks, machine admission for these
transfers, and saved PostgreSQL login rollback compile with their Unix
callers. Windows keeps the shared Store record lock wait setting and the
record readers. The shared [intent code](../../../../control/crates/layerfs-store/src/admin/record/intent.rs)
checks the complete previously held operation under the record lock
when advancing a move or restore. Compiling that check on Windows
does not enable either operation. The helper for editing backup links and leftover
records by taking an owned field remains Unix-only.

The experimental [Windows SQLite backend](../../../../control/crates/layerfs-store/src/backend/sqlite/windows.rs)
creates a new directory below the private home's `store` folder. It records
`kind=sqlite`, `profile=normal`, `machine=native`, `route=windows-nfs` and
fresh catalog authority. The route marker is mandatory. A WSL worker
record cannot be adopted by this opener. A failed create never adopts or
deletes a pre-existing Store directory. Preserve partial results.

[Project Init](../../engine/project-init/README.md#native-windows-import)
accepts a stable directory on the same local NTFS disk, including its
regular files, ignored files and empty directories. It persists the
installed manifest, original folder, creation time and genesis Layer in
the project's home record. The home lock covers recording, with publication
handled by the shared engine. Unconfirmed recording after publication
returns `Unresolved` with the known Commit. Reopening checks private
records under pinned parents, compares the locator and authority, and
resolves the named main Branch and genesis in the live catalog.

On a new Init, the [Windows controller](../../../../control/crates/layerfs-store/src/backend/sqlite/windows_project.rs)
pins the source path before resolving it and keeps those handles through
recording. The controller root and the source must be disjoint. This
protects both Home and the private session records beside it. An
existing verified project with the original folder string can still
reopen without importing the source again.

Both records require the current format. An active operation or recorded
leftovers block admission. A Store records its creation SQLite version,
which can differ from a later project add. For that local add the two
manifest versions must agree with each other and its stack must match
both the home lookup field and the catalog. A mismatch stops the open
before any new service, fork or self-repair. A repeat
Init with the identical folder spelling reports `unchanged` only after
these checks. It never reimports a changed tree.

[Branch fork](../../../../control/crates/layerfs-store/src/backend/sqlite/windows_fork.rs)
uses the standard in-process Store method, including its Branch and Commit
reference checks. It creates no overlay. No worker, implicit migration,
new persistence profile or platform registration is involved. See the
[Windows commands](../../api/sdk/windows-nfs.md#prepare-a-new-local-store).

The foreground launcher pins both private records and the NTFS Store
file through its session. On abnormal exit [mount custody](../../../../control/crates/layerfs-store/src/backend/sqlite/windows_loss.rs)
checks the original child, authenticated instance, Store binding, project
stack, named Branch and Workspace before asking the [SQLite lane](../../engine/store/sqlite.md#lost-windows-mount-registrations)
to settle the one matching registration. It leaves all files in place.

## Picture

```text
 branch/commit/file call (project "<store>/<project>")
      |
 resolve::target     store/<s>/record.json + project record
      |              (NoSuchStore, NoSuchProject)
 store_call          record.unblocked()  (Busy)
                     host_worker (enter_host / prepared), else lease::claim
                     under store/<s>/lock
      |
      +-- StoreRef::Postgres --> this process: URL from the record,
      |                          its user and saved password put in now
      |
      +-- StoreRef::Sqlite --> place::plan(machine)
              |                         |
        Executor::Local          Executor::Worker
        open::run on             worker op "store.call" {op, args,
        store/<s>/store.sqlite   store, project, store_record};
        (open-Store cache)       worker opens <root>/store/<s>/store.sqlite
              |                  and holds the lease there
              v
        StoreService (engine) behind the kernel guard
```

The route is decided once per call from the Store's record, read under
its lock ([`call.rs`](../../../../control/crates/layerfs-store/src/admin/route/call.rs)).
`plan` reads no worker record and dials nothing
([`executor.rs`](../../../../control/crates/layerfs-store/src/admin/route/executor.rs)). The
full per-call table is "Where each call runs" in [Control](../README.md).

## What it does

| Behaviour | Detail | Source |
| --- | --- | --- |
| Store record | `store/<name>/record.json`, read once into `StoreRecord` with its parsed `StoreRef`; nobody reads a record's `kind` text or fields except through it; `v` is read past and never shown | [`store.rs`](../../../../control/crates/layerfs-store/src/admin/record/store.rs) |
| Kind | `sqlite` or `postgresql`; no `kind` or any other text is `InvalidInput` "Store record kind" (only the step that needs the kind refuses; `store.get` shows such a record with engine unknown, `broken` `unsupported`, fix `layerfs store remove <store>`; a `machine` that is not text is the same; `store.remove` and `store.disconnect` remove such a record alone, `record::forget_unread`, and `store.remove`'s `left` names the Store file it keeps; a sqlite Store on a machine whose record has no 2.0 name is also removed by its records alone, `sqlite::remove`, `left` saying its file stays on that machine) | same, `kind_of` |
| Placement | a sqlite record names its `machine` (none is the host machine); a PostgreSQL Store is on no machine | same, `StoreRef::machine` |
| New sqlite Store | `store.create`: an empty Store on the host machine, record `{machine: <host machine>, profile: normal, created, sqlite}` | [`sqlite/create.rs`](../../../../control/crates/layerfs-store/src/backend/sqlite/create.rs), `record.rs` `created_on` |
| Resolve | `<store>/<project>` split and both records read; a bare name `InvalidInput` | [`resolve.rs`](../../../../control/crates/layerfs-store/src/admin/route/resolve.rs) |
| Store calls | `branch`, `commit`, `file` (and project stats): each call translated once to one engine method (snake_case to camelCase, absent options not sent) and run on its route | [`calls/`](../../../../control/crates/layerfs-store/src/data/mod.rs), [`route/methods.rs`](../../../../control/crates/layerfs-store/src/admin/route/methods.rs) |
| Placement plan | PostgreSQL: this process. sqlite: this process when the machine's platform executor is `Local` on this host (`macos-host` on macOS and `linux-host` on Linux); else that machine's worker (`docker` on every host) | [`executor.rs`](../../../../control/crates/layerfs-store/src/admin/route/executor.rs) |
| Settle & leftovers | `settle` decides any dead `store.move`, `backup.create`, `store.compact` (without deleting artifacts under the writer lane), `store.upgrade`, `store.remove`, `store.create`, `backup.restore` (from the staged file's `(dev, ino)`, reading the local Store catalog via `projects_in_diagnostic` to rebuild project records when installed; the project entries themselves are read and written under the home lock, and an entry a live project operation holds that the write would rewrite or remove refuses `Busy` on a write call, the restore's `op` kept, while a lease or mount leaves recovery to explicit maintenance, as a dead `op` blocks nothing; #373 review F7), or released `worker-close` fence (`Uncertain` or `Stale`) via `touch` (`settle_dead`), through [explicit Store recovery](explicit-recovery.md) (one decision outside locks except the worker lease check, one write under the Store's lock, the home's too for `backup.restore`, only if the record and the `op` id are unchanged, else `Conflict`); a dead `store.remove` keeps the copies it had not deleted as `store_copy` leftovers; converts dead `op` into `last_op { name, phase, at, outcome: "stopped" }` (but a dead `store.upgrade` that died at its commit point ends as the run's success would, no `last_op`, when the Store's format reads `current` or `newer`, and keeps its `op` when the format cannot be read: B4, #373 review F3, F14); a later successful completion of the same call clears `last_op` while keeping any `last_op` of another call; records `leftovers` (`store_copy`, `partial`, `backup_staged`, `restore_staging`, `compaction`); and deletes non-compaction leftovers lazily through the one cleanup entry point (`leftovers::clean`, [Leftover cleanup](#leftover-cleanup)) without ever blocking or marking `broken` `unresolved` | [`settle.rs`](../../../../control/crates/layerfs-store/src/admin/record/settle.rs), [`leftovers.rs`](../../../../control/crates/layerfs-store/src/admin/record/leftovers.rs), [`restore.rs`](../../../../control/crates/layerfs-store/src/backup/jobs/restore.rs), [`live.rs`](../../../../control/crates/layerfs-store/src/admin/status/live.rs) |
| Compaction route | The home marker stays at `mark` during progress. SQLite publishes by file replacement and PostgreSQL by its swap transaction. The engine records `compact-op` and `gc_op` remain authoritative for recovery and accounting. PostgreSQL dials the Store's URL here; a sqlite file here is rebuilt in this process; a sqlite Store on another machine is rebuilt by that machine's worker (`store.compact` worker operation) while this process holds the Store's lease (spec S6, #42 D5); a stop there sends one `store.cancel` once the run's first phase came back, from a thread nobody joins, bounded by `executor::READ`, and the run's answer decides the outcome (`upgrade::call_stoppable`, shared with a worker upgrade; stopfix C1) | [`compact.rs`](../../../../control/crates/layerfs-store/src/admin/maintenance/compact.rs) |
| Leases | every process using a Store holds `store/<s>/open/<pid>`: the opener, or for a worker Store the host process sending calls; holders share one path per process. The last holder unlinks the file before releasing any worker users lock. Older PID-only holders still block exclusive file operations | [`lease.rs`](../../../../control/crates/layerfs-store/src/admin/open/lease.rs) |
| Open-Store cache | One entry per path owns a service client and its lease. Only a host slot retains the home, binding and cursor for admission. The cache drops the opening arguments, including the PostgreSQL dial URL. A pending idle checkpoint borrows that client by path and blocks close until it publishes its result. The reaper closes entries after 60 s unused and isolates panics in the Store, PostgreSQL reader and pool sweeps. | [`cache.rs`](../../../../control/crates/layerfs-store/src/admin/open/cache.rs), [`close.rs`](../../../../control/crates/layerfs-store/src/admin/open/close.rs) |
| WAL checkpoint | when the last call on a SQLite Store returns, or a Sandbox on it closes, its WAL is checkpointed and truncated once while the Store stays open; one that cannot complete waits for the idle close | same |
| Store service | one engine `StoreService` per Store path per process, opened by the first client and closed by the last; its private overlays live under a random name in the temp directory | [`service.rs`](../../../../control/crates/layerfs-store/src/admin/open/service.rs) |
| State | `store.list`, `store.get`, `home.get --with tree`: from the records only, `busy` (live `op`), `blocked` (machine not ready, `blocked_by`), `broken` with the reason the last live read recorded (`missing`, `unreachable`) or `unsupported`, else `ready`; dead Store `op`s settle into `last_op` on the next call that takes the Store's record for an operation and never show `broken` `unresolved`; `store.get --with live` reads the Store where it lives and observes it only: it never settles a dead `op` (R4; the next call that takes the record for an operation does), and writes `broken` only when that reason changed; reads leave stale leases | [`state.rs`](../../../../control/crates/layerfs-store/src/admin/status/state.rs) `recorded`, [`live.rs`](../../../../control/crates/layerfs-store/src/admin/status/live.rs), [`list.rs`](../../../../control/crates/layerfs-store/src/admin/status/list.rs) |
| Stats, diagnostics | Store-wide counters on the ordinary route; read-only engine entry points without leases or writable opens | [`stats.rs`](../../../../control/crates/layerfs-store/src/admin/status/stats.rs), [`diagnostic.rs`](../../../../control/crates/layerfs-store/src/backend/sqlite/diagnostic.rs) |
| Who uses a Store | `store_idle`, `can_remove_project` read Sandbox records in `layerfs-sandbox` (`status/inventory.rs`) and are passed in through `StoreUsers` (`layerfs_sandbox::users::STORE`) | [`users.rs`](../../../../control/crates/layerfs-store/src/users.rs), [`src/admin/with_users.rs`](../../../../control/crates/layerfs-store/src/admin/with_users.rs) |

### Store family

| Call | Kind | Does | Source |
| --- | --- | --- | --- |
| `list`, `get` (`--with live`, `--with stats`, `--with format`) | both | records and state; with `live` read where the Store lives, with `stats` opened for its counters; with `format` (#804) a `format` section `{ version, latest, status, fix }` read from a sqlite file's header (through the worker's `store.format` on a machine) or with one `SELECT` on PostgreSQL, starting nothing and opening nothing, so it answers for a Store this build refuses to open; `status` is `current`, `outdated` (fix `layerfs store upgrade <s>`), `unsupported` (fix `store disconnect <s>` for PostgreSQL, none for sqlite, where `store remove` would delete the file, #1706, or for PostgreSQL 3 to 5, which an earlier release upgrades) or `newer` (no fix), and `unknown` with a null version and fix when the format could not be read (a stopped or silent machine, a worker of an earlier build, a server that does not answer, no file) | [`list.rs`](../../../../control/crates/layerfs-store/src/admin/status/list.rs), [`get.rs`](../../../../control/crates/layerfs-store/src/admin/status/get.rs), [`live.rs`](../../../../control/crates/layerfs-store/src/admin/status/live.rs), [`stats.rs`](../../../../control/crates/layerfs-store/src/admin/status/stats.rs), [`formats.rs`](../../../../control/crates/layerfs-store/src/admin/status/formats.rs) |
| `upgrade` | both | brings an older-format Store to the latest format in place, in one transaction (#804): the exclusive `store.upgrade` op, written under the home and Store locks once the Store is idle (`sqlite::family::begin`, `postgresql::family::begin`), settling any dead `op` via `settle::touch` into `last_op`; the record re-read under those locks decides the route, the PostgreSQL URL and schema and the session closed; this process's open copy closed and the Store's lease held for the whole run; routed as compaction is (a sqlite file here in this process, refused `Busy` while a compaction is live beside it; on another machine by its worker's `store.upgrade`, which checks the file under its root, with `store.cancel` on a second connection; PostgreSQL from this process; each run admits its cancel watcher thread before it changes anything, and one the OS refuses is `Unavailable` over a worker, else `Failed`, nothing changed); before dispatch the operation names the recovery point (`commit` for SQLite or `convert` for PostgreSQL). Progress events run without Store record writes. After an interruption, the committed format decides the result even if no phase event arrived (`upgrade::settle`). `current` or `newer` is the upgraded Store and ends the `op` as the run's success would (no `last_op`, an earlier upgrade's cleared), `outdated` or `unsupported` settles `stopped`, and a format that cannot be read (a local header that does not read, a worker status that names neither) cannot be told, so the `op` stays (a lease or mount goes on, a write call refuses `Busy`; #373 review F3); a local Store's header is read on every reach, a worker's (`store.format`) or a PostgreSQL server's only by a write call (a lease or mount keeps the `op`, a write call that cannot reach it refuses); one interrupted before the recovery point was written settles `stopped`. The call's per-call stop request (`Events::stopped()`) is checked before `commit` and stops that call alone with `Stopped` (`detail { phase, committed: false, where }`, where `where` is the Store's machine for sqlite and `null` for PostgreSQL), never affecting sibling or later calls; on a worker the watcher sends `store.cancel` from a thread nobody joins, bounded by `executor::READ`. A known outcome drops the op, `Unknown` keeps `op` uncertain, at the recovery point, until the next call that takes the record for an operation settles it, fix `layerfs store upgrade <s>`; an end that cannot be written goes beside the outcome (#373 B6): among a success's `warnings`, as a refusal's `detail.settle`, and so does a failure of the cleanup and project settle after a success, which never replace it; after a PostgreSQL upgrade the projects its schema lists that have no record are recorded (`connect::record_projects`: a Store `store connect` recorded while its format was older has none), a failure there a warning too; an unexpected panic drops the op before dispatch and leaves it unresolved after local, PostgreSQL or worker dispatch (`Run::drop`), and stops the cancel watcher (`Drop` guard). Refusals `InUse` (lease, Sandbox, another opener), `Busy`, `Unavailable`, `Unsupported` (fix `store disconnect` for PostgreSQL; none for sqlite, for PostgreSQL 3 to 5 or for a newer one; the message of a LayerFS format without a step says to keep the Store), `Stopped`, `Failed`, `Unknown` | [`upgrade.rs`](../../../../control/crates/layerfs-store/src/admin/maintenance/upgrade.rs), [`postgresql/family.rs`](../../../../control/crates/layerfs-store/src/backend/postgresql/family.rs), [`src/admin/with_users.rs`](../../../../control/crates/layerfs-store/src/admin/with_users.rs) `upgrade` |
| `create` | sqlite | empty Store on the host machine; `Exists` if named | [`sqlite/create.rs`](../../../../control/crates/layerfs-store/src/backend/sqlite/create.rs) |
| `move` | sqlite | moves the file between the machine whose calls run in this process (`macos-host` on macOS and `linux-host` on Linux) and another machine (1.x and the 2.0 previews: `push`, `pull`) | [SQLite and PostgreSQL](sqlite-and-postgresql.md#transfer-sqlitetransfer) |
| `remove` | sqlite | delete the file wherever it is, with its projects; PostgreSQL `InvalidInput` | [`sqlite/remove.rs`](../../../../control/crates/layerfs-store/src/backend/sqlite/remove.rs) |
| `connect`, `disconnect`, `attach`, `detach` | PostgreSQL | record a database with its login (the password in the home's secret folder) or change its address, login or `synchronous_commit`; forget it; let a machine run its Sandboxes, checked from that machine, or stop it | [SQLite and PostgreSQL](sqlite-and-postgresql.md#postgresql-postgresql) |

### Multi-step operations

```text
 home lock + Store lock : check leases (InUse), write op phase 1   short
 no home or record lock : worker steps under local protection     long
 home lock + Store lock : write result, drop op                   short
 lost answer            : keep op uncertain, log/uncertain.jsonl, Unknown
```

A live exclusive `op` refuses every lease, Store call and new operation (`Busy`),
this process included. Every Store operation that writes `op` settles its end
through [`intent.rs`](../../../../control/crates/layerfs-store/src/admin/record/intent.rs)
(`finish` / `finish_with` on success, `end_refusal` on refusal, with `store.move`
and `store.remove` routing through
[`sqlite::family::ended_with`](../../../../control/crates/layerfs-store/src/backend/sqlite/family.rs)):
a cooperative `Stopped` settles `op` (at the reported `phase`) into
`last_op { name, phase, at, outcome: "stopped" }`, an ordinary refusal drops
`op` without writing `last_op`, and an uncertain
outcome (`Unknown` or `store.move`'s non-`Stopped` `record` failure) marks `op`
`uncertain: true` (`intent::leave` clears `owner` on paths that call it—directly
or via `intent::end_refusal` for `store.upgrade`, `store.compact`, `backup.create`,
and `backup.restore`—whereas `sqlite::family::ended_with` for `store.move` and
`store.remove` saves `op.as_uncertain()` and preserves `owner`). Home and Store lock waits (`lock::home::take_stoppable` / `store::lock_stoppable`) wake on a stop request, at a call's own stop checks; `store.upgrade` saves a recovery point before dispatch and can stop while waiting for that write. Once dispatched, progress never rewrites the Store record; `intent::end_refusal` settles a `Stopped` under the Store lock with the lock's ordinary bounded wait (`120 s`), as every other end does: waiting for a lock is not a retry, so a stop whose Store lock another call holds for a moment still writes `last_op { outcome: "stopped" }` before it answers. No end's failure is dropped (#373 B6): an end (`intent::end_refusal`, `finish_with_stop`, `leave`) that still cannot be written (a lock held past the wait, a record that cannot be read or written) leaves the `op` on the record, retired in this process (`Op::end_in_process`), and answers `intent::unended` (the cause's code, the message saying the record still names the `op` as running in this process, which other processes read until it ends, when the next maintenance call settles it); the call keeps its own answer and carries that failure beside it (`intent::beside` / `with_settle`: the message `; settling its entry failed too: …` and `detail.settle { code, message }`; a cleanup's `; cleaning up failed too: …` and `detail.cleanup`). A failure beside an answer, or inside one, keeps its words without its own `; nothing was changed`, which a lock's expiry says of its own wait only (`intent::cause_words`, #373 review F1); an end whose Store record is gone (a remove's folder delete took it) says the record is gone, never that it still names the `op` (F2). A compaction's marker is advisory: a failure to write it goes beside a refusal, and to `sweep.jsonl` beside a report, which has no place for it. A leftover cleanup's delete on another machine (`leftovers::copy`, #373 B3) carries its end's failure the same way, so it no longer reads its own `op` as another call's. A host-worker hand-off that stops restores the record the same way. A dead Store `op` does not block ordinary reads. An explicit maintenance call
checks the evidence outside locks, then compares the full record under the
Store lock before writing. An interrupted move can leave a stopped
`last_op` and a cleanup entry. A confirmed upgrade instead clears its
intent and any previous upgrade history. For an uncertain compaction at
`mark`, once the engine rules out a live run, recovery drops the marker
and preserves the previous history. Backup and restore use their own
transfer evidence. Successful completion clears only history for the
same operation
([`store.rs`](../../../../control/crates/layerfs-store/src/admin/record/store.rs)
`unblocked` / `finish_op`, [`settle.rs`](../../../../control/crates/layerfs-store/src/admin/record/settle.rs)
`settle_dead` / `touch`). Ordinary opens, worker admission and mounts
read the published location and check live ownership without resolving a
past operation. Diagnostics and explicit maintenance derive the same optional
move residue from the recorded machine and route. Only a source still named
by the record can imply new residue. Publication already records the old
copy. An unreadable route grants no cleanup rights. Old and new records keep their pending evidence, including
`incoming_on` and leftovers, for explicit maintenance. Records-only recovery
leaves remote results pending. PostgreSQL connection updates, attach and
detach preserve pending maintenance evidence, including on refused calls
and dry runs. Outside the shared worker-close fence, an unfamiliar operation name stays pending for a compatible
reader. Full recovery (`touch`) refuses `Busy` for an unknown operation or while
an operation may still run. `intent::begin`
and `mark` never settle an `op`: `begin` refuses `Busy` on a dead one the
recovery kept, and `mark` records nothing.
Without an `op`, a Store's state comes from its records only
([`state.rs`](../../../../control/crates/layerfs-store/src/admin/status/state.rs) `recorded`):
`blocked` while its machine is not ready, `broken` with the reason the last
live read found, else `ready`. For an existing SQLite Store with no backup
links, the live read returns an empty `behind` list without asking for heads.
With links, it still guards the comparison and reports unknown if the
worker cannot provide heads.

For a local SQLite Store, move, remove, compact, upgrade and overwrite restore first identify an
existing worker through its authenticated management socket. Under the Store
record lock they match its PID, start time and boot ID to one live lease.
The caller writes the exclusive `worker-close` phase with the original
operation ID and pinned worker generation before asking that worker to close.
The worker takes the same record lock without waiting. Contention yields
`InUse` before the cache entry changes and frees the management slot. A
close that proceeds closes its cache entry outside the lock. The caller
verifies lease release before continuing. Explicit lease release reports a
failed unlink to the cache close.

Host cache leases append a `host-worker` role after their process identity.
Compaction refuses an unmatched live host-worker lease and names its process.
Local compaction pins the Store lease and records its intent under the
same lock as host cache admission, including when there is no worker lease.
A live competing Store operation keeps its intent and the new compaction
returns `Busy`. The Store's ordinary admission continues to govern
independent SDK and Sandbox holders.

For SQLite the engine keeps its own marker locked while the run is active,
including the gap between installing the file and settling the intent.
A new marker reports `mark` throughout. Progress events still name each
step. Old markers retain their original phase and process evidence.

The worker records maintenance and drain close outcomes in
`log/worker-close.jsonl`, including the checkpoint result and observed WAL
presence. Valid WAL may remain while another process holds the Store.

A lost or malformed close answer reports `Unknown` with its request ID and
keeps the `worker-close` fence. While the recorded worker still holds its
Store lease, a later maintenance operation keeps that fence without replaying
`store.close` and refuses `InUse`. Explicit maintenance checks the exact
worker's PID file under the Store lock. An incomplete identity on a live
PID still prevents release. Admission checks all holders separately.
The fence settles only after release or proved death. A new fence discovered during admission blocks
the call even when its caller died after sending the close. Native and
guest workers retain their PID files for older readers. Local opens and
worker caches share one kernel lock per process and Store until final close,
even if a caller dies or its PID file disappears. The lock file is
`store/.<name>.users.lock`, outside the folder a removal replaces.
Maintenance checks old leases under the Store lock. Removal takes the
exclusive users lock directly, without creating a transient PID file,
and retains it through local unlink. Upgrade, in-place restore and disconnect
also take it exclusively. Move steps take it on the machine accessing the
file. Each acquisition is one nonblocking attempt. PostgreSQL still uses
database coordination between homes. A lock cannot establish the result of
a missing worker reply or replace the mixed-version close fence.

### Leftover cleanup

Every maintenance call deletes what the record's `leftovers` (and legacy
`incoming_on`, `last_transfer.retired: false`) name through one entry point,
[`leftovers::clean(home, store, caller, stop)`](../../../../control/crates/layerfs-store/src/admin/record/leftovers.rs)
(stopfix J2): `store.move` (`move_leftover::resolve`), `store.compact`,
`store.upgrade` (all but `init_staged` before the run, `init_staged` after
it), `backup.create` and `backup.restore`; `store.remove` and
`project.delete` clean their staged Init copies through it
(`clean_init_staged`). `project.export` staging is the destination's and is
swept separately. No doctor runs it: `store.doctor` reports a dead `op`
and the leftovers (`store.leftovers`, naming `store compact`) and settles
and deletes nothing (stopfix J3, owner decision I1).

```text
clean(caller.when):
  Before: settle a dead op (touch); an op still running -> Busy
  each entry caller.kinds names, one attempt:
    stop raised? -> Stopped, nothing more deleted
    store_copy | partial (another machine): under the home and Store locks,
      record unchanged, Store idle but for the host worker's own lease (C2),
      stop read a last time -> op store.move@retire written -> Retire/Remove sent
      (no stop read after it) -> op and entry dropped
    backup_staged (legacy): Unstage under the Store's backup.lock -> entry dropped
    restore_staging (legacy): under the home and Store locks, sweep
      ended folders naming this Store and drop the entry if none remain
      (F6, N3, #373 review item 6)
    init_staged: worker discard -> entry dropped
  failure: Strict (remove, project.delete) -> the answer
           Before, Stopped -> the answer
           Before, any other (an entry's own Busy or InUse too) ->
             sweep.jsonl, record re-read: an op that took the Store
             meanwhile -> Busy, the answer; else the next entry
           After (past a commit point) -> sweep.jsonl, never the answer
```

An entry leaves the record only once its bytes are gone, and each failure
is either the call's answer or a `log/sweep.jsonl` line (S4). The idle check
uses the caller's [`Related`](../../../../control/crates/layerfs-store/src/users.rs):
the Sandbox crate's checks from the API, `LEASES` (other live leases) for a
direct caller.

## Invariants

| Rule | Enforced by |
| --- | --- |
| Every decision on a Store's kind matches on `StoreRef` or `StoreKind`; `sqlite/` and `postgresql/` never import each other | [`store.rs`](../../../../control/crates/layerfs-store/src/admin/record/store.rs); test `kind_isolation` |
| A lease is taken under the Store's lock after the record shows no `op`, so a lease and a move or remove never overlap | [`lease.rs`](../../../../control/crates/layerfs-store/src/admin/open/lease.rs) `claim` |
| A lease names its process by pid, kernel start time and boot id; a stale one is removed under the Store lock by the next claim or by a move, remove or disconnect, and logged to `log/leases.jsonl`; reads ignore it | same |
| The Store lock is taken after the home lock, never before, and never held across a worker call or byte transfer | [`store.rs`](../../../../control/crates/layerfs-store/src/admin/record/store.rs) `lock` |
| No call starts a machine: a worker not recorded or not answering is `Unavailable`, naming `layerfs machine start`; a machine whose record has no `vm_name` is `Unavailable` before anything is dialled, with the Store's `blocked_by {machine, reason: outdated}` and the machine's fix (LF10, `plan`) | [`executor.rs`](../../../../control/crates/layerfs-store/src/admin/route/executor.rs) |
| A guest never reads the home: the caller sends the Store's record with each call; the worker finds the file under its own root by name | [`call.rs`](../../../../control/crates/layerfs-store/src/admin/route/call.rs), [`serve.rs`](../../../../api/crates/layerfs-api/src/worker/serve.rs) |
| Direct Store access only where the Store's own directory is a real `0700` directory owned by this user and every opener shares one kernel and a local filesystem: Linux ext4, xfs, btrfs; macOS apfs, hfs; else every Store call is `Unsupported` with its reason, no fallback | [`service.rs`](../../../../control/crates/layerfs-store/src/admin/open/service.rs), [`kernel_guard.rs`](../../../../engine/crates/layerfs-store-service/src/store/kernel_guard.rs) |
| One attempt per call; nothing is resent | [`service.rs`](../../../../control/crates/layerfs-store/src/admin/open/service.rs), [`executor.rs`](../../../../control/crates/layerfs-store/src/admin/route/executor.rs) |
| Store records are created with `profile: normal`; a record written before 2026-11-23 that says `disposable` is read as `normal` and never rewritten for it; every Store opens with the Normal profile (WAL, synchronous=NORMAL); Durable execution is `NOT_RUN — disabled by owner until explicit reauthorization` | [`store.rs`](../../../../control/crates/layerfs-store/src/admin/record/store.rs) `created_on`, `restored`, `profile` |

## Limits and failures

| Limit or failure | Value or error | Source |
| --- | --- | --- |
| No Store / no project | `NoSuchStore` / `NoSuchProject` from `resolve`; `NotFound` from the Store family | [`resolve.rs`](../../../../control/crates/layerfs-store/src/admin/route/resolve.rs), [`store.rs`](../../../../control/crates/layerfs-store/src/admin/record/store.rs) |
| Live `op` | `Busy` | `store.rs` `unblocked` |
| Store lock held | `Unavailable` after 120 s | [Home](../home/README.md#locks-and-leases) |
| Leased or used by a Sandbox (move, remove, disconnect, restore) | `InUse`, `detail.related` lists `{kind: "lease", name: <pid>}` and `{kind: "sandbox", name}` | [`inventory.rs`](../../../../control/crates/layerfs-sandbox/src/status/inventory.rs) `store_idle` |
| Open-Store idle close | 60 s (`IDLE`); `close` refuses `InUse` while a call is active. The idle reaper starts before the first cached open. If its thread cannot start, the open returns `Unavailable` and releases its cache reservation | [`cache.rs`](../../../../control/crates/layerfs-store/src/admin/open/cache.rs), [`close.rs`](../../../../control/crates/layerfs-store/src/admin/open/close.rs) |
| Store kernel guard | `Unsupported`, naming the directory requirement (`0700` owned by this user, not missing/symlink) or filesystem | [`kernel_guard.rs`](../../../../engine/crates/layerfs-store-service/src/store/kernel_guard.rs) |
| Store file missing | `NoStore` | [`service.rs`](../../../../control/crates/layerfs-store/src/admin/open/service.rs) |

## Demonstration

| Test or example | Command | Platform | Shows |
| --- | --- | --- | --- |
| `layerfs-api/tests/store_routes.rs` | `cargo +1.85.1 test --locked -p layerfs-api --test store routes` | Linux (ext4, xfs, btrfs), macOS (apfs) | a call goes where its records say, a worker gets the records, leases are held, read and cleaned |
| `layerfs-api/tests/store_family.rs` | `cargo +1.85.1 test --locked -p layerfs-api --test store family` | same | create on the host machine, move to a worker machine and back with equal heads; move and remove refusals |
| `layerfs-sandbox/tests/users/store_reads.rs` | `cargo +1.85.1 test --locked -p layerfs-sandbox --test users store_reads` | macOS, Linux | `store.list`, `get` take no lock and leave a stale lease as it was |
| `layerfs-store/tests/kind_isolation.rs` | `cargo +1.85.1 test --locked -p layerfs-store --test sqlite kind_isolation` | any | `sqlite/` and `postgresql/` never import each other |
| `layerfs-cli/tests/stage_stop/` | `cargo +1.85.1 test --locked -p layerfs-cli --features store-fault --test stage_stop` (`move_` or `init_`) | Linux | the real `layerfs store move` (push and pull) and `project init` (this host and a worker) parked at each stage boundary named in `layerfs-store`'s `admin/stage.rs` (`store-fault` only), then `SIGKILL`ed or sent `SIGINT`; #225 I1–I5, and I7 for `SIGINT` |

## Data verification

[`store.verify` and `project.verify`](../../../versioned/2.0.0/calls.md#data-verification)
use [the Store's audit runner](../../../../control/crates/layerfs-store/src/admin/verify/run.rs).
PostgreSQL runs in the caller. SQLite runs on its own kernel. A remote
SQLite call uses the authenticated `store.diagnose` worker operation with
the `verify` cut. The cancellation byte travels on the same connection
as the progress and report. The separate `schema` cut serves the doctor
and bounded live status reads.

## Pages

| Page | What it covers |
| --- | --- |
| [SQLite and PostgreSQL](sqlite-and-postgresql.md) | sqlite create, remove and move; PostgreSQL connect, open, the host read session and credentials |
| [Projects](projects.md) | `project.init` (in process and through a worker), `export`, `remove`, project records and discovery |

