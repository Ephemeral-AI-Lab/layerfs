# Overlay

> **Status:** Current architecture guide for LayerFS 2.0.0; maintained with the source.

Each mounted Workspace's own disposable SQLite file of changed names, inodes, bytes and operation records, plus the in-memory open state beside it, served one short job at a time under one lock.

| | |
| --- | --- |
| Layer | [Engine](../README.md) |
| Crates | `layerfs-overlay`; the roster and lock in `layerfs-store-service` |
| Source | [`layerfs-overlay/src`](../../../../engine/crates/layerfs-overlay/src), [`layerfs-overlay/sql/schema.sql`](../../../../engine/crates/layerfs-overlay/sql/schema.sql), [`src/workspace/owner`](../../../../engine/crates/layerfs-store-service/src/workspace/owner) |
| Uses | — (SQLite through `rusqlite`; no Store or content I/O) |
| Used by | [Workspace](../workspace/README.md), [Commit](../commit/README.md), [Store calls](../store-calls/README.md), [Kernel routes](../kernel-routes/README.md), [Daemon](../daemon/README.md) |
| Flows | [A Workspace session](../../flows/workspace.md), [A Commit](../../flows/commit.md) |

## Picture

```text
 daemon process
 +---------------------------------------------------------------------+
 | Workspaces roster (store-service)    template <overlay path>        |
 |   slots: namespace -> Starting | Live | Retiring                   |
 |                                                                     |
 |   Workspace n: Shared { route, Mutex<State>, Condvar }              |
 |   +---------------------------------------------------------------+ |
 |   | State.db: Overlay                                             | |
 |   |   connection (EXCLUSIVE, MEMORY journal, synchronous=OFF) --+ | |
 |   |   open: OpenState         (memory: descriptors, lookups..)  | | |
 |   |   workspace: WorkspaceState (memory: generations, revision) | | |
 |   |   tickets: ReplyTickets   (memory: publications to reply)   | | |
 |   | State: db, work, stopping, no_space_maintenance, cursor...  | | |
 |   +-------------------------------------------------------------|-+ |
 +-----------------------------------------------------------------|---+
                                                                   v
          <dir>/<n>.sqlite  fs_inode fs_entry fs_data fs_truncate
                            fs_data_ref fs_digest fs_predecessor
                            cleanup_task commit_record
```

A caller thread locks one Workspace's `State`, runs one typed job on its
`Overlay`, unlocks, and hands any ready maintenance to the roster's
`layerfs-reclaim` thread, which runs it one step per hold.
Workspaces share no connection, file, pager or lock.

## What it does

### Workspace roster and lock

```text
 daemon start       Workspaces::start: create the template, close it
 mount              open(incarnation): namespace = next; copy template
                    -> <n>.sqlite; Backing(dev, ino, nlink 1); slot Live
 each call          OwnerClient::call(route, class, readiness, job):
                    lock State -> wait behind frontier -> job -> unlock
                    -> drop disposals -> hand pending maintenance on
 terminal unmount   retire(n): Backing.terminal(); checked close
                    -> Backing.closed(); last Arc dropped -> unlink
 daemon stop        stop(): close every Live connection, terminal=false
```

| Behaviour | Detail | Source |
| --- | --- | --- |
| Template | At daemon start `Overlay::create_observed` builds the schema at the configured path, then `close_database_file` closes it. Its size is recorded; a mount refuses a template whose size changed | [`workspaces.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/roster/workspaces.rs) |
| Admission | `open` takes the next namespace (never reused; overflow is `IdentityExhausted`), refuses a zero or duplicate incarnation, and refuses with `AdmissionFull` when the roster already holds `namespaces` slots in any state. An open that fails deletes the file it made and frees its slot; a file that cannot be deleted is logged (`LAYERFS_OVERLAY_KEPT`) and frees it too: no failure keeps a slot | [`workspaces.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/roster/workspaces.rs) |
| Copy | `Owner::start_copy` copies the template bytes into a fresh `<n>.sqlite` beside it (never a hard link), then `Backing::new` records the file's device, inode and link count 1 | [`jobs.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/jobs.rs), [`startup.rs`](../../../../engine/crates/layerfs-overlay/src/backing/startup.rs), [`backing.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/roster/backing.rs) |
| Bind | `OwnerClient::open` runs `open_workspace(base_root)` as the first job and fixes the `Route` (namespace, engine, incarnation) | [`scopes.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/roster/scopes.rs) |
| One lock | `Shared.state: Mutex<State>` holds the connection, a maintenance step refused for lack of space (`no_space_maintenance`), maintenance cursor, backing and counters; every job, reply attempt and close takes it. `Shared.broken` (a `OnceLock`, set under the lock, read without it) holds the first failure the Workspace cannot recover from | [`state.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/state.rs) |
| A job | `call` / `call_observed`: the closure "performs at most one transaction and does no provider I/O"; a stale route or stopped Workspace is `Unattempted` with the original input kept | [`jobs.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/jobs.rs) |
| Frontier | A waiting Capture makes later mutations wait; a waiting known install makes later base-source acquisitions wait. Waits are on the `Condvar`, before any effect, so traffic cannot extend what the waiter awaits | [`state.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/state.rs) `behind_frontier`, [`jobs.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/jobs.rs) |
| Reply attempt | `reply_attempted` holds the lock briefly, with no SQL, to settle one reply ticket | [`jobs.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/jobs.rs) |
| Deferred job | `call_deferred` leaves the maintenance it readies queued, off the reclaim thread; Commit's releases use it, and the daemon hands it over after the Commit's answer. A [terminal unmount](../daemon/control-calls.md#unmount) retires the file with its outstanding queue | [`jobs.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/jobs.rs), [`dispatch.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/route/dispatch.rs) `reclaim_after_commit` |
| Reclamation | No call drains the queue. One `layerfs-reclaim` thread per roster runs one step per hold inside `catch_unwind` with an RAII running-slot guard, yields to waiting callers and sleeps while idle; a mutation helps only past 8 MiB of unmatched writes ([Lifetimes](lifetimes.md#maintenance)) | [`reclaim/`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/reclaim) |
| Panic | A panic inside a foreground job or `db.maintain` is caught: the Workspace is broken with `WorkspacePanicked` (its payload) and the connection is closed at once (no handle is kept; Linux ext4 and macOS APFS give its space back, #469 Q15); every later call is refused. A reclaim panic outside `db.maintain` (including `make_room` and `turn`/`assist`) is caught inside the `Shared.state` lock (`guarded_step`/`step_locked`) without poisoning it, breaks the Workspace and drops its connection, notifies waiters, and `RunningGuard` records any turn unwind before clearing `queue.running` + waking `released`, so unmount closes and deletes the file and remaining Workspaces keep reclaiming | [`jobs.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/jobs.rs) `retain_panic`, [`reclaim/`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/reclaim) |
| Counters | Per service class: jobs, lock wait, hold time, SQL, allocation and payload work; maintenance steps counted apart | [`state.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/state.rs) `record` |

### Database

For the Windows build of the [shared NFS library](../kernel-routes/nfs.md#windows-library-checks),
[the Overlay manifest](../../../../engine/crates/layerfs-overlay/Cargo.toml)
selects the existing bundled SQLite through `rusqlite`, as on Linux and macOS.
On x64 MSVC [the Cargo configuration](../../../../.cargo/config.toml)
sets `CFLAGS_x86_64_pc_windows_msvc` to `-USQLITE_API` so the compiler uses
SQLite's default declaration in place of the Unix visibility attribute.
A caller overriding that variable must include the flag. The remaining
SQLite options still apply. The Windows daemon experiment creates a new
MEMORY/OFF/EXCLUSIVE overlay from a template in a private local folder.
[Startup](../../../../engine/crates/layerfs-overlay/src/backing/startup.rs)
and the [Windows checks](../../../../engine/crates/layerfs-overlay/src/backing/windows.rs)
reject redirected ancestors, open a new file exclusively for creation and
hold the parent and file without delete sharing. The caller supplies local
storage and controls the folder's ACL. A checked length is a logical byte
count. Physical block accounting remains unavailable on Windows.

The Windows [owner](../../../../engine/crates/layerfs-store-service/src/workspace/owner/roster/backing.rs)
pins the private NTFS parent chain before exclusive creation and binds
a metadata handle while the new Overlay still denies deletion. Only a
terminal retirement with a closed logical view, no outstanding operations,
a successful SQLite close and the last backing reference can request
[handle disposal](../bridge/README.md#windows-store-queries-and-locks).
Only confirmed absence releases the exact retiring slot. Keep a failed
or unconfirmed startup, a broken connection, an unretired service shutdown
and files left by an interrupted run. No later start scans them.

A refused disposal retains the identity witness and records the error in
the [roster](../../../../engine/crates/layerfs-store-service/src/workspace/owner/roster/workspaces.rs).
If the disposition was accepted but absence is uncertain, keep the failure
without claiming the original file still exists. A closed stderr pipe
cannot interrupt recording the outcome. Use a separate folder
for each process. See [Windows control](../daemon/control-calls.md#windows-direct-nfs).

| Table | Holds | Source |
| --- | --- | --- |
| `fs_inode` | One row per changed inode per generation: kind, mode, mtime, nlink, size, `inherited_cutoff`, `born`, `entries`, shrink `epoch`/`height`, `referenced`, content `sequence` | [`schema.sql`](../../../../engine/crates/layerfs-overlay/sql/schema.sql) |
| `fs_entry` | One row per changed name per generation; `inode` NULL is a whiteout; `inherited` says the lower view binds the name | same |
| `fs_data`, `fs_truncate`, `fs_data_ref`, `fs_digest` | Changed bytes, shrink staircase, reference pieces and append digests: see [Payload](payload.md) | same |
| `fs_predecessor` | The file a rename put this one in place of: an advisory delta base, never a fact about bytes. Kept only for a file with an inode row and deleted with its last one (`drop_inode`), as `fs_digest` rows are with theirs | [`predecessor.rs`](../../../../engine/crates/layerfs-overlay/src/namespace/predecessor.rs) |
| `cleanup_task` | Queued reclamation: see [Lifetimes](lifetimes.md) | [`schema.sql`](../../../../engine/crates/layerfs-overlay/sql/schema.sql) |
| `commit_record` | Indexed operation records, value at most 65 536 bytes | same |

All tables are `STRICT`; the file carries `application_id` 1279676210 and
`user_version` 42, read back at open. No Workspace row exists: the bound
Workspace's `WorkspaceState` lives in memory.

| Profile setting | Value | Source |
| --- | --- | --- |
| `page_size`, `auto_vacuum` | 4096, `NONE` | [`profile.rs`](../../../../engine/crates/layerfs-overlay/src/backing/profile.rs) |
| `journal_mode`, `synchronous`, `locking_mode` | `MEMORY`, `OFF`, `EXCLUSIVE` | same |
| `mmap_size`, `temp_store`, `foreign_keys` | 0, `MEMORY`, `ON` | same |
| `cache_size` | `-pager_kib` (library default 2048 KiB; Sandbox sets 4096 KiB = 4 MiB per mounted Workspace, 64 MiB at 16 Workspaces, 1 GiB at the 256 maximum), per connection; SQLite's target; pinned/dirty pages and statement/schema memory can exceed it briefly | same, [`serve.rs`](../../../../control/crates/layerfs-sandbox/src/lifecycle/serve.rs) |
| `max_page_count` | `max_pages`, or `u32::MAX - 1` (SQLite's format ceiling) when `None`, which the daemon passes | same, [`startup/lifecycle.rs`](../../../../engine/crates/layerfs-daemon/src/application/startup/lifecycle.rs) |
| `busy_timeout` | 0 | same |

Every value is read back; a difference is `Invalid("profile readback differs")`.

| Job rule | Source |
| --- | --- |
| A job that writes nothing begins no transaction. A job whose only write is one inode row (a mode or time change) runs it as its last step in autocommit, which is one transaction of its own. Any other first write begins `BEGIN IMMEDIATE`; success commits SQL and the open-state journal together | [`connection.rs`](../../../../engine/crates/layerfs-overlay/src/backing/connection.rs) `transaction` |
| A failed job rolls back once and restores open state, `WorkspaceState`, hints (`orphan_seen`, `pieces_seen`) and its reply tickets; the marks of touched paths it set stay, unless there was none before it; a nested job is refused | same |
| SQL text is a fixed set of constants under a 256-entry prepared cache; every statement is counted under one of twelve `StatementKind` families, and its time, VM steps and value sizes are recorded while a call is traced (`measure`) | [`statements.rs`](../../../../engine/crates/layerfs-overlay/src/backing/statements.rs), [`startup.rs`](../../../../engine/crates/layerfs-overlay/src/backing/startup.rs), [`metrics.rs`](../../../../engine/crates/layerfs-overlay/src/backing/metrics.rs) |
| `resources()` projects row counts, bytes, open-state counts, pages, freelist and `debt_upper_bytes` (an upper bound, not exclusive debt) on demand; ordinary jobs keep no accounting row | [`accounting.rs`](../../../../engine/crates/layerfs-overlay/src/backing/accounting.rs) |

### Namespace

```text
generation:  -1        1 .. installed   installed+1 .. captured   active
             orphan    retired: never   sealed by Capture         new rows
             domain    in the view      (read by Commit)          go here
                       |<---------- view: (installed, active] ---------->|
lookup of serial s = newest row of s with installed < generation <= active;
no row = the committed base decides (merged by Workspace, outside SQL)
```

| Behaviour | Detail | Source |
| --- | --- | --- |
| Compound job | `apply` publishes at most `COMPOUND_INODES` (4) inodes, `COMPOUND_DIRECTORY_ENTRIES` (2) names and one payload write together, adds one to `revision` and issues one reply ticket | [`compound.rs`](../../../../engine/crates/layerfs-overlay/src/namespace/compound.rs), [`types.rs`](../../../../engine/crates/layerfs-overlay/src/contract/types.rs) |
| Grammar only | The overlay checks representable values (`inode::check`, `check_name`); filesystem semantics belong to Workspace | [`inode.rs`](../../../../engine/crates/layerfs-overlay/src/namespace/inode.rs) |
| Created serials | A `created` serial was reserved by the caller; an existing row fails the whole job | [`compound.rs`](../../../../engine/crates/layerfs-overlay/src/namespace/compound.rs) |
| Untouched paths | `Touched` holds one bit per serial that may have an inode row, one per directory that may have a name row or was moved and, in a filter of 32 KiB, two per name that may have one, set before the row is inserted. A read of an unmarked one is answered "no row" with no statement, so one change does not slow down every other path, a new name included. The filter mistakes one unchanged name in ten for a changed one at 50,000 changed names; it then costs its statement. The marks leave together when both tables are empty, which the maintenance step that finds its queue empty checks. At most 4,096 bitmaps of 1,024 serials (about 1 MB) per Workspace; beyond that every path counts as marked. The first time the tables are found empty after a Commit, SQLite's page cache (at most the profile's `pager_kib`) is given back too | [`touched.rs`](../../../../engine/crates/layerfs-overlay/src/namespace/touched.rs), [`empty_overlay.rs`](../../../../engine/crates/layerfs-overlay/tests/custody/empty_overlay.rs) |
| Recent rows | `RecentRows` keeps copies of the last inode rows and name entries this connection read or wrote, absent rows included, so the jobs of one request and of the next few read a row once, also when eight clients take turns in one Workspace. 128 inode rows and 32 names of every length: the serial or the name gives a set of four places, and a new entry takes the one unused for longest. About 26 KiB per Workspace, made for the first entry and given back with SQLite's page cache when the tables are found empty after a Commit. The writers of the active row renew an entry; a failed job, another view (capture, install) and every other write of a row drop what they may have changed | [`recent.rs`](../../../../engine/crates/layerfs-overlay/src/namespace/recent.rs), [`recent_rows.rs`](../../../../engine/crates/layerfs-overlay/tests/custody/recent_rows.rs) |
| Name reads | While one generation is in the view, `NAME_AND_INODE` returns the name's row with the row of the inode it binds, which the next question asks for; else `NAME_LAYERS` returns the active row and the newest lower row in one seek; a window returns at most the names its caller asks for, up to `PAGE_ROWS` (1,024), of one parent, active and captured | [`directory_entry.rs`](../../../../engine/crates/layerfs-overlay/src/namespace/directory_entry.rs), [`statements.rs`](../../../../engine/crates/layerfs-overlay/src/backing/statements.rs) |
| Captured reads | A `CapturedReader` sees only the sealed generation, through the capture indexes; it stays valid across install and failure until its exact release | [`names.rs`](../../../../engine/crates/layerfs-overlay/src/generation/captured/names.rs), [`reader.rs`](../../../../engine/crates/layerfs-overlay/src/generation/captured/reader.rs) |
| Changed windows | `changed_names` and `changed_inodes` list what the installed base lacks, for `workspace status`: at most `CHANGED_ROWS` (512) rows in one job, half as many while a sealed generation lies below the active one, whose rows are merged in, the upper row of two counting. A name comes with the kind of the inode it binds | [`changed.rs`](../../../../engine/crates/layerfs-overlay/src/generation/changed.rs) |
| Changed folders | `changed_folders` goes through the changed names in the order of their table, from either end, `FOLDER_ROWS` (512) rows in one job, and keeps those that bind a directory with a change below it, as its mark tells (Untouched paths), or an inode the caller names. With it a caller finds the directories the kernel does not know in one pass, however deep the tree: no index leads from an inode to its name | [`changed.rs`](../../../../engine/crates/layerfs-overlay/src/generation/changed.rs) |
| Standings | `standings` says of at most `STANDINGS` (256) bindings that a caller knows from elsewhere whether a changed row bound, took or left them, and what a taken name binds now, and follows the kernel's directory links upwards as long as they stand. It reads one indexed row for a name that may have changed and writes nothing | [`standing.rs`](../../../../engine/crates/layerfs-overlay/src/namespace/standing.rs) |
| Predecessors | Rename over a base file records it; over a local file inherits its predecessor; Commit asks for those of a page of files with `captured_predecessors`, one statement over their serials | [`predecessor.rs`](../../../../engine/crates/layerfs-overlay/src/namespace/predecessor.rs) |

### Open state

`OpenState` is never written to the file; it changes only inside a job and
commits or rolls back with that job's SQL through undo journals.

| Map | Holds | Source |
| --- | --- | --- |
| `mount`, `kernel`, `parents` | One kernel connection and its lookup rows by serial (owner and count; each is also the kernel's one reference on that file, written nowhere else), retained directory parents with the name each was recorded under (an install rewrites none; `kernel_ancestors` returns the links for the caller to check against its view) | [`open/state.rs`](../../../../engine/crates/layerfs-overlay/src/open/state.rs) |
| `files`, `directories`, `cookies` | Open descriptors, open directories and published READDIR cookie pages | same, [`open/directories.rs`](../../../../engine/crates/layerfs-overlay/src/open/directories.rs) |
| `kernel_writers` | Writeback writable descriptors counted by `(mount, serial)`. Opens and closes update the count in the descriptor's job. The name-change check seeks by inode and the drain lists writable inodes in serial order. | [`open/files.rs`](../../../../engine/crates/layerfs-overlay/src/open/files.rs), [`kernel/writeback.rs`](../../../../engine/crates/layerfs-overlay/src/kernel/writeback.rs) |
| `names`, `naming` | The writeback mount owner and the names of its referenced regular files. A per-file entry can remain empty until FORGET. Alias edits roll back with the owner job. Detached multi-alias sets are freed after the owner releases the Workspace lock. | [`kernel/names.rs`](../../../../engine/crates/layerfs-overlay/src/kernel/names.rs), [`open/directories.rs`](../../../../engine/crates/layerfs-overlay/src/open/directories.rs) |
| `operations`, `captured` | Operation owners, captured readers | [`open/state.rs`](../../../../engine/crates/layerfs-overlay/src/open/state.rs) |
| `custody`, `sources`, `orphans` | Open-descriptor references by serial, for files that have any; held `BaseSource` windows; orphans | same, [`open/files.rs`](../../../../engine/crates/layerfs-overlay/src/open/files.rs) `references` |

| Rule | Source |
| --- | --- |
| Owner numbers come from one process-wide counter, never reused: a stale token is `Stale`; copying a token acquires nothing | [`file.rs`](../../../../engine/crates/layerfs-overlay/src/custody/file.rs), [`custody.rs`](../../../../engine/crates/layerfs-overlay/src/contract/custody.rs) |
| Each owner table is indexed by the caller's request too, so a second use of a live request identity is refused | [`journal.rs`](../../../../engine/crates/layerfs-overlay/src/open/journal.rs) `OwnerTable` |
| A kernel visit records nothing of its own; a mutation's reply custody (`KernelEffect`) is acquired in the publishing transaction | [`visit.rs`](../../../../engine/crates/layerfs-overlay/src/kernel/visit.rs), [`mutation.rs`](../../../../engine/crates/layerfs-overlay/src/kernel/mutation.rs) |
| FORGET below zero is `Invalid`; a foreign mount is `Stale`; nothing compensates a lost send | [`kernel/references.rs`](../../../../engine/crates/layerfs-overlay/src/kernel/references.rs) |
| Cookies 1 and 2 are the dot entries; an offset from before the last rewind lists nothing; detached listings are freed after the lock is released | [`kernel_directory.rs`](../../../../engine/crates/layerfs-overlay/src/contract/kernel_directory.rs), [`open/directories.rs`](../../../../engine/crates/layerfs-overlay/src/open/directories.rs) |

### Operation records

```text
commit_record (operation, file_scope[8], kind u32, key[32]) -> value
acquire_operation(request) -> OperationOwner   (memory, never reused)
  get / get_many / keys / entries   fenced reads, <= RECORD_ROWS (64)
  apply(scope, [change...])         guarded, one atomic job
release_operation(owner) -> OPERATION_RECORD cleanup, one envelope a step
                            (or all at once, see Lifetimes)
```

| Rule | Source |
| --- | --- |
| The overlay gives records no meaning; Content and Workspace own every value (Commit construction scratch, SDK hard-link maps) | [`ports/operation_record.rs`](../../../../engine/crates/layerfs-vfs/src/ports/operation_record.rs) |
| `apply` checks every expected value (`Missing` or `ExactBytes`) before changing a row; a mismatch is `NotApplied { index, key, actual }` and changes nothing | [`custody/operation_record.rs`](../../../../engine/crates/layerfs-overlay/src/custody/operation_record.rs) |
| Values are written seven to a statement. A change that keeps its record as it is only checks it, and a batch of checks begins no transaction | [`custody/operation_record.rs`](../../../../engine/crates/layerfs-overlay/src/custody/operation_record.rs) `indexed_writes` |
| Keys of one kind that are at most 4 apart are read, and checked before a write, as one range; any other key by itself. A construction works on inodes in serial order, so a window of its records is about one range for each kind. Answers and refusals are those of one key at a time | same, `indexed_values` |
| One batch is strictly ordered and fits `OPERATION_RECORD_BYTES` (65 536); key and entry windows hold at most `RECORD_ROWS` (64) rows | [`contract/operation_record.rs`](../../../../engine/crates/layerfs-overlay/src/contract/operation_record.rs) |
| `explain_indexed_operation_record` returns `EXPLAIN QUERY PLAN` text per statement shape: an operator diagnostic, not a contract | [`explain.rs`](../../../../engine/crates/layerfs-overlay/src/backing/explain.rs) |

## Invariants

| Rule | Enforced by |
| --- | --- |
| One file, one connection, one `Overlay`, one lock per Workspace; Workspaces share no connection, writer, pager or memory budget | [`workspaces.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/roster/workspaces.rs) `open`, [`state.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/state.rs) |
| The lock is held for one short job, never across Store I/O, a whole Exec or a whole Commit | [`jobs.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/jobs.rs) `call` |
| No sync and no space reserved ahead of use: `synchronous=OFF`, `close_database` performs no sync, `reserved_tail_bytes` and `cleanup_headroom_bytes` are 0 | [`profile.rs`](../../../../engine/crates/layerfs-overlay/src/backing/profile.rs), [`connection.rs`](../../../../engine/crates/layerfs-overlay/src/backing/connection.rs), [`physical.rs`](../../../../engine/crates/layerfs-overlay/src/backing/physical.rs) |
| One attempt: `busy_timeout=0`, no replay; an unknown outcome quarantines the engine for good | [`connection.rs`](../../../../engine/crates/layerfs-overlay/src/backing/connection.rs) |
| A published mutation stays published: a later maintenance failure is retained, not returned to that job | [`step.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/reclaim/step.rs) |
| Mount copies only the template; it scans and copies no tree | [`startup.rs`](../../../../engine/crates/layerfs-overlay/src/backing/startup.rs) `copy_template` |
| The file is unlinked only after both the terminal mark and a checked close, and only if its device, inode and link count still match | [`backing.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/roster/backing.rs) `Drop` |

## Limits and failures

| Limit or failure | Value or error | Source |
| --- | --- | --- |
| Job windows (bound one job, not a file or Workspace) | `WRITE_WINDOW` 256 KiB, `READ_WINDOW` 128 KiB, `PAGE_ROWS` 1,024, `RECORD_ROWS` 64, `OPERATION_RECORD_BYTES` 65 536 | [`types.rs`](../../../../engine/crates/layerfs-overlay/src/contract/types.rs) |
| Open state | Grows with open files, lookups and other kernel references; no cap (the one resident exception). A file the kernel references and nobody has open is one lookup row: 24 bytes, about 50 with the tree around it. Deferred lookup-only orphan payloads inside `open.orphans` are capped at `MAX_DEFERRED_ORPHANS` (4,096 per Workspace; ~360 KiB extra); unlinks past the cap materialize their `fs_inode (generation = -1)` row immediately | [`open/state.rs`](../../../../engine/crates/layerfs-overlay/src/open/state.rs), [`custody/orphan.rs`](../../../../engine/crates/layerfs-overlay/src/custody/orphan.rs) |
| Admitted Workspaces | `OwnerConfig.namespaces` (daemon: `DaemonLimits.namespaces`; library default 16); one more is `AdmissionFull` | [`jobs.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/jobs.rs), [`startup/lifecycle.rs`](../../../../engine/crates/layerfs-daemon/src/application/startup/lifecycle.rs) |
| Full device | Job rolled back, then `OverlayError::NoSpace`. Near full, a mutation first runs queued reclamation ([Lifetimes](lifetimes.md#maintenance)) | [`connection.rs`](../../../../engine/crates/layerfs-overlay/src/backing/connection.rs), [`physical.rs`](../../../../engine/crates/layerfs-overlay/src/backing/physical.rs) |
| Unknown outcome | `Uncertain`; the engine refuses further statements immediately. Before releasing the job lock the owner drops the connection and keeps only the first cause in `Shared.broken`; later jobs are refused with it. A write refused while the device has room is one: a quota, a file size limit or a failing disk, for a job of one row as for a COMMIT | [`connection.rs`](../../../../engine/crates/layerfs-overlay/src/backing/connection.rs) |
| Maintenance failure | Breaks that Workspace alone: no other Workspace, mount or file call of the Store is refused for it ([Store calls](../store-calls/README.md#limits-and-failures), [Control calls](../daemon/control-calls.md#broken-workspaces)). One for lack of space does not: it is kept as `no_space_maintenance` and cleared by the Workspace's next capture, which has the step tried again ([Lifetimes](lifetimes.md#maintenance)) | [`step.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/reclaim/step.rs) |
| Close or unlink fails | A terminal close always takes the connection and lets the file go, a broken Workspace's too (`close_held`); a `CloseFailure` keeps the connection's handle in the failure and breaks the Workspace. A close or deletion that fails is logged (`LAYERFS_OVERLAY_KEPT`) and frees the slot | [`error.rs`](../../../../engine/crates/layerfs-overlay/src/contract/error.rs), [`workspaces.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/roster/workspaces.rs) |
| Platform and SQLite | Linux or macOS, else `UnsupportedPlatform`; SQLite 3.51.0 or 3.53.2 | [`physical.rs`](../../../../engine/crates/layerfs-overlay/src/backing/physical.rs), [`profile.rs`](../../../../engine/crates/layerfs-overlay/src/backing/profile.rs) |

## Demonstration

Each test opens real overlay files in a temporary directory through the
public API; none needs root, Docker or an environment variable.

| Test or example | Command | Platform | Shows |
| --- | --- | --- | --- |
| [`layers.rs`](../../../../engine/crates/layerfs-overlay/tests/payload/layers.rs) | `cargo +1.85.1 test --locked -p layerfs-overlay --test payload` | Linux, macOS | Layered reads match a model across writes, shrinks, capture and install; holes cost no rows |
| [`mixed.rs`](../../../../engine/crates/layerfs-overlay/tests/payload/mixed.rs) | same | Linux, macOS | Files changed at random in every way at once, with cleanup steps, captures and installs in between, read like plain files with the same history after each change; a job a full overlay refuses changes no byte |
| [`identity.rs`](../../../../engine/crates/layerfs-overlay/tests/operation_record/identity.rs) | `cargo +1.85.1 test --locked -p layerfs-overlay --test operation_record identity` | Linux, macOS | Keys never alias; guarded apply; records reclaim in windows after release |
| [`windows.rs`](../../../../engine/crates/layerfs-overlay/tests/operation_record/windows.rs) | `cargo +1.85.1 test --locked -p layerfs-overlay --test operation_record windows` | Linux, macOS | Neighbouring records are read, checked and written together; order, sizes and refusals stay those of one key at a time |
| [`captured_namespace.rs`](../../../../engine/crates/layerfs-overlay/tests/custody/captured_namespace.rs) | `cargo +1.85.1 test --locked -p layerfs-overlay --test custody captured_namespace` | Linux, macOS | A captured reader sees sealed rows only |
| [`kernel_memory.rs`](../../../../engine/crates/layerfs-overlay/tests/standalone/kernel_memory.rs) | `cargo +1.85.1 test --locked -p layerfs-overlay --test kernel_memory` | Linux, macOS | Requested allocation of kernel-reference and custody maps for 5,000 remembered files |

## Pages

| Page | What it covers |
| --- | --- |
| [Payload](payload.md) | Changed file bytes: cells, runs, shrink layers, reference pieces, digests and read and write streams. |
| [Lifetimes](lifetimes.md) | Generations, capture and install, reply tickets, orphans, `cleanup_task` maintenance and terminal file disposal. |
