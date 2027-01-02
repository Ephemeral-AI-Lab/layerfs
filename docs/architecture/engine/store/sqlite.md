# SQLite

> **Status:** Current architecture guide for LayerFS 2.0.0; maintained with the source.

The SQLite backend of the [Store](README.md): one WAL file every opener shares through one kernel.

| | |
| --- | --- |
| Source | [`backend/sqlite/`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite), [`sql/sqlite/`](../../../../engine/crates/layerfs-persistence/sql/sqlite), [`config/sqlite.rs`](../../../../engine/crates/layerfs-persistence/src/config/sqlite.rs), [`config/sqlite.rs`](../../../../engine/crates/layerfs-persistence/src/config/sqlite.rs) |

## Schema

```text
 physical                                 history
 store_policy  id=1  next_pack_id,        history_meta id=1  binding, catalog,
               next_ordinal                            recorded schema text
 object_location  object_id -> pack       layer_stack -> head layer
 pack  pack_id  (+ pack_unit, 37/38)      layer  <- branch.base_layer_id
 inode_value_block  first_ordinal         "commit" <- branch.head_commit_id
 content_signature  slot 0..8191          scope_allocator, binding_hint_block
 store_totals  id=1                       file_digest
 lineage:  layer_lineage, commit_lineage, absorbed, reach
 merge:    merge_operation, merge_record
 Init:     init_operation, init_entry, init_host_file   (62-64 only)
```

| Config at creation | Values | Source |
| --- | --- | --- |
| `sqlite_pack_layout` | `Monolithic` (`user_version` 96): whole `pack.body`; `GroupRows` (97): `control` row plus one `pack_unit` row per group; `GroupRowsIndexed` (98): adds index `pack_unit_mapping` | [`postgresql_options.rs`](../../../../engine/crates/layerfs-persistence/src/config/postgresql_options.rs), [`objects_units.sql`](../../../../engine/crates/layerfs-persistence/sql/sqlite/schema/objects_units.sql) |
| `sqlite_acquisition` | `Absent` (+0) or `Tables` (+6, versions 102–104, created with `auto_vacuum=INCREMENTAL`) | [`postgresql_options.rs`](../../../../engine/crates/layerfs-persistence/src/config/postgresql_options.rs), [`schema/acquisition.sql`](../../../../engine/crates/layerfs-persistence/sql/sqlite/schema/acquisition.sql) |
| `sqlite_profile` | `Normal`, the only profile a Store opens with (see [Store](README.md)) | [`profile.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/session/profile.rs) |

Every table is `STRICT`; history keys are `WITHOUT ROWID` blobs whose first
byte tags the kind (`0x31` stack, `0x32` Layer, `0x12` Commit, `0x11`
Branch). History foreign keys are `DEFERRABLE INITIALLY DEFERRED`. Triggers
add each new Commit's and Layer's `logical` to `store_totals` and refuse
UPDATE and DELETE on `pack` and `pack_unit`. Open checks `application_id`,
`user_version`, the exact table set and the recorded schema text
([`schema.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/schema.rs),
[`history.sql`](../../../../engine/crates/layerfs-persistence/sql/sqlite/schema/history.sql),
[`objects.sql`](../../../../engine/crates/layerfs-persistence/sql/sqlite/schema/objects.sql)).

| Open | Steps | Source |
| --- | --- | --- |
| `create` | platform check; policy and catalog config valid; `create_new` (an existing file refuses); schema scripts, `application_id`, `user_version`, `store_policy` and `history_meta` rows | [`sqlite.rs`](../../../../engine/crates/layerfs-persistence/src/config/sqlite.rs) |
| `open_writable` | `user_version` 96–98 or 102–104, schema version 5 (#776 R1: `commit.attempt` and its partial unique index `commit_attempt`; #1104's Commit author renamed `commit.caller`); 76–78 and 82–84 (schema version 4) get `SchemaVersion4`, 56–58 and 62–64 (schema version 3, no Commit author) get `SchemaVersion3` and 36–38 and 42–44 (schema version 2, no Commit attempt) `SchemaVersion2`, each naming an earlier release that upgrades it (see [Format upgrade](#format-upgrade)), 16–18 and 22–24 `SchemaVersion1`, others `Integrity`; then one read (`needs_migration`): a Store that recorded this build's schema source and has `history_meta.next_history_serial` is current and runs no in-place migration and no write transaction for one (#776). Only a Store that recorded an older source (one whose first open was interrupted between steps) runs the additive steps `add_gc_columns`, `add_binding_hints`, `add_lineage` (with backfill), `add_merge_scratch`, `add_file_digests`, `add_gc_columns` again, `add_gc`, `add_kept_node`, `add_position_state`, each in its own write transaction and only when the recorded schema is exactly the one before; then sweep merge records of expired owners | [`sqlite.rs`](../../../../engine/crates/layerfs-persistence/src/config/sqlite.rs), [`connection.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/session/connection.rs) |
| `open_read_only` | same checks, no migrations; every write refused before `BEGIN` | same |
| `open_diagnostic` | read-only, never changes journal or checkpoint settings; see [Diagnostics](diagnostics.md) | [`sqlite.rs`](../../../../engine/crates/layerfs-persistence/src/config/sqlite.rs) |

## Session

| Step in `Session::connect` | Detail | Source |
| --- | --- | --- |
| Writer lock | Ordinary connections take `Writer::acquire(path)` across setup and file identity verification. Diagnostic connections take it if no `-shm` exists (see Last close) | [`connection.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/session/connection.rs) |
| Open | `READ_WRITE` or `READ_ONLY`, `NO_MUTEX`; statement cache 256. A diagnostic open that finds neither `-shm` nor `-wal` under the lane opens `READ_WRITE` but `query_only` (see Last close) | [`connection.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/session/connection.rs) |
| Guard | `busy_timeout=0`; `SQLITE_DBCONFIG_DEFENSIVE` on | same |
| Settings | `profile::apply`, then read back into `ConnectionProfile`; a mismatch is `Integrity`; an existing Store not in `wal` mode is refused | [`profile.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/session/profile.rs) |
| Checkpoint thread | writable Normal session only: a second connection on its own thread, opened with the session's `synchronous` value and `checkpoint_fullfsync=0`, both read back (the second as `ConnectionProfile::checkpoint_thread_checkpoint_fullfsync`); failure to start it refuses the open. It runs a routine PASSIVE pass when the NOOP frame counts a write read under its turn and lane (`checkpointer::probe`) pass the adaptive uncopied-byte threshold. After 250 ms without a committed write, and only when one try finds the writer lane free, it makes an idle PASSIVE attempt before one TRUNCATE under the writer lane, temporarily using `checkpoint_fullfsync=1` for both idle passes. The explicit idle TRUNCATE and last close run on the session's own connection, which has `checkpoint_fullfsync=1` (see [Checkpoints](#checkpoints)) | [`checkpointer.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/session/checkpointer.rs) |
| Last close | A writable session's close waits for `Writer::acquire(path)` like any write (or reuses the lane an uncertain transaction already holds), so its close, which may be SQLite's last, checkpoints and removes `-wal`/`-shm` under the lane; a pull's verify close and a restore's in-use check rely on that. If the wait itself fails (interrupted, or the directory cannot be opened), the close sets `SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE` first, so SQLite takes no exclusive lock, runs no checkpoint and removes nothing; there is no second attempt. If even that setting fails, the connection is kept until process exit. A read-only session, or a diagnostic one that found `-shm` or `-wal` beside the Store, cannot checkpoint or remove those files, so its close takes no lane. A diagnostic open (a Session, or the structure probe's raw connection) that finds neither under the lane is SQLite's only connection: it opens `READ_WRITE` but `query_only` and closes like a writable session, under the lane (`close::close_under_lane`), so its close, SQLite's last, removes the sidecars its first read made and a doctor leaves a Store nobody holds as it found it (owner decision I1, 2026-12-07). A `-wal` without `-shm` may hold committed frames, which a doctor's close must not checkpoint into the file it examines, so that file is opened read-only and its new `-shm` stays; SQLite opens a write-protected file read-only whatever the flags say. Every new ordinary Session (including read-only) takes the directory lane through SQLite connection setup and the final file identity check. SQLite can publish `-shm` before recovery has initialized its index, and a writable last close can remove it. The one admission wait happens before SQLite attempts its first WAL access. Reads on an already-open Session never take the lane. Diagnostic and raw read-only opens take the lane only when `-shm` is absent (#776 C3, S6), so inspection of an open Store can proceed during a held writer lane. For a raw connection, `open_admitted_read_only` holds any lane it takes through the first read and checks the file identity after it: the doctor's structure probe (`diagnostic::sqlite_structure`), a compaction's leftover-work check (`prepare_working_rows`, which discards abandoned `init_*` rows and refuses live working rows with `BusyWorkingRows`) and a snapshot's source; the last two also refuse a quarantined session (`Unknown`) and a file other than the one the session opened (`StaleStore`). For those diagnostic and raw opens, the `-shm` check and the first read are separate steps. SQLite can refuse a racing connection during recovery, and a race with the last close can leave empty sidecars, which a compaction's re-check before its rename catches. Every open captures the file identity before and after opening and refuses `StaleStore` if they differ, so a session never fences on a file other than the one it opened. The checkpoint thread's routine PASSIVE pass never takes the lane, and its idle one only finds it free and gives it back before it copies; its automatic idle TRUNCATE takes it without waiting. The connection closes first; after a quarantine closed the session's connection (see [Quarantine](#quarantine)) it may be SQLite's last, so it then closes with `SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE` and leaves `-wal`/`-shm` in place (kept until process exit if that setting fails). A writable open keeps its own lane until its last step that can fail (the checkpoint thread's start and the file identity capture), so a failed open's connection also closes under it | [`close.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/session/close.rs) |

| Setting | Normal | Source |
| --- | --- | --- |
| identity | `sqlite-wal-normal-v2` | [`profile.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/session/profile.rs) |
| `journal_mode`, `synchronous`, `fullfsync` | `wal`, 1 (NORMAL), 0 | same |
| `wal_autocheckpoint` | 0: the session's checkpoint thread copies the log | same |
| shared | `foreign_keys=1`, `checkpoint_fullfsync=1`, `journal_size_limit=4194304`, `cache_size=-2048`, `mmap_size=0`, `temp_store=2`, `page_size=4096`, `busy_timeout=0` (1 s for a write's `BEGIN IMMEDIATE` alone) | same |

Durable execution is `NOT_RUN — disabled by owner until explicit reauthorization`. Normal / WAL / synchronous=NORMAL is the only profile product paths open.

Every `Session` also holds an `Arc<Lifetime>` in its last field (`lifetime`), so field drop order ends the checkpointer thread (`background`), then the main connection and any held writer lock (`state`), and closes the Store side-file lock description last ([`connection.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/session/connection.rs), [`lifetime.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/lane/lifetime.rs)). An ordinary open takes Store S (`LOCK_SH|LOCK_NB` on `<db>.lock`) on a fresh description after directory lane admission (`admit_open`) and before SQLite touches the file; the directory lane is released after setup while Store S stays held until the physical `Session` drops. Store S custody therefore outlives admission turns, lease or intent release, `gc_abandon`, object-save pauses and individual handle drops, and ends only when the last owner of that `Session` (and any `Arc` share of its `Lifetime`) closes. A session borrowing outer Store X (`borrowed` in `connect_mode`) skips lane and S acquisition, checks `Lifetime::check_database` and `check_for`, and has no close lane of its own so its close never re-acquires the caller's held lane. The compact consuming handoff (`close_for_handoff`) ends the checkpointer, closes the main connection under the already held writer lane and drops `lifetime` before attempting Store X, returning the still-held `Writer` ([`close.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/session/close.rs)).

Guard drop is close-only: `Lifetime` owns its `std::fs::File` and never calls `LOCK_UN`, unlinks a side file, runs SQL or invokes a callback. Cloning `Arc<Lifetime>` shares one open file description inside one logical owner; every independent acquisition opens a fresh description. A `dup` or a descriptor inherited by a forked child before `execve` still refers to the same open file description, so the OS releases its `flock` only when the last such descriptor closes; `O_CLOEXEC` closes it at `execve`.

| Call | Transaction | Writer lock | Source |
| --- | --- | --- | --- |
| `run(false, ..)` | `BEGIN` .. `COMMIT` | no | [`transaction.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/session/transaction.rs) |
| `run(true, ..)` | `BEGIN IMMEDIATE` .. `COMMIT` | yes, unless nested in the lane | same |
| `read_mapped` | one read-only statement, implicit snapshot | no | same |
| `read_immutable` | no `BEGIN`; each statement its own snapshot | no | same |

`read_immutable` is limited to rows that never change once visible:
`object_location`, `pack`, `pack_unit` and `inode_value_block`. Anything
that picks a snapshot, such as Branch heads, uses `run`. Each turn adds its
SQL work to the calling thread's counters
([`thread_work.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/session/thread_work.rs)).

## Lane

```text
 SQLite write: Session::run(true, body)
   1 admission.enter        in-process FIFO turn on this session
   2 admit_writer           under the turn: quarantined? release, Unknown;
                            Writer::try_acquire once (flock LOCK_EX|LOCK_NB
                            on the Store's parent directory, Linux and macOS)
                            held by another Session or process: drop the
                            turn; Writer::wait (blocking flock, counted as
                            wait.writer); enter the turn again;
                            quarantined? Unknown
                                                       (skipped if nested)
   3 state mutex            the connection; quarantined? release, Unknown;
                            identity checked under the lane
   4 BEGIN IMMEDIATE        waits up to 1 s for SQLite's WAL write lock,
                            which a read or checkpoint on any connection can
                            hold for one header re-read; then Busy
   5 body; COMMIT           or ROLLBACK; Unknown -> quarantine
   6 release the flock (after closing a quarantined connection);
     drop the turn

 Session::hold_lane() -> LaneHold (!Send)
   writable? else ReadOnly; admission turn (nested -> Integrity);
   admit_writer, refusing Unknown when quarantined or a writer is still
   held (before any wait, and again under the re-entered turn);
   turn.hold(): holder = this thread
   inside: run(true, ..) is nested: no flock, BEGIN IMMEDIATE only

 Reads (run(false, ..), read_mapped, read_immutable)
   admission.enter only: never the flock, so they wait only for this
   session's turn holder's short job or its held lane
```

The lock is taken on a separate descriptor of the Store's directory (on
macOS, a `flock` on the main file itself would meet SQLite's own `fcntl`
locks), never on the main, WAL or SHM file: closing a main-file descriptor
would drop SQLite's own POSIX locks. Several Store files in one directory
share it. Who waits where: a read waits only for the session's FIFO turn,
which is held for one short job or by this session's own held lane; a
writer waits for the turn, then for the flock *without* the turn when
another session or process holds the lane (the one non-blocking attempt is
a readiness probe, not a retry), then for the turn again. So a write
waiting for another process's lane (a compaction's mark holds it for tens
of seconds) blocks neither this session's reads nor `diagnostics()` or
anything else that takes only the state mutex (finding #20, #776). Several
of a session's writers can wait in the kernel at once; they resume in the
kernel's order, not the session's FIFO order, and each checks quarantine
again under its re-entered turn. It is the same lane on Linux and macOS: a holder process that
exits releases it and a signal during the wait is `Cancelled`. A fresh
ordinary Session takes this lane before opening and can wait behind existing
work in that directory. `Writer::acquire` makes one non-blocking attempt
first; only a lane found held is waited for, and that kernel wait, like a
writer's in `admit_writer`, is the calling thread's `wait.writer` time, so a
traced call that opens a Workspace reader while a Commit holds the lane shows
the wait below its phase. Its connection settings can initiate WAL recovery,
so concurrent ordinary openers serialize setup. A Store creation's later
schema statements take it once per transaction. A writer that bypasses the
lane is left with the exact `Busy`. The lane is one held
admission turn plus that lock, kept by one thread across several short
transactions, and no publication of any process interleaves. `LaneHold` is
`!Send`: it belongs to the thread that took it; its drop first closes the
connection of a session that nested work quarantined (see below), and a
failed release quarantines the session and keeps the lock
([`writer_admission.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/lane/writer_admission.rs),
[`publication.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/lane/publication.rs)).
A session that keeps a writer after a failed release (or after a
quarantined close SQLite refused) still holds the lane; its own writers
already waiting in the kernel then wait with every other process until
that session drops it.

Known limit: a compaction's admission looks for other holders of the
Store in `/proc/<pid>/fd`
([`exclusion.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/lane/exclusion.rs)),
which shows only processes in its own PID namespace (and none on macOS). A
daemon in another PID namespace (another container sharing the volume)
that holds the Store open is not seen: the compaction holds the lane for
its whole mark and then fails `Store sidecar remains after seal`. The
sidecar fence and the re-check before the rename stay the guard; nothing
is installed over a held Store.

### Physical lock sidecars

Beside `<db>` (a SQLite Store main file, or the prospective `<db>` path before `create`), cooperative SQLite callers lock zero-payload
side files on the canonical path namespace (`base_path`: `canonicalize` of `db`, which resolves a live final symlink to its target and
falls back on `NotFound` — absent `db` or dangling symlink — to `parent_base`, canonicalized parent plus file name; non-`NotFound`
`canonicalize` errors return `Io`. Suffixes are appended to the whole file name, never `with_extension`, so symlinked directory and `db`
aliases share one side file; `side_shared` and `removal_exclusive` use this same `base_path` as `store_shared`/`store_exclusive`). Side files are inert OS lock
names, not a Store schema or format change and not evidence of liveness; header-only `read_header` never touches them.

| Scope | Side file beside `<db>` | Held by | Source |
| --- | --- | --- | --- |
| Store S or X | `<db>.lock` | `Session.lifetime` for S (every ordinary Session, read-only included); `Lifetime::store_exclusive` for X (`compact` rebuild handoff, `upgrade`, covering control steps/install/remove/drain) | [`lifetime.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/lane/lifetime.rs) |
| Project S or X | `<db>.project-<34 lowercase hex starting with `31`>.lock` | Scoped `gc_intent` operation guards (`ScopeGuards`) while the operation holds its admission, or removal's temporary guard | [`gc/admission/sqlite.rs`](../../../../engine/crates/layerfs-persistence/src/gc/admission/sqlite.rs) |
| Branch S or X | `<db>.branch-<34 lowercase hex starting with `11`>.lock` | Same scoped admission/removal guards (a Branch mount takes its Project S and Branch S; a Branch removal takes Project S and Branch X) | [`lifetime.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/lane/lifetime.rs) |

| Rule | Contract | Source |
| --- | --- | --- |
| Open and flags | One nonblocking syscall path, no stat-then-open choice: `O_RDONLY | O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK | O_CREAT` with mode `0600`, never `O_TRUNC`. `EROFS` (missing `.lock` on read-only media) maps to `Unsupported` before SQLite opens; `ELOOP` (a symlink at the side name) maps to `Conflict`. Existing `.lock` on read-only media opens S without writing it | [`lifetime.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/lane/lifetime.rs) |
| Lock attempt and release | One `flock(2)` `LOCK_SH | LOCK_NB` or `LOCK_EX | LOCK_NB` attempt through `nix::fcntl::flock` (never `nix::fcntl::Flock`, whose Drop unlocks); `EWOULDBLOCK` is `Busy`. Never waits, retries, sleeps or converts S to X on one description. Because every side-file flock is nonblocking, these flocks never sit in a blocking wait cycle with the directory lane or SQLite locks | same |
| Identity fences | Before locking, an existing `db` must pass `check_database` (`is_file()` and `nlink() == 1`): hard-linked or non-regular `db` refuses `Unsupported` before SQL, while `FileIdentity` itself stays `(dev, ino)`. After flock and at `check_current`/`check_for`, `fstat` on the held file must equal a no-follow `symlink_metadata` of `lock_path` in `is_file` and `(dev, ino)`; a missing, replaced, unlinked or non-regular side file, or a `lock_path` that does not name `db`'s canonical `.lock`, refuses `Conflict` before SQL. `project`/`branch` also require a 17-byte id with tag `0x31` / `0x11` before building a name. Raw `read_heads` (standalone `side_shared`, or `read_heads_under` borrowing Store X) locks the canonical side file S for its raw connection without `check_database` link-count refusal, so linked Store copies still report heads; `store_shared` itself keeps `check_database`. Read/diagnostic probes never create a stray `<db>.lock` on an unresolvable path: `side_shared` checks `std::fs::metadata(db)` first (so a linked `nlink > 1` regular file still reads heads cleanly, while an absent path or dangling final symlink fails `metadata` `NotFound` before `open_lock`), and `existing_store_shared` (used by `sqlite_copy_identity`, `sqlite_structure` and `recorded_variant`, keeping `check_database` when `db` exists) checks `symlink_metadata` before `open_lock` (`check_database` also refuses a dangling symlink through `metadata` before locking). `Lifetime` owns its `std::fs::File` directly (`file: File`, no `Mutex<Option<File>>`, no `release_file` or `try_clone_file`): a live `Lifetime` always holds its lock description until `File` close on drop | [`lifetime.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/lane/lifetime.rs), [`lifecycle/identity.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/lifecycle/identity.rs) |
| Lock order and guard drop | Store S (or covering Store X) before Project S/X before Branch S/X; never Branch/Project X under only Project/Branch X alone for unlink. `ScopeGuards` declares `_branch` before `_project` so child flock close order is Branch then Project, and Store custody lives on `Session` outside table entries. `HistoryProvider` declares `gc_locks` before `engine`/`sqlite_writer` so on last-provider drop child `ScopeGuards` close strictly before `Session` and its Store S | [`lifetime.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/lane/lifetime.rs), [`gc/admission/sqlite.rs`](../../../../engine/crates/layerfs-persistence/src/gc/admission/sqlite.rs) |
| Scoped reclamation under Store X | `Lifetime::reclaim_scoped` unlinks only regular non-symlink entries whose name after canonical `<db>.project-` / `<db>.branch-` and before `.lock` is 34 lowercase hex digits starting with `31` / `11`, and returns the count. Symlinks, wrong tag or width, non-hex or uppercase hex, `.lock.bak`, `<db>.lock` itself and unrelated files are left untouched. Under covering Store X no cooperating child locker can hold a child lock while X is granted, and `reclaim_scoped` resets child side-file residue to zero; a child acquisition after X releases creates a fresh name only after verifying it still holds that inode | [`lifetime.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/lane/lifetime.rs) |
| Removal-namespace X (`Lifetime::removal_exclusive`) | Locks `db`'s `base_path` side file S-exclusively without `check_database`: a live symlink `db` resolves to its target so removal X locks the exact `<target>.lock` held by a `Session` opened through either alias or target (refusing `Busy` while that `Session` is open), while an absent `db` or dangling symlink falls back to canonical parent + name (`base_path` `NotFound` fallback) and never redirects outside `dir`. A hard-linked (`nlink > 1`) or non-SQLite `store.sqlite` leftover still drains without link-count refusal. Used by final removal drain (`control` `drain::removal_x_guard`) only when `dir` is an existing real directory; an absent `dir` takes no lock and creates no side file. `check_database` (`nlink == 1`) still applies to every open and to `store_exclusive` X outside removal drain. Control `restore` new-Store install (arm `(None, None)`) links `staged` to `destination`, writes project records and the Store record, and unlinks `staged` under the still-held destination Store X before releasing X, so a newly restored Store is already `nlink == 1` and opens cleanly in a `Session`; if that unlink fails after the record is written the refusal says the Store is installed and recorded and names the remaining staging file | [`lifetime.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/lane/lifetime.rs) |
| Split-namespace fence (`flock`/`unlink`) | A cooperating opener cannot hold a lock on an unlinked old side inode and proceed: it cannot acquire S while covering X is held (`LOCK_SH|NB` fails `Busy`), any S granted before X kept X from being granted until released, and any old description opened before unlink that grants S after X releases fails the post-grant `fstat` vs `lstat` check if X unlinked or replaced the path before the check. Store X side name `<db>.lock` is unlinked only inside final Store directory drain immediately before `rmdir` | [`lifetime.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/lane/lifetime.rs), [`backend/drain.rs`](../../../../control/crates/layerfs-store/src/backend/drain.rs) |
| Non-cooperating openers | Openers that never call `Lifetime` are outside the side-file lock contract: raw `rusqlite` connections outside `SqliteHandles`/`Session` (for example consumer/substitution harnesses, raw `doctor_busy`/`upgrade` API tests, old-snapshot test support), lock-free `read_header`, and `ATTACH ... immutable=1`. They remain governed by the directory writer lane, SQLite's own locks and compact's `held_by_other_process` check (`lane/exclusion.rs`, kept); compact's `build.rs` `immutable=1` source attach runs only under compact's outer Store X and held writer lane | [`lane/exclusion.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/lane/exclusion.rs), [`compact/run.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/compact/run.rs), [`compact/build.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/compact/build.rs) |

### Quarantine

An unknown outcome (`SQLITE_IOERR`, `SQLITE_CANTOPEN`, a generic
`SQLITE_ERROR` and every other code without a definite rule, or a body
error that is uncertain at a higher level) quarantines the session: every
later call is refused `Unknown` and nothing is replayed. SQLite may still
hold the attempt's write transaction, which keeps other connections out
just as the lane does, so the lane cannot simply be released. Instead,
while the lane is still held by this thread (the job's own writer, or a
held `LaneHold` around nested work), the quarantined connection is closed:
`sqlite3_close` rolls back whatever transaction is open and drops SQLite's
locks, and may run SQLite's last-close checkpoint under that same lane.
Only then is the lane released, so SQLite teardown still precedes advisory
release, and other sessions and processes take the lane at once instead
of waiting until this session drops, which for a daemon was process exit
(finding #2). The outcome stays unknown and the session stays quarantined;
its caller opens a new session. rusqlite flushes its statement cache before
the close and every statement or BLOB handle borrows the connection, so
SQLite has nothing to refuse the close on; if it ever did with a
transaction still open, the lane would stay with the connection until the
session drops, as before
([`close.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/session/close.rs)).
A read that quarantines holds no lane and closes nothing.

A panic is a quarantine too (#776 S3). A body that panics inside a write
transaction is caught there: the session is quarantined, its connection is
closed under the job's own writer and that writer released (nested, the
held `LaneHold` closes it before the lane goes), and then the panic
resumes. A thread that panics anywhere else while holding the state mutex
poisons it; every later lock recovers that state as quarantined, so a held
lane still closes the connection before it lets go, and a later write
releases a writer the state kept. Before, a caller that catches panics
(the daemon does) kept a poisoned session whose writer held the lane, or
whose nested write transaction stayed open after the lane was released, so
other processes' writers waited forever or failed `Busy`. `hold_lane`
refuses a quarantined session, or one that still holds its writer, with
`Unknown` before the blocking wait: that writer is the very lock it would
wait for (#776 S4).

## Checkpoints

```text
 COMMIT (wal_autocheckpoint=0) appends frames
   a write, still under its turn and writer lane: wal_checkpoint(NOOP) on
     the session's connection reads log and checkpointed; copies, waits and
     syncs nothing; an error is recorded, never the Commit's outcome
   release the lane; end the turn; hand the counts to the checkpoint thread
     and notify it (coalesced: the thread reads the latest counts)
   uncopied = (log - checkpointed) * page_size
   uncopied over its adaptive threshold? wal_checkpoint(PASSIVE)
     threshold = clamp(main Store bytes / 2, 512 KiB, 4 MiB)
     PASSIVE runs without the lane and never waits (known limit below)

 250 ms without a committed write, with a non-empty -wal
   checkpoint_fullfsync=1
   writer lane held now, by anyone? leave the log until this session's next
     committed write (a commit may be writing the header)
   wal_checkpoint(PASSIVE) once, without the writer lane; recompute threshold
   writer lane (Linux and macOS), one non-blocking try; held? leave it
   wal_checkpoint(TRUNCATE) once; recompute threshold
   restore checkpoint_fullfsync=0 on every exit before releasing a held lane
   busy (a reader in the log)? leave it       else -wal is 0 B

 StoreFile::checkpoint()  (explicit idle: last caller released it)
   read-only? Refused "ReadOnly"   -wal empty? Ok(true), no SQL
   this thread holds the lane? Ok(false)
   writer lane, one try; held elsewhere? Ok(false)
   wait for a running background pass; wal_checkpoint(TRUNCATE) once
   busy? Ok(false)                            else Ok(true): -wal is 0 B
```

| Rule | Source |
| --- | --- |
| A pass that cannot copy every frame leaves them valid; the next committed write's maintenance cycle, an explicit idle checkpoint or the last close copies them. Each cycle is a new pass, never a retry. Expected contention is only a held writer lane, SQL `Busy`, or a checkpoint result row's `busy=1`; it is not an error. Metadata, lane-acquisition, SQL, result-decoding and restoration failures are recorded with their operation and are readable through `SqliteHandles::checkpoint_failure` (nothing in the product reads or logs it yet), without changing an acknowledged Commit. Every pass runs under `catch_unwind`: a panic clears `pass` poison, records the failure and keeps the thread serving later notifications; `committed` records a disconnected wake channel instead of silently dropping it. | [`checkpointer.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/session/checkpointer.rs) |
| NOOP copies no frame, waits for no reader or writer and syncs nothing. Its `log` and `checkpointed` counts select routine PASSIVE only when `(log - checkpointed) * page_size` exceeds half the main Store's size, clamped to 512 KiB through 4 MiB; WAL file length is not the remaining work. Because NOOP holds no checkpoint lock, another process can produce a transient `checkpointed > log` reading between SQLite's two values; that reading skips the routine pass without recording a failure. A writer runs NOOP on the session's own connection right after its COMMIT, before it releases the writer lane and its turn, and hands the counts to the thread with its notification; a nested write (inside a held publication lane) runs none and leaves the counting to a later write. Every checkpoint, NOOP included, reads the wal-index header, and a read that meets a commit's half-written header takes SQLite's WAL write lock for the re-read; a `BEGIN IMMEDIATE` in that instant waits for it. Every read transaction on another connection starts with the same header read, so a pooled reader does the same with no checkpoint running. The lane cannot order this, because reads never take it: the write's `BEGIN IMMEDIATE` alone, with the lane held and nothing attempted, runs under a 1 s `busy_timeout` (`begin_write` in [`transaction.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/session/transaction.rs)), and every other statement keeps 0. A raw SQLite writer that bypasses the lane and holds the lock longer is still an exact `Busy`. For that wait the session's turn, its connection and the lane stay held, so its other calls and the directory's other writers wait too. A probe on the thread after every commit made back-to-back writes meet that lock; under the writer's lane no laned commit is writing the header. Counted by the writer, the decision does not wait for an empty queue: a thread probe that needed one skipped every cycle while writers queued, and the log grew until they stopped. The NOOP is maintenance and is not counted in the session's `SqlWork`. The threshold is recomputed after every completed routine or idle PASSIVE and automatic TRUNCATE. Metadata failure is recorded rather than silently selecting a threshold or skipping the pass. A PASSIVE checkpoint takes no lock a writer holds for its whole transaction and runs without the lane, so it never holds the lane while copying and syncing. It still reads the wal-index header, so when it starts while a commit is writing that header, the next `BEGIN IMMEDIATE` can wait for that re-read. The idle pass starts only when one non-blocking try finds the lane free, whoever holds it, and gives it back before it copies. After a skip this thread makes no other pass until its session's next committed write, so the last Commits stay in the log, which `synchronous=NORMAL` syncs only at a checkpoint, for that much longer: a process crash loses nothing, a power loss can. With the lane found free, only a write that takes the lane and reaches its header in that instant can meet it; before #1414 it also started inside a slow commit, and two ordinary writes could meet it. A routine pass does not ask, because queued writers hold the lane almost always and would starve it. Holding the lane through the idle copy closes the first case fully but made a write that arrives during it wait for the copy and sync (on Linux with 400 KiB to copy, p50 1.1 ms became 3 ms, and p99 at most 9 ms became 16 to 32 ms). | same |
| Routine passes sync the Store file with plain `fsync` (`checkpoint_fullfsync=0` on the thread's connection). An automatic idle PASSIVE and TRUNCATE temporarily set that connection to `checkpoint_fullfsync=1`; a guard attempts restoration to 0 on success, every error return and unwind, before releasing any acquired writer lane and the pass guard. A restoration error or panic is recorded together with any operation error. The explicit idle TRUNCATE, `checkpoint_holding` and the last close run on the session's own connection with `checkpoint_fullfsync=1`. Thus these checkpoints sync with `F_FULLFSYNC` on macOS, while routine passes do not. Linux ignores both settings. | same |
| **Remaining window (macOS only).** On macOS `fsync` does not flush the drive's write cache, so after a routine pass the copied pages may still sit only in that cache. Once a pass has copied every frame, the next write restarts the log over those frames; a power loss before the pages leave the cache can then lose database pages, not only the last commits. A later `F_FULLFSYNC` flushes the whole drive cache and closes the window, but SQLite syncs the Store file during a checkpoint only when that checkpoint copies at least one frame: an idle PASSIVE or TRUNCATE, or a last close, that finds every frame already copied does not sync. An idle pass that finds the writer lane held copies and syncs nothing either (#1414), so the window then lasts until the next pass that copies a frame with `F_FULLFSYNC`. Linux is unaffected. No power-loss guarantee is claimed for the Normal profile until layerfs-project#155 §7.5/§7.6 runs. | [`sqlite3.c`](https://sqlite.org/src/file/src/wal.c) `walCheckpoint` |
| Every TRUNCATE takes the writer lane first, because it holds SQLite's WAL write lock. The automatic attempt does not wait and an explicit `Ok(false)` is never retried. The Store stays open. Every host that opens a SQLite Store takes this lane, so a writer waits for it or the checkpoint is left, and only a writer that bypasses the lane meets exact `Busy`. | [`checkpointer.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/session/checkpointer.rs), [`checkpoint.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/session/checkpoint.rs) |
| Control's open-Store cache also requests an explicit checkpoint when the last call or Sandbox on a Store returns. | [`cache.rs`](../../../../control/crates/layerfs-store/src/admin/open/cache.rs) |

## Lifecycle

```text
 live Store (WAL, writers continue)        sole session (host Init)
   snapshot(destination)                     SqliteHandles::seal(self)
     own READ_ONLY connection (open rule)      storage still shared? Busy
     VACUUM INTO destination                   read-only? Refused "ReadOnly"
     reopen copy, journal_mode=wal             quarantined / open tx? Uncertain
     wal_checkpoint(TRUNCATE), close           take the writer lock (both OSes)
     no sidecar                                wal_checkpoint(TRUNCATE) or Busy
          \                                    close; sidecar left? Refused
           \                                   release the writer lock
            +-------> SealedStore <-----------+
                                               macOS: release extents past EOF
                                               (a cloned file refuses: kept)
```

| Operation | Bound or rule | Source |
| --- | --- | --- |
| `seal` | Consumes the sole session; never runs on a live shared Store (a daemon keeps its Store open across Saves and Commits). It holds the writer lane from its checkpoint to its sidecar check; a refused seal closes its connection under that same hold and then frees the lane. A compaction seals through the same steps under the lane it already holds (`seal_holding`); a refused compaction seal hands the lane back with its error instead of freeing it, so the run's cleanup writes under it, including the macOS refusal of a Store path that is a symbolic link or has a second hard link, but without the extent release below: its rename replaces the sealed file | [`sqlite.rs`](../../../../engine/crates/layerfs-persistence/src/config/sqlite.rs), [`lifecycle/seal.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/lifecycle/seal.rs) |
| macOS extent release | Only in `seal`, never in a compaction. Unused extents past logical EOF move to a same-volume scratch (`F_TRANSFEREXTENTS`), which is removed; no logical byte is copied or truncated. APFS refuses the move with `ENOENT` for a file that was ever one side of a clone (`cp -c`, `clonefile`, `std::fs::copy`, a Finder duplicate; the origin as well as the copy, also after the other side is deleted or every byte is rewritten) and has blocks past its end. Measured on macOS 26.4.1 the refusal moves nothing, and the release checks that (same length and block count, empty scratch) before it removes the scratch and reports nothing released: the seal succeeds and the file keeps its allocation. Any other unknown result, or a refusal after which a block count changed, is `Uncertain` and keeps the scratch. The one module allowed `unsafe` | [`seal_allocation.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/lifecycle/seal_allocation.rs), [`file_control.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/lifecycle/file_control.rs) |
| `snapshot` | One read transaction (the session's Store S `Arc` is also held across the snapshot call); the copy is written with the Store's own `synchronous` (NORMAL), never OFF; page size, `auto_vacuum`, `user_version` and `application_id` carry over; destination must not exist; a busy source is `Busy`, never retried; the copy's thread is admitted before the copy starts, so one the OS refuses is `Refused { status: "Capacity" }` with no file written, where a copy thread that panicked is `Uncertain`; a failed copy may leave a file for the caller to remove | [`snapshot.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/lifecycle/snapshot.rs) |
| Free-space guard | A pack batch must leave 64 MiB after counting its bytes twice (WAL, then file); metadata-only batches are not guarded | [`headroom.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/lifecycle/headroom.rs) |
| `reclaim_space(pages)` | `1..=RECLAMATION_PAGE_LIMIT` (512) pages by `incremental_vacuum`, stepped in one short write until the free list is empty or the page budget is spent (SQLite 3.40 removes one page per statement, not `N`); only Stores created with `auto_vacuum=2` | [`reclamation.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/lifecycle/reclamation.rs) |

## Compaction rebuild

`SqliteHandles::compact` runs its admission, working-row, mount and mark phases under Store S and the writer lane. A `none`
decision returns after releasing that lane without ever taking Store X, so `none` beside idle open handles and every legacy
`gc_intent` verdict (`BusyWorkingRows`, `MountsActive`, `BusyOp`, `Unresolved`, `Busy`) keep their engine semantics. Those
phases — `held_by_other_process`, `prepare_working_rows`, lane acquisition, the mark and `checkpoint_holding` — all run with
this session's Store S still held on `session.lifetime`; Store S is not released early.

A `rebuild` alone performs the consuming S-to-X handoff: stop hooks and the generation checks finish under the lane, `binding` and
`catalog_id` are read (a definite `binding` read failure after the committed mark runs `abort_run` cleanup via `.inspect_err` before
returning), `history` and `storage` handles drop, the lane becomes a held `Writer`, `Arc::try_unwrap(session)` refuses a
shared session `Busy` (releasing the writer before dropping this caller's clone while the surviving `Session` still holds its own
Store S for its remaining owners), `close_for_handoff` drops the checkpointer, connection
and Store S while returning the held `Writer` — Store S's sole drop point on unique handoff — and a fresh `Lifetime::store_exclusive`
takes Store X in one nonblocking attempt.
Holding that Store X continuously with the writer lane, the run reclaims child side files (`reclaim_scoped`), opens a borrowed-X
seal `Session` (`connect_mode` with `OpenMode::Seal` and `borrowed` Store X: no lane or S re-entry, no
background checkpointer thread — `seal_holding` checkpoints on the main connection under the held
writer lane — and `close_lane` unset), checks binding, generation identity,
layout, acquisition schema and profile, seals with `seal_holding(writer)`, builds, verifies, writes the install marker, runs
`install_fence` and `before_install_hook`, renames and syncs the directory, and drops Store X and the writer lane right after
`drop(reserved)` before `before_settle_hook` and `settle`. On every pre-seal failure (`reclaim_scoped`, `connect_mode`, or
identity/layout/acquisition/profile mismatch, where the closure's borrowed `seal_session` drops first while Store X and the
writer lane are both still held) and on every `install()` failure (`install` binds `result` without `?`, `abort_sealed` runs
preserving unknown-outcome replay semantics, `reserved` drops, then `store_x` drops, then `writer.release()` runs, and `result`
returns its original error), connections close before X and X closes before the writer lane. Until Store X is granted, any other
open `Session` (a retained handle or
a paused publisher that saved an object and released its intent, or a cached session close) refuses the rebuild `Busy` before seal
rather than letting seal fail `Conflict`; once X is ours no new cooperating `Session` can open until X and the lane release after
rename. `build.rs` opens its source `ATTACH` with `immutable=1` (which bypasses SQLite file locks) under this outer Store X and
held directory writer lane, and `verify` reads the staged fresh file by its own reserved scratch paths
([`compact/run.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/compact/run.rs)).

The engine creates both scratch files exclusively with mode `0600`. The
scope is the first 16 bytes of BLAKE3 over the catalog id followed by the
Store's raw filename. Scope, operation id and random nonce are each 32
lowercase hex digits. This keeps components short and separates sibling
Stores even when their catalogs match. The engine reserves those exact
names and SQLite sidecars for cleanup, including after an older build
settled the marker. A matching non-regular entry blocks cleanup. A legacy
fixed name such as `<store>.compact` or `<store>.compact-visited` without a
record still refuses `Exists`. A regular `.compact-op.tmp` can be discarded.

The marker stays locked through settlement, including the gap between
writer holds. A panic or process exit releases the lock without another
write. On restart the engine redecides at the original generation and
replays the saved receipt only one generation later. A future generation
in the marker blocks recovery. Legacy markers keep their original phases,
owner evidence and optional `returned` bit. A reader that predates the lock
can consider a leftover busy while its recorded process is still alive.
The current engine can settle it immediately once the lock is free.

| Step | Rule | Source |
| --- | --- | --- |
| Op record | Publish a locked v1 `<store>.compact-op` before marking, then replace it after verification with the original totals before renaming the Store. Sync each file and its parent directory. The constant `phase=compact` projects as `mark` to live readers. Progress never rewrites the marker and new SQLite `gc_intent.phase` values are null. | [`op.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/compact/op.rs), [`run.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/compact/run.rs) |
| Fresh file | The sealed Store's tables, then the rows, then its indexes and triggers; `journal_mode=OFF` and `synchronous=OFF` while loading, then WAL. The sealed file is attached `immutable=1` with a 256 MiB `mmap_size`. The build's connection has a 64 MiB page cache for the load and 8 MiB while the secondary indexes are built, and its temporary storage is files (`temp_store=FILE`): SQLite sorts an index's keys in memory only up to the cache size and then through runs in a temporary file, and a statement of the copy it answers from a temporary table (the history copies' `IN` lists, the `reach` union, a window's pack list) spills the same way, so nothing the build sorts or lists is held whole. Those files are SQLite's own, unnamed, in its temporary directory (`SQLITE_TMPDIR`, `TMPDIR`, `/var/tmp`, `/usr/tmp`, `/tmp`, then the working directory), not beside the Store and not in `peakTempBytes`; they are bounded by that directory's space, and by memory where it is a memory file system. In memory (the earlier `temp_store=MEMORY`) the index sorts of a Store of 426 thousand Commits held 34 MB at once, about 80 bytes a Commit, and a window of 375 thousand small packs about 4 bytes a pack; with files the same build holds 4 MB for the indexes and takes the same time (0.50 s against 0.47 s for the indexes), and one sort of the copy may hold up to the cache size (20 MB there) | [`build.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/compact/build.rs) |
| File size | macOS sizes the fresh file for the retained pack bytes before the load (one advisory `F_PREALLOCATE`, one `set_len`), because on APFS a page write that also moves the end of the file costs about four times one inside a sized file. The closed file is cut to the pages its header counts. Linux leaves the file to grow | [`space.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/compact/space.rs) |
| Pack copy | The table that holds the pack payload (`pack`, or `pack_unit` in the group-row layouts) is copied one window per statement: `WINDOW_BYTES` (64 MiB) of retained payload, ended early by a dead run longer than `GAP_BYTES` (8 MiB). No plan of windows is held: they are cut from the stream of pack lengths in pack order and each is copied as soon as it is cut. Every other table is one statement. When that table is `pack`, each window's rows are summed for `store_totals` (`stored`, `metadata`) right after the window is written, while its pages are in the build's cache: a pass over `pack` after the load reads one page per pack back from the file, spread over the whole file (22,729 page reads on a 4.9 GB Store of 38,666 packs; 65 ms with the file in memory, 11.9 s in one run under memory pressure). The verification still recomputes both sums from the closed file | [`window.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/compact/window.rs), [`build.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/compact/build.rs) |
| Stop watcher | A run with a stop flag starts a named thread (`layerfs-compact-stop-watch`) before the load; it interrupts the build's running statement once the flag is raised, and stops before the build returns. The interrupted statement is the stop's refusal (`Stopped`); any other failure of the build keeps its own class, stop or no stop. A thread the OS refuses loads nothing: the run answers the Store's `Capacity` (`persistence`) before its install and leaves no artifact beside the Store (layerfs-project#213; [`threads.rs`](../../../../api/crates/layerfs-api/tests/store/threads.rs) `thread_limit_a_compaction_whose_stop_watcher_did_not_start_is_refused`, Linux, non-root) | [`build.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/compact/build.rs) |
| Read-ahead | Before each window the sealed file's matching range is asked for once, through a second read-only descriptor: `F_RDADVISE` on macOS, `POSIX_FADV_WILLNEED` in 128 KiB steps on Linux. Without it a source that is not in memory is read one pack per device round trip. The range assumes packs lie in the file in id order; a hint only, so another layout loses the benefit and nothing else | [`window.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/compact/window.rs) |
| Locators | The mark never holds the locator table. It reads `object_location` once in key order, 512 rows a statement (`WHERE object_id > ? ORDER BY object_id LIMIT ?`), and keeps the last identity of every block: 32 bytes per 512 objects, in an array of which a fixed number of pages is in memory and the rest in a file (the mark's memory, below). An object's position in that order is its rank; what the walk reached is two bits per rank, in an array of the same kind. An identity is resolved by a binary search of the kept identities, which first tries the block of the identity before it and the block after that, and one read of its block, and the walk resolves each wave's identities in identity order, so the blocks are read forward, 16 at a time. A wave with fewer identities than one in 128 of the Store's objects (the retained roots, a Store whose kept set is small) reads no blocks: each identity is one statement on the table's own key that returns its row and counts the rows between it and the end of the block before, which is its rank. The same first pass counts each pack's located records and sorts the locators of the non-payload objects by pack for the walk. On a 4.9 GB Store of 1,693,320 objects a mark reads the table about five times (8.6 million rows and 4,516 single lookups, about 3 s of an 18 to 26 s mark) where one whole read took 1.5 to 2 s; a wave that reaches more identities than the table has leaf pages cannot do better than one forward pass | [`table.rs`](../../../../engine/crates/layerfs-persistence/src/gc/mark/table.rs), [`metadata/locations.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/metadata/locations.rs) |
| Pack lengths | The decision (dead bytes against a tenth of the stored bytes) and the copy's windows need every pack's length: `gc_pack_lengths`, 4,096 packs a statement in pack order, run inside the mark's transaction after the walk. Where a pack's payload is in its row (the `Monolithic` layout), that scan visits one table page per pack, 38,680 scattered pages on a 4.9 GB Store: about 2.5 s read cold before the mark, 0.1 to 0.9 s after the walk has read the same pages for the packs it reached. The run does not hold them as one entry a pack: they go to a list of bounded memory (65,536 packs, 1 MiB, in memory; past that the list writes sorted runs of 16 bytes a pack to an unnamed file beside the Store, counted in `peakTempBytes`), which gives the total, the retained bytes and the packs back in pack order as often as they are asked for | [`lengths.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/compact/lengths.rs), [`run.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/compact/run.rs), [`pack_lengths.sql`](../../../../engine/crates/layerfs-persistence/sql/sqlite/gc/mark/pack_lengths.sql) |
| Visited scratch | The mark hands the sink no objects while it walks; what it reached is the two bits it keeps for each rank. A `none` run writes no visited file. A `rebuild` writes `.lfs-rebuild-<scope>-<op>-<nonce>.visited` before the mark's transaction commits, in one transaction of its own: the locator blocks are read once more and each reached object goes to `visited` as it is met, so the rows arrive in identity order, and the retained packs go to `live_pack` in pack order from the mark's list of retained packs, read as a stream, 128 rows a statement; both tables are filled by appending and nothing is listed in memory. A `visited` row is the object's whole locator, as the mark read it with the writer lane held, and whether the walk reached it only as a delta base: the build writes the kept `object_location` rows from this table in one forward scan and looks nothing up in the sealed Store's (on a 4.9 GB Store of 1.5 million kept objects the copy went from 5.1 million page-cache lookups and 1.7 to 1.9 s to 0.7 million and about 1 s, and writing the wider rows took the sink about 0.4 s longer; on a Store of 3.0 million one-object packs the two together went from 5.8 s to 4.5 s), after checking that the fresh table has exactly the six locator columns. Writing one row per object during the walk put each row on a random page of the table and took about a third of a `none` run on a 4.9 GB Store. Either path reports as `peakTempBytes` at least the most the run's sort files held at one time, the mark's and the compaction's together (see the mark's memory below) | [`visit.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/compact/visit.rs) |
| Repack (accepted by the owner, [decision D6](https://github.com/Ephemeral-AI-Lab/layerfs-project/blob/fafdcc917d8069f6506472ba0f2931d058dfed9d/issues/layerfs-project/41/gc-42-decisions.md)) | A retained pack in which the mark found a record no reached object owns leaves `live_pack` before the pack copy and is written again after the `object_location` copy, from the kept locators in `repack_kept` (a table in the visited scratch, keyed by pack, group and record, read one pack at a time). The plan and its outcome are tables in the scratch as well, not lists in memory: `repack` names the planned packs with the dead bytes the mark found in each, and `rewritten` the packs written with their digest, length and record count, which the verification reads back in pack order through its own read-only connection. The pack keeps its id; its bytes are built by `layerfs-storage`, and its kept objects' locators move to their new group and record numbers. The report's `keptWaste` states the Store the rebuild installs, in all three parts, so a mark of that Store finds the same figures. The dead records of a pack written again leave `dead_in_retained_packs_bytes`. `delta_bases_bytes` charges a record kept only as a delta base the stored width a read of it pays, and a record in a compressed group pays the group's whole decoded length, which shrinks when the group is written again: each `repack_kept` row carries the mark's delta-base-only flag, and the rewrite takes the width of those records in the old pack off the mark's figure and adds their width in the new one, by the function the mark charges them with (on a 4.9 GB Store with 1,063 packs written again the mark's 16,364,922 became 8,263,626, the figure a mark of the rebuilt Store reports) | [`repack.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/compact/repack.rs) |
| Inode value blocks (accepted by the owner, [decision D7](https://github.com/Ephemeral-AI-Lab/layerfs-project/blob/fafdcc917d8069f6506472ba0f2931d058dfed9d/issues/layerfs-project/41/gc-42-decisions.md)) | The mark notes every ordinal its walk asks the Store for, which is every ordinal a read of a kept inode leaf can ask for. The mark keeps them as runs of consecutive ordinals in a list of bounded memory (8 bytes a run, sorted and joined when read). The build writes those runs to `live_ordinal` in the visited scratch and copies an `inode_value_block` row only when it holds one of them, whole and unchanged; `next_ordinal` does not move. The report's `inode_blocks_bytes` is then the bytes of the blocks the rebuilt Store holds | [`values.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/compact/values.rs), [`lists.rs`](../../../../engine/crates/layerfs-persistence/src/gc/spill/lists.rs) |
| Verification | One `immutable=1` reader of the fresh file. Its passes over the objects and the packs read their tables forward and need no cache; it has the build's 64 MiB cache (`CACHE_KIB`, which the build's connection has given back) for the foreign keys of the history tables, which are still SQLite's check, one lookup per key at random over those tables (a Store of 426 thousand Commits read 453 thousand pages for it through the default 2 MiB cache and 65 thousand through this one). The passes: the schema check, the pass by pack, one statement for the history row count, the logical sum and the foreign keys of every table but `object_location`, the inode value blocks, the live-heads digest and the tuple. The pass by pack is what checks that every locator's pack is in the file (`object_location` has that one foreign key, and the verification refuses a schema that gives it another). One plain scan of `object_location` counts the objects, sums their canonical lengths and puts every locator into a sorter of bounded memory (8 MiB held, 16 bytes an object in an unnamed file beside the Store past 524,288 objects, counted in `peakTempBytes`); read back they are in pack, group and record order. The `pack` rows are then read in pack order and each takes its locators off that stream: a locator whose pack the file does not hold is the foreign-key failure. SQLite's own check looks the pack row of every object up in object identity order, at random over the pack table's pages: with the earlier 64 MiB cache that was 224,418 page reads and 3.2 s on a 4.9 GB Store of 38,666 packs, and 2.4 million page reads and 4.9 s on a Store of 3.0 million packs, where the merge reads 53,584 and 108,582 pages for the whole verification (0.8 s and 1.0 s, against 4.3 s and 5.4 s). The same pass counts the packs and sums their stored and metadata bytes, and checks each pack the build wrote again: its stored bytes are read whole and hashed against its row and the build's digest, and its locators, which arrive in group and record order, must be exactly the records its own directories state. The `pack` rows are read one window at a time, by the same cut over the retained packs alone (the fresh file holds them in the order they were written), made again from the stream of pack lengths and not held: before a window's rows are read the file is asked for the window's range in one sequential request, when the window's packs average under 512 KiB. A pack's row is one page beside its payload, so read in one pass the rows of a file the kernel no longer holds cost one device round trip per pack (23,330 page reads on a 4.9 GB Store of 38,666 packs: 2.3 s with the file out of memory and 3.9 s as the build left it, against 0.7 s and 0.6 s window by window). The windows only place the read-ahead; the ranges read are consecutive and cover every pack identity, so the pass is one scan of the table. One ordered pass over the block keys requires every ordinal the mark read to be inside a staged block. The sealed file's tuple and digest are read back through one reader as well | [`verify.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/compact/verify.rs), [`staged.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/compact/staged.rs), [`values.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/compact/values.rs) |
| Synchronization | The op record is synchronized at each write, the fresh file before the rename and the directory after it | [`op.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/compact/op.rs), [`install.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/compact/install.rs) |
| Settle | After the rename and directory sync (and `install_fence` and `before_install_hook` under Store X and the writer lane), the run drops Store X and lets go of the writer lane together, removes its artifacts under the locked `.compact-op` marker, then takes the lane again for the one transaction that clears its admission intent and the `kept_node` rows in the installed Store. A writer waits at most 1 s for the write lock when it begins, so a settle that wrote beside one could still leave it `Busy`; the settle waits its turn instead. The op record is removed last. A definite failure before the rename clears the intent the same way under the run's own lane, and a stop asked before the seal takes that same path as a failure there does (D5): a refused seal hands it back, and a session another holder still shares is `Busy`, its lane released before that clone is dropped (the clone's close may be the last and waits for the lane). `clear_installed_mark` sets no busy handler | [`install.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/compact/install.rs) |

### The mark's reads

The mark walks every retained Commit's tree in waves, each in pack order.
A metadata object reached in the pack being walked (anything but a file
payload) is read in that same visit instead of waiting for the next wave: a
Commit's root, inode pages, directory pages, file states and extent pages
are written into one pack, so a pack is acquired once and not once per tree
level. File payloads and objects of other packs wait for the next wave,
where payload record headers are read a pack at a time
([`walk.rs`](../../../../engine/crates/layerfs-persistence/src/gc/mark/walk.rs),
`reach`).

The walk also meets many versions of the same pages and leaves. Two things
it has already read are kept for the length of one mark, so that the cost
follows the number of objects and not the number of times a later version
leans on an earlier one:

| Kept | Rule | Bound | Source |
| --- | --- | --- | --- |
| Rebuilt chain elements | A page or pooled leaf stored as a delta is rebuilt from its direct base when the walk's reader has already rebuilt and authenticated that base, instead of from its whole chain (up to eight records, programs and identity hashes deep). The kept element carries its chain's depth and charged bytes, so the depth cap and chain budgets refuse what they refused before. A base that has left the memo is read from its own pack again | `CHAIN_MEMO_BYTES` (32 MiB) | [`objects.rs`](../../../../engine/crates/layerfs-persistence/src/gc/mark/objects.rs), [`pool/memo.rs`](../../../../core/crates/layerfs-storage/src/encoding/pool/memo.rs) |
| Inode values | A read of `inode_value_block` decodes each block whole to answer one ordinal, so the mark keeps every value of the blocks it read, by runs of consecutive ordinals. A leaf of a later Commit names the ordinals of the values it did not change, and those are answered without a statement | `HELD_VALUES` (262,144 values, about 19 MiB), in two generations | [`values.rs`](../../../../engine/crates/layerfs-persistence/src/gc/mark/values.rs), [`metadata/values.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/metadata/values.rs) |

None of this changes what the mark keeps or verifies: the closure is the
same fixpoint in any order, a rebuilt page is still checked against the
identity its locator states, and a leaf's canonical bytes, values included,
are still hashed. On a 4.9 GB Store with 4,514 Commits (one sample, macOS)
the kept values and chain elements took the walk's pooled record reads from
674,209 to 175,199, its group decompressions from 3.09 GB to 0.43 GB, the
pack bodies it read to decode metadata from 1.29 GB to 0.40 GB and its
`inode_value_block` statements from 28,969 to 10,025 for 9,999 blocks.
Those figures are with a 16 MiB memo and one wave per tree level. Reading
a pack's metadata in one visit took the walk from eight waves to four and,
with the memo at 64 MiB, its pack acquisitions from 27,682 to 9,792 and its
group decompressions to 0.21 GB; in that order a page's base is met less
soon after it was rebuilt, so the pooled record reads are 209,480. A whole
mark went from 84,286 statements, 57,001 BLOB handles and 1.46 GB of BLOB
reads to 19,387, 11,479 and 0.33 GB.

### The mark's memory

A compaction's mark holds a fixed amount of memory, whatever the Store's
size: nothing on its heap grows with the objects the Store locates, the
packs it retains or its Commits
([`objects.rs`](../../../../engine/crates/layerfs-persistence/src/gc/mark/objects.rs)).
What grows with the Store is on disk, in unnamed files beside it. Nothing
the mark keeps is a table of locators, a set of identities, a bitmap, a
list of what it visited, a list of history nodes or a list of packs.

Every size below is stated for one budget, `BUDGET_BYTES` (256 MiB); the
sizes add up to less than it and are not all held at one time. A run has
no option for it. The run's sort space (`Space`) carries the budget and
every buffer and cache is its share of it (`Space::scaled`), down to a
least size of its own. Another budget changes sizes only: none selects
another way of working and none lets a set be held whole. The product
always runs with `BUDGET_BYTES`; `HistoryProvider::set_mark_budget` is
hidden and exists so that a test or a tool can run the same code with
every buffer at a fraction of its size.

| Held | Size under the budget | Least | Source |
| --- | --- | --- | --- |
| Block identities | 4 MiB of pages (the blocks of 67 million objects); the array is 32 bytes per 512 located objects, in a file | one page | [`table.rs`](../../../../engine/crates/layerfs-persistence/src/gc/mark/table.rs), [`paged.rs`](../../../../engine/crates/layerfs-persistence/src/gc/mark/paged.rs) |
| Reached as a logical reference, reached as a delta base | 8 MiB of pages (33.5 million objects); the array is two bits an object, in a file | one page | same |
| Read-ahead of locator blocks | 16 blocks of 512 rows | the same | [`table.rs`](../../../../engine/crates/layerfs-persistence/src/gc/mark/table.rs) |
| Sorters | one buffer each, allocated once at its size, and as much again in windows while its runs are merged: reached identities awaiting their locator 8 MiB, the next wave's locators 8 MiB, reached records for kept waste 4 MiB, the non-payload inventory 4 MiB, located records per pack 4 MiB, group layouts 4 MiB, body reads 1 MiB, objects first reached as a delta base 1 MiB, retained packs 1 MiB, runs of inode value ordinals 1 MiB, history nodes still to follow 1 MiB twice, partly dead packs 256 KiB | 32 KiB each | [`sort.rs`](../../../../engine/crates/layerfs-persistence/src/storage/spill/sort.rs), [`records.rs`](../../../../engine/crates/layerfs-persistence/src/gc/spill/records.rs), [`lists.rs`](../../../../engine/crates/layerfs-persistence/src/gc/spill/lists.rs) |
| A sorter's runs | 16 bytes a run, at most as many runs a level as the sorter merges at a time (128 for 8 MiB), one level for each such factor of items: three levels of an 8 MiB sorter are 16 TiB of items | two runs a level | [`sort.rs`](../../../../engine/crates/layerfs-persistence/src/storage/spill/sort.rs) |
| The non-payload inventory, once sorted | one sealed run in pack order and at most 65,536 pack ids (512 KiB): the id of every 128th row, and of every 256th, 512th and so on once those are that many; a pack's rows are found by that index and read through one 64 KiB window | 16 ids | same |
| The pack being walked | its non-payload objects' locators and the headers of at most 256 payload packs or 16,384 rows; bounded by the pack format (256 groups of 8,191 records), not by the Store | 64 rows | [`walk.rs`](../../../../engine/crates/layerfs-persistence/src/gc/mark/walk.rs) |
| Kept-waste round | the reached records of at most 4,096 retained packs, 256 packs whose directory is still unread or 262,144 records | 16 packs, 1,024 records | [`waste.rs`](../../../../engine/crates/layerfs-persistence/src/gc/mark/waste.rs) |
| Chain memo, inode values | 32 MiB and 262,144 values (about 19 MiB), as above | 64 KiB, 512 values | |
| History | one page of 1,024 `kept_node` rows, one batch of 256 nodes and its statement's rows (at most 8,192) | the same | [`history.rs`](../../../../engine/crates/layerfs-persistence/src/gc/mark/history.rs) |
| The Store's connection and pack reader | a 2 MiB page cache; 2 MiB of pack bodies and one pack larger than that, bounded by the pack format | the same | [`cache.rs`](../../../../core/crates/layerfs-storage/src/pack/cache.rs) |
| The compaction around the mark | pack lengths 1 MiB and the verification's locators by pack 8 MiB (sorters); the build's page cache 64 MiB for the load and 8 MiB for the indexes; the verification's page cache 64 MiB. The sealed file's 256 MiB mapping is SQLite's and is pages of the file, not heap | 32 KiB a sorter, 512 KiB a page cache; the mapping does not change | [`build.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/compact/build.rs), [`staged.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/compact/staged.rs), [`lengths.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/compact/lengths.rs) |

The two arrays that are as long as the Store has objects are paged
([`paged.rs`](../../../../engine/crates/layerfs-persistence/src/gc/mark/paged.rs)):
a fixed number of 4 KiB pages in memory and the rest in an unnamed file of
the sort space, read with `read` and `write`, never mapped. A page lives in
the one slot its number selects, so an array that fits its pages never
touches the file (up to 33.5 million objects for the bits and 67 million
for the block identities), a pass in rank order reads and writes each page
once, and nothing is searched or aged. A changed page is written when
another takes its slot. Most of the mark's reads of both arrays are in rank
order: a wave's identities are resolved in identity order, and the passes
that list what was reached run forward. The reads that are not are the
metadata objects of the pack being walked, which are noted as they are
read.

The retained packs and the inode value ordinals the walk read are lists,
not bitmaps. Pack ids and ordinals are reserved in ranges and most of a
range is never used (a 4.9 GB Store of 38,680 packs has ids up to
18,944,001), so a bitmap by pages of numbers held about 61 bytes a
retained pack. The retained packs are met in pack order by the kept-waste
pass and go to a list of 8 bytes a pack; the ordinals go to a list of runs
of consecutive ordinals, 8 bytes a run, which is sorted and joined when it
is read. Both are sorters: 1 MiB in memory and runs in a file past that.

The bytes of the objects kept only as delta bases are summed without a
second set either. An object first reached as a delta base goes to a
sorter with its rank and stored width (11 bytes); after the walk that
stream is read in rank order beside the bits, and an object whose bits
still say delta base only is charged.

The history closure is not one recursive statement on SQLite. Temporary
storage is process memory here (`temp_store=2`), and the one statement
held its edge table, an automatic index over it and the closure itself:
about 300 bytes a Commit, 390 MB at 454 thousand Commits. The mark seeds
`kept_node` with the live LayerStacks, their Layers and the live Branches
(`kept_node_seed`), then follows the edges of at most 256 kept nodes a
statement (`kept_node_expand`), which inserts what it finds and stops after
8,192 rows. A statement that stopped there may have left nodes unfollowed,
so its rows and its batch are followed again; one that did not leaves
nothing. The nodes still to follow wait in a sorter. Edges are followed by
each table's primary key, so no statement scans or sorts. The retained
roots, the live heads and the report's history are then read from
`kept_node` and the catalog a page at a time. The closure took 12.7 s in
1,794 statements for 454 thousand Commits where the one statement took
7.1 s: every node of a long chain is followed twice. A mark that lists what
it kept (`HistoryProvider::mark`) still returns every node and object, and
lists the retained packs, the partly dead packs and the ordinal runs
(`KeptObjects::list`); a compaction's mark returns counts, the two lists as
streams (`retained_packs`, `inode_ordinal_runs`), the stream of partly dead
packs (`each_partly_dead`) and the kept waste. The compaction reads those
streams and lists nothing: the pack copy and the verification cut their
windows from the stream of retained packs beside the stream of pack
lengths, the retained bytes are summed the same way, the inode value blocks
are planned and checked from the ordinal runs, and the repack plan is
written from the stream of partly dead packs. The compaction's own sorters
(the pack lengths, the verification's locators by pack) share the mark's
sort space, so one count and one budget cover both.

A sorter that fills sorts and folds what it holds and writes it as one
sorted run to a file in the Store's directory. Its buffer is allocated once
at its bound, so what it may hold is what it has allocated. Runs are kept
in levels. When a level holds as many runs as the sorter merges at a time
(its buffer in 64 KiB windows: 128 for 8 MiB, 16 for 1 MiB, never fewer
than two), they are merged into one run of the level above and the level's
file is emptied; a read first merges the lowest levels until at most twice
that many runs are left. A merge therefore never reads a run through less
than half a 64 KiB window, however many items were added (a quarter of its
buffer for a sorter at its least size), where one level of runs divides
the same memory among all of them: 2,600 runs of an 8 MiB sorter would be
read through 3 KiB each. While a level is merged, its runs and the merged
run exist together, so a sorter's files hold up to twice its items for
that time.

The files have no name: Linux opens them with `O_TMPFILE`, and
where that is not available (macOS, a file system without it) a file is
created as `.layerfs-mark-<pid>-<random>-<n>` and unlinked at once. A mark
killed between those two steps leaves that name; the next mark that needs
a sort file removes every `.layerfs-mark-*` name in the directory first, so
the Store's own mark cleans up and no other caller has to. The files hold
fixed-width records in the widths the Store's limits allow (33 bytes an
identity awaiting its locator, 54 a located row, 16 a reached record, 22 a
group layout), and the pages of the two arrays. The mark counts what they
hold together, so `peakTempBytes` is the most the mark's and the
compaction's files held at one time. A directory the mark may not write to
fails the mark as refused I/O (`ContinuityUnavailable`, the class a
read-only Store reports); a full disk, quota or file-size limit fails it as
`Capacity("disk space")`; any other error is `Integrity`. Nothing is left
behind in any of them.

A wave's reached identities are sorted by identity and resolved in one
forward pass over the locator blocks; the located rows are sorted by pack,
group and record and walked a run of packs at a time. A metadata object of
the pack being walked is still read in the same visit. A delta base that is
not in the pack being walked is found by one point lookup in
`object_location`'s own key. Kept waste is attributed by merging three
pack-ordered streams: the located counts, the reached records and the
group layouts the walk saw.

One sample each, macOS, a 4.9 GB Store of 1,693,320 located objects,
38,680 packs and 4,514 Commits. Peak memory footprint of the whole run:

| Run | Budget 256 MiB | Budget 1.28 MiB (one 200th) |
| --- | --- | --- |
| `none` compaction | 171 MB, sort files 107.6 MB | 32 MB, sort files 138.2 MB |
| `rebuild` (1,528,899 objects kept, 1,063 packs written again) | 205 MB | 32 MB |

Both `none` runs wrote the same report apart from `peakTempBytes`, and the
two rebuilt files are the same bytes apart from the time of the mark. With
one 200th of the budget every buffer stands to this Store as the product's
buffers stand to a Store of 200 times its objects, except the chain memo
and the inode values, which then hold too little for a history of this
depth: that run makes 461 thousand statements where the product's makes
172 thousand, and takes 31 s against 18 s.

The same mark, listing what it kept, with the budget cut down (the peak
includes the list of 1.5 million objects it returns):

| Budget | Pages asked for | Not held | Read from the file | Written | Sort files |
| --- | --- | --- | --- | --- | --- |
| 256 MiB | 7,721,502 | 130 | 0 | 0 | 107.6 MB |
| one 10th | the same | 130 | 0 | 0 | 130.1 MB |
| one 50th | the same | 114,324 | 114,194 | 113,634 | 137.2 MB |
| one 200th | the same | 169,107 (2.2%) | 168,977 | 166,835 | 138.2 MB |
| one 4,096th (the least) | the same | 224,937 (2.9%) | 224,807 | 182,790 | 131.5 MB |

The sort files hold 64 bytes a located object at the most while no sorter
has runs enough to merge a level, and up to 82 bytes once they do. The mark
that held its lists peaked at 187 MB on this Store and 390 MB with 450
thousand more Commits; the mark that held the locator table and the visited
set in memory peaked at 1.73 GB.

## Heads

| Function | Returns | Source |
| --- | --- | --- |
| `read_heads(path)` | Sorted lines `stack <name> <head_layer_id>` and `branch <project> <name> <base_layer_id> <head_commit_id or ->`, and for a project with a `path_removed` marker `visibility <name> <digest>`; live rows only, lowercase hex | [`heads.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/lifecycle/heads.rs) |
| `heads_digest(path)` | sha256 of those lines, each ending in `\n` | same |
| `lost(store, file)` | What the copy `file` lacks of what `store` holds: live projects, Branches and Commits, removals, hidden paths; the first 5 found (`Losses::NAMED`) and the count of all | [`lost.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/lifecycle/lost.rs) |

`read_heads` opens its own read-write but `query_only` connection, because
SQLite cannot open a WAL file read-only without a `-shm`. Its close may be
SQLite's last, which checkpoints and removes `-wal`/`-shm`, so it holds the
writer lane from before the open to after the close, as a writable session
does (#776 C3, C4). It waits for the lane like any writer; a Store busy once
the lane is held is reported, never retried. The lines change exactly when
history changes or a project hides a path, so the digest identifies a backup
copy ([Control: Backups](../../control/backups/README.md)). A hidden path
(`project.hide_path`) moves no head: its project's `visibility` line is the
sha256 of its marker rows (`path_key`, `path`, `frontier_serial`,
`removed_ms`, in `path_key` order), hashed as one statement streams them, so
the read gathers no marker. A project without a marker has no `visibility`
line, and a marker is never removed, so a Store whose projects hide nothing
keeps the digest a link recorded without these lines. All three reads are
filtered by the same §4.2 markers the catalog uses: a row named by
`branch_retired` leaves no `branch` line, and a row named by
`layer_stack_retired` leaves neither its `stack` line nor its Branches'
lines nor its `visibility` line. A soft removal is a marker, not a delete, so
the base rows can still be present while the backup digest already names the
visible history; `visibility_guard` scans inline SQL in `src` too, which is
what holds `heads.rs` to that filter.

## Objects

On `GroupRows` and `GroupRowsIndexed` (`user_version` 97–98, or 103–104 with acquisition tables) a pack is a `control` row plus one `pack_unit` row per
group, so a selected group is read without the rest of the pack. Publication
writes the pack (or its control and unit rows), `object_location ... ON
CONFLICT DO NOTHING RETURNING`, `store_totals` when bytes were added (the
same `UPDATE` probes each delta base the publication did not insert and refuses
the publication when one is not stored: its row was removed from outside while
a Save remembered it),
`inode_value_block` only where no stored block overlaps, the released ordinal
tail (since #768 the tail past the 128 ordinals a keeping Storage handle
keeps for its next Save; a publication of the kept ordinals alone, `BEGIN
IMMEDIATE`, the conditional `UPDATE store_policy`, `COMMIT`, returns them
before the handle's orderly drop; the measured burn per Commit is in the
physical-storage reservation row) and the signature upserts, in one write transaction
([`objects/publish.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/objects/publish.rs),
[`publish.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/objects/publish.rs),
[`units.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/objects/units.rs)).

A mark learns a payload record's delta base and stored width from the record's
first bytes, through one BLOB handle moved from pack to pack
([`objects/read.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/objects/read.rs),
[`edges.rs`](../../../../engine/crates/layerfs-persistence/src/gc/mark/edges.rs)).
On the one-row layout a body past its row's page is a chain of 4 KiB pages
that SQLite reads one page at a time. Two wanted ranges no more than
`RANGE_FILL_BYTES` (16 KiB) apart are therefore read as one, and a group whose
wanted records lie that close on average is read whole. Skipping a page
between two headers saves that page and ends the run of consecutive reads the
operating system reads ahead of, so the next header waits for the device on
its own. Measured on a 4.9 GB Store whose chunk records average 3.9 KB, about
one header per page (macOS, one sample, both arms run at once): the header
reads of one mark took 28.4 s reading headers only and 13.4 s reading through,
from a file not in memory; 0.70 s and 0.85 s from memory. BLOB reads fell from
1,556,579 to 256,704 and BLOB bytes rose from 1.46 GB to 5.92 GB. A gap wider
than the fill is still skipped, so a pack of large records costs its headers
only. The group-row layouts and PostgreSQL ask for exact ranges
(`Mechanics::pack_range_fill` is 0): there every byte read is a byte
transferred.

A similar whole file's ring proposal that its own Save has not published is
tried before anything is published, and published only with its preparation
wave (#810, [encoding](../../core/physical-storage/encoding.md)): a
Save of 1,000 tiny near-identical files used to run one write transaction and
write one pack per file. Measured at e11d8c8d0f (one sample per cell): B6e's
statements 4,724 → 1,052 and packs 605 → 3, B6n's 3,971 → 65 and 552 → 4,
B1's 7,077 → 2,588 and 662 → 134, with the same records, roots and depths
([PostgreSQL](postgresql.md#similar-files-publish-once-per-wave)).

## Commit reads

A Commit's construction reads the base root pages of the directories it
rewrites 256 to a demand and the remembered directories' new roots in one
demand (#810 F3, [Construction](../commit/construction.md#base-directory-reads-810-f3)),
so each such demand is one locator statement for all its objects instead of
one per directory: the "delete `node_modules`" shape (B2) runs 332
statements instead of 1,732, with the same roots and stored bytes.

## Fused Commit

A Workspace Commit over its bound head is one `BEGIN IMMEDIATE` transaction
under the writer lock (#768 stage 2, `Committer`,
[`graph/fused.rs`](../../../../engine/crates/layerfs-persistence/src/history/graph/fused.rs)):
the Save's held last publication (`backend::publish::run`, the same
statements as a publication on its own), the binding hints
(`hints::record`) and `commit_branch`, exactly as they run apart. A lost
object identity in the publication, a moved head (`HeadMoved`) or an
`UpToDate` answer rolls the transaction back and is `Fused::Race`: nothing
was written, and the Store service publishes the tail and the hints on
their own and continues on the separate path, once. Any other refusal is
the Commit's own (`Conflict` for a missing or moved epoch, `Busy` for the
lane), with no fallback; its Save's unused ids go back to the handle and
its ordinals to the Store, as on PostgreSQL. Before the transaction the tail is checked against
SQLite's publication bound (`TRANSACTION_CANONICAL_BYTES_LIMIT`, 4 MiB − 1),
the unit layout and the file system's headroom, as a publication on its own
is; one that does not fit is `Fused::Overflow`, and the tail and the hints
are published first. The held publication is served to the Commit's own
reads from the batch itself, as on PostgreSQL
([Fused Commit](postgresql.md#fused-commit)). An identical Commit identity
follows `commit_branch`'s own rule on both paths (it reuses the verified
row; PostgreSQL's message refuses it as a race and the separate path makes
the Commit at a new time), and a retired or missing bound Branch is
`Missing(Branch)` (on PostgreSQL a race, then `Context("bound Branch is
absent")`); neither is reachable while the Workspace is mounted. `mount_round_trips.rs` pins the second one-file
Commit of a mounted Workspace at 16 statements in 1 transaction (28 in 5
before) and the first at 35 in 5 (46 in 9); `fused_commit.rs` checks one
transaction per Commit and that each race and the epoch refusal wrote
nothing. Not tested on SQLite: `Busy` from another process's writer lock
and an epoch change during the transaction (the writer lock excludes it).

A Commit's Workspace reader opens the changed base files of one captured
inode page together and reads nothing for a file whose bytes the capture
left (#810 F5, [Construction](../commit/construction.md#base-files-of-one-inode-page-810-f5)):
on the kit's C4 shape (1,000 edits) its statements went from 726 to 1, on
C3 (1,000 `chmod`/`touch`) from 318 to 0, with the same roots and stored bytes
(`commit_batched_base_files.rs` pins the demands and roots on both backends).

### Commit reads before the publication (#810)

The reads a Commit makes before its transaction are batched the same way on
both backends ([PostgreSQL: Commit reads before the lane](postgresql.md#commit-reads-before-the-lane-810)):
the binding hints read the changed directories a window at a time, one
difference walk serves the logical count and the hints, the walk's
read-ahead sees past the other side's unopened pages, and the Save rebuilds
the inode leaves of a demand (and selection's base leaves) a window at a
time with one value lookup each. On SQLite a lookup is a statement, not a
round trip; what it saves is statements and decoding the same pages twice:
C4 6,138 -> 1,725 statements, C4s4 31,822 -> 9,585, C1 652 -> 253 (shape
kit, 2026-11-26), every root and Save outcome identical. The same bounded changed-directory
retention and streamed traversal apply on SQLite.

## Acquisition

`AcquisitionProvider` gives Project Init indexed working tables in the same
file, so a native directory is imported in bounded windows. Each unit is one
transaction or one read snapshot on the shared session; a released or foreign
operation is refused first. A Store created without the tables refuses every
unit ([`acquisition/`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/acquisition)).
The import algorithm is in [Project Init](../project-init/README.md).

A wide directory's `place_children` unit runs the same set-window placement
as PostgreSQL ([Acquisition](postgresql.md#acquisition), #818 I2b; the window
rule and decoding are shared in
[`placement.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/acquisition/placement.rs)),
over fixed 32-row inputs as entry and root windows use: per window one
dependency check (`placement_dependencies.sql`), one multi-row upsert of the
bound children (`bind_host_files.sql`) and one multi-row update
(`place_children.sql`) that finds its rows by `name IN (input)`, one
primary-key probe per child (an `UPDATE … FROM` join let the planner scan
every child of the parent per window instead). The input's columns cannot be
returned, so a placed row is matched to its child by its new position and a
binding by its identity. One-child windows and dependent children run the per-row
`bind_host_file.sql` and `place_entry.sql`
([`placement.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/acquisition/placement.rs)).
A flat directory of 10,000 files places in about 940 statements instead of
20,000.

The session's epoch (the identity of its first operation, which later
operations reuse) is read without a lock, so a live owner's unit never waits
on, or is refused by, a `begin` that waits for another process's lane. Only
while the epoch is still zero does a `begin` hold a mutex across its
transaction, so two first `begin`s cannot both claim one: the second waits
and reuses the first's. `abandoned` and `discard_abandoned` wait for such a
first `begin` too, so its new operation is never taken for an abandoned one
([`epoch.rs`](../../../../engine/crates/layerfs-persistence/src/acquisition/epoch.rs),
shared with PostgreSQL). Only Project Init begins operations in production,
from one thread.

## Merge records

A merge's records never reach the Store file on either engine: they stay in
the merging process in a private index that grows on demand ([Store: merge records](README.md#merge-records)). The `merge_operation`
and `merge_record` tables stay in the schema until the next Store format
step drops them, with this sweep, the doctor's check and compaction's checks.

| Rule | Value | Source |
| --- | --- | --- |
| No writes | No merge writes `merge_operation` or `merge_record` | [`merge_records.rs`](../../../../engine/crates/layerfs-persistence/src/storage/spill/merge_records.rs) |
| Lease sweep | `MERGE_LEASE` 600 s; a writable open removes rows an older process's merge left, so they never block compaction | [`merge_records.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/merge_records.rs) |

## Related

- [Store](README.md): the seam, admission, history calls and errors.
- [PostgreSQL](postgresql.md): the same rows on the other engine.
- [Diagnostics](diagnostics.md): auditing a SQLite Store.
- [Project Init](../project-init/README.md): who creates and seals a Store.
- [Control: Backups](../../control/backups/README.md): who uses `snapshot`, `heads_digest` and `lost`.

## Format upgrade

`upgrade_sqlite` (#804 §5.1) brings an older Store to the latest format in
place ([`backend/sqlite/upgrade/`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/upgrade)).
This release ships no SQLite step: schema 5 is the format LayerFS 2.0.0 wrote,
so a Store of 2.0.0 or later answers `current`, unchanged. Schemas 2 to 4 were
written before LayerFS 2.0.0: the run refuses them, with the words their open
is refused with, which name [an earlier release that upgrades
them](README.md#a-store-written-before-layerfs-200).
The run below stays for the next step; the crate's tests take it through
a small step of their own
([`tests/support/small_step.rs`](../../../../engine/crates/layerfs-persistence/tests/support/small_step.rs)).
A raw format probe and an upgrade in one process must not overlap on the
same file. Closing a second descriptor releases POSIX locks held by the
process on that inode. Both paths register the device and inode before
opening the file and return `Busy` on conflict. The registry mutex protects
only registration and removal. Concurrent probes and other Stores proceed
independently. Normal workspace execution and Commit do not use this registry.

The upgrade opens one raw connection (DEFENSIVE off, `busy_timeout=0`), sets
`locking_mode=EXCLUSIVE` before the first read, then the Normal profile's
`synchronous=NORMAL`, `checkpoint_fullfsync=1` and `wal_autocheckpoint=0`.

| Phase | What runs | Refusal |
| --- | --- | --- |
| (before) | after the pre-check stop test, `Lifetime::store_exclusive` takes Store X on `<db>.lock` (one `LOCK_EX|LOCK_NB` attempt) and `reclaim_scoped` unlinks exact child side files; Store X is held until the function returns, including `current`, refusals and post-COMMIT confirmation; then `Access::enter(path, true)` (unchanged raw evidence registry, refusing overlap with raw format probes); then the first read takes SQLite's exclusive file lock, `Writer::try_acquire`, and the cancel watcher thread admitted before the transaction | Store X contention `Busy` maps to `InUse`, `Unsupported` to `Unsupported`, side-name `Conflict` to `Busy`, side-file I/O error to `Failed`; registry conflict `Busy` (`UpgradeError::Busy` via `Access` as before); `InUse`; a watcher thread the OS refused: `Failed` naming it, the Store not changed |
| `check` | `BEGIN IMMEDIATE`; `application_id` and `user_version` classified (a format with a step is upgraded, 5 answers `current` with no write, anything else `Unsupported` by name, a newer one said as newer); every provably dead `gc_intent` row settled with the GC admission's judgment (another boot of this machine, or a vanished, ended or reused pid in this PID namespace, or this kernel on macOS; a pid this process may not read proves nothing; an uncertain row, or one this build cannot decode, is never settled and refuses `Busy` by its op), rolled back with a refusal (#300); the before values: compaction's Commit tuple, the live-heads digest, the Commit count, `page_count`, `freelist_count` | `Unsupported`, `Busy` |
| `convert` | the chain: each step recognizes the Store exactly (the recorded source and definition, and each live row) and applies its statements | `Unsupported`, `Failed` |
| `verify` | §7 on the same transaction: before values unchanged; the live rows equal the rows the chain says its steps leave; the open-time checks (`schema::check`, the `history_meta` and `store_policy` comparison against this build's source); `quick_check` of `sqlite_schema`, `history_meta` and `store_policy`; no page freed | `Failed` naming the check |
| `commit` | the cancel watcher stops (the commit path sets its stop flag under the lock the watcher holds around each `interrupt()`, and SQLite clears an earlier interrupt when the next statement starts, so `COMMIT` cannot be interrupted); `COMMIT` (refused with the transaction still open: rolled back, `Failed`; otherwise uncertain: `Unknown`); `wal_checkpoint(TRUNCATE)`; close; release the lane; a `-wal` left, or a `-shm` that was not there before the run (the exclusive connection keeps its WAL index in heap memory and never opens one, so a `-shm` a read-only session left is not the run's); `open_borrowed` read-only and diagnostic opens borrowing `Some(store_x.clone())` (`writable=false`, `diagnostic=false/true`; `open_borrowed` takes `Option<Arc<Lifetime>>` so one opener serves optional-X callers too) with this build, before `store_x` drops | after COMMIT only warnings |

Any failure or panic before COMMIT stops and joins the cancel watcher (via `Drop` guard inside the scope), rolls back, closes the connection (never reused after a `writable_schema` change) and releases the Writer lane in that order (`Cleanup` guard). A cancel flag set before `commit` interrupts the running statement through the connection's interrupt handle and answers `Cancelled`; from `commit` on it is not read.
A test-only failpoint (`UpgradeRequest::failpoint`, statement `n` counted
from `BEGIN` to `COMMIT`) stops the run, and
with `LAYERFS_UPGRADE_CRASH_GATE` naming a Unix socket reports there and
blocks until the harness kills the process, as compaction's crash gate does.
With the test-only `store-fault` feature the run also has four stage
boundaries (`store.upgrade:AfterCheck`, `AfterConvert`, `AfterVerify`, the
last stop check before `commit`, and `AfterCommit`;
[`fault.rs`](../../../../engine/crates/layerfs-persistence/src/backend/fault.rs)
`stage`), the same gate as `layerfs-store`'s `admin/stage.rs`. The `stage_stop`
cases that parked `layerfs store upgrade` there needed a Store to convert and
went with the last SQLite step; the next step brings them back.

Format probes have two distinct answer shapes:
- **Doctor's format evidence** (`formats::sqlite_evidence`, re-exported as `sqlite_format` by
  `layerfs-inspect/src/doctor/probe/store/schema.rs` and fed to `with_format`; backed by
  `diagnostic::format_evidence` / `upgrade::sqlite_format_evidence` -> `evidence`): on `Ok(evidence)`
  after non-exclusive `Access` and `read_header` succeed it emits
  `{ version, latest, status, raw, variant }` (`raw` is `user_version`); `variant` names the variant
  read on an immutable connection when the WAL holds no committed frame, else on a read-only
  connection that sees the WAL. On `Err` (for example `Access` refused `UpgradeError::Busy` under a
  same-process exclusive `Access` holder, or `read_header` failed on an absent/unreadable file) it
  emits only `{ error }` (`raw`/`variant` absent). `recorded_variant` runs only for a recognized
  schema header and wraps only its SQLite connection in Store S (`Lifetime::existing_store_shared`,
  `LOCK_SH|LOCK_NB` on a fresh description, released after the connection closes — ordinary Store S
  holders coexist). Failure to take that S (contention against Store X during `upgrade` or `compact`
  rebuild, side-file refusal, or `nlink != 1` multi-link `check_database` refusal) or failure of its
  `wal_committed`/SQLite open/recognize read returns `None`, so `variant` is `null` inside an `Ok`
  evidence map with no `error` field, while `raw` and header fields stay reported unchanged.
- **`store get --with format` / `store list --with format`** (`formats.rs` `of` -> `sqlite_file` ->
  `sqlite_format(path)`, which keeps only `evidence.format`): answers `section` as
  `{ version, latest, status, fix }` on `Ok(format)` — it never emits `raw`, `variant` or `error` — and
  `unknown(latest)` as `{ version: null, latest, status: "unknown", fix: null }` on `Err(_)` (including
  `Access` `Busy` or a missing Store file) or an unreadable worker. `recorded_variant` returning `None`
  still yields `Ok(format)` and does not turn this section into `unknown`.
([`upgrade/run.rs`](../../../../engine/crates/layerfs-persistence/src/backend/sqlite/upgrade/run.rs),
[`formats.rs`](../../../../control/crates/layerfs-store/src/admin/status/formats.rs),
[`diagnostic.rs`](../../../../control/crates/layerfs-store/src/backend/sqlite/diagnostic.rs)).

## Mount admission counts (#862)

Measured by `mount::round_trips` and `postgresql_gc::sessions`:

| Operation | Writer (statements / tx) | Notes |
| --- | --- | --- |
| Mount registration (`gc_register`) | `3 / 1` (was `5 / 1`) | Clean Branch mounts run one conditional `INSERT … SELECT … WHERE EXISTS (branch) AND NOT EXISTS (conflicts)` (`sql/sqlite/gc/intent/mount_insert.sql`) inside `BEGIN IMMEDIATE`; any conflict, missing Branch, dead owner to settle, or existing `op_id` falls through inside the same transaction. The conflicts are live Init, removal and compaction rows (`gc_intent_ops_branch`); a merge or publish row is none, so a mount, and a file call's private bind, is admitted while another Branch publishes. |
| Mount release (`gc_release`) | `3 / 1` | `BEGIN IMMEDIATE`, `DELETE … RETURNING`, `COMMIT`. Accepted floor: every SQLite write runs inside a directory-flocked, file-identity-checked `BEGIN IMMEDIATE` transaction. A release refused `Busy` ran nothing and still answers `Busy`; its row is then an orphan of this Store handle (`HistoryProvider::orphans`), which the handle's next history write deletes inside its own transaction, one `DELETE` more, before it admits anything (#1415). Until then the row holds its scope for every handle. A handle that closes without another history write forgets the orphan: the row then holds its scope until its owner's process ends, which leaves a dead owner the next admission settles. A release whose outcome is unknown is never an orphan. |
| `Store::bind` pooled readers | `46 / 4` (first), `6 / 2` (repeated) | Readers are lent per demand from the daemon-wide pool (`POOL_CAP` = 8; `POOL_MIN` = 2 idle kept after last close) and mount opens none itself; the first pool reader pays its `open_read_only` profile/schema check plus the root's first content reads (`[0, 0, 46, 4]`), and a repeated mount borrows the pooled reader kept idle across unmount so `KeptReads` answers the root's content reads and only the snapshot and removal markers run (`[0, 0, 6, 2]`; [`round_trips.rs`](../../../../engine/crates/layerfs-store-service/tests/mount/round_trips.rs)). Pooled idle connections keep `-wal`/`-shm` open until trimmed or closed; they are closed and dropped before the deferred SQLite writer so last-close WAL checkpoint and cleanup still run when `Store` drops (field order keeps `readers` ahead of `sqlite_writer`, [`handle.rs`](../../../../engine/crates/layerfs-store-service/src/store/handle.rs)). |

`Storage::publish`, and a history write without a label, never read `gc_intent`, enforced by runtime and static contract tests. A held write (layerfs-project#471) first reads its own label, by its key, inside its `BEGIN IMMEDIATE` transaction: one statement more ([one label check](postgresql.md#one-label-check-layerfs-project471)).

### GC admission refusal

SQLite's single writer excludes a competing change between deciding that an
intent is dead and deleting it. If a write rolls back after reaching GC
admission, a separate bounded sweep re-reads the conflicts and can commit
proven-dead intent deletions. This applies to a refused compaction mark, too.
A successful `none` compaction still rolls back its mark without running the
sweep. See [sweep.rs](../../../../engine/crates/layerfs-persistence/src/gc/admission/sweep.rs).

On SQLite, mount and removal admission also coordinate cooperating processes through Project/Branch side-file
`flock`s in `gc/admission/sqlite.rs` ([`sqlite.rs`](../../../../engine/crates/layerfs-persistence/src/gc/admission/sqlite.rs),
[`mount.rs`](../../../../engine/crates/layerfs-persistence/src/gc/admission/mount.rs),
[`removal.rs`](../../../../engine/crates/layerfs-persistence/src/gc/admission/removal.rs),
[`authority.rs`](../../../../engine/crates/layerfs-persistence/src/gc/admission/authority.rs)):
- `ScopeDesc::of_intent` mirrors the shared/exclusive mode of `advisory_keys` (Branch mount: Project S + Branch S; Branch removal:
  Project S + Branch X; Project scope: Project S or Project X by intent kind; Store scope: no child lock). `project` or `branch`
  ids that fail tag/width validation produce no child guard rather than a SQL verdict change.
- `register_guard` acquires child flocks outside the table mutex and before the SQL write (sibling Branch S holders coexist;
  sibling Branch S and unrelated scopes never self-block across OFDs), then under the `gc_locks` mutex inspects `map` by
  `op_id`: an active entry (`!e.orphaned`) is skipped (`Ok(None)`), while an absent key or an `orphaned` entry is replaced by a
  fresh `Entry` with a fresh monotonic `token`, `orphaned: false` and `replaced: Option<Box<Entry>>` storing the replaced
  `orphaned` entry inside `LockTable` (`None` when no entry was replaced). It returns `Registration { locks, op_id, token, keep }`
  before `provider.write`. On child `LifetimeError::Busy` (or a non-SQLite provider or an active entry) it returns `Ok(None)` so
  the call runs the unchanged legacy `provider.write` admission SQL and its legacy sweep, keeping `MountsActive`, `Busy`,
  `Unresolved` and `BusyOp` verdicts and holder details byte-identical.
- `removal_guard` borrows the active entry for `op_id` when `op_id` is present in `gc_locks` and its `ScopeDesc` matches
  `expected`; when `op_id` is present with a mismatched `ScopeDesc`, it returns `Ok(None)` (taking no temporary guard, so
  legacy SQL admission runs without a new guard). Only when `op_id` is absent from `gc_locks` does it attempt a fresh
  temporary guard for the marker transaction (`Ok(None)` on `Busy`); `_physical` stays in scope across the removal
  transaction. `authority::release` passes its captured `token` to `sqlite::release` after `provider.write(release_in)`
  returns `Ok`: `sqlite::release` returns immediately on `token == None` and, on `Some(token)`, removes only a matching
  `map` entry (or a matching `replaced` entry via `take_if`, dropped outside the mutex), so `token == None` or a stale
  token never strips a newer generation's guards;
  `release_done` and `reconcile_machine` are unchanged. Store S custody is never placed in these
  table entries: it lives on each `Session` (`Session.lifetime`) until physical close, so a row's intent release or abandonment
  never drops Store S while a handle remains open.
- A release refused `Busy` (`authority::release`) captures the existing entry's token before `provider.write(release_in)` and,
  on `HistoryError::Busy`, calls `mark_orphan_and_push(provider, op_id, token)`, which under one `gc_locks` hold both sets
  `entry.orphaned = true` on a matching `token` and pushes `op_id` to `HistoryProvider::orphans` (strict lock order
  `gc_locks -> orphans`; `orphans` is never held while acquiring `gc_locks`). If `map` no longer holds that `token`
  (retired or replaced by a newer registration), `mark_orphan_and_push` neither marks nor pushes, so a stale `Busy`
  release never queues a newer generation's `op_id`; with `token == None` (no entry held when read) `mark_orphan_and_push`
  queues `op_id` only when `gc_locks` has no entry for `op_id` (`!table.map.contains_key(op_id)`), protecting any
  concurrent guarded generation while preserving legacy SQL-only fallback when `gc_locks` has no entry. Two SQL-only
  generations with no child locks share `main`'s pre-existing SQL delete-by-`op_id` behavior (zero child locks to
  strand; product `op_id()` is unique per registration). A writer that sees `op_id` in `HistoryProvider::orphans` therefore also sees that generation's `orphaned`
  flag. The next history write (`HistoryProvider::write`) deletes the listed `gc_intent` rows inside its
  transaction and only after COMMIT (never on rollback or failure) calls `gc::admission::sqlite::release_orphan` for each
  retired `op_id`. `release_orphan` removes an entry still marked `orphaned` from `map`, or else takes `e.replaced.take()` from
  a live non-`orphaned` replacement, and drops what it took outside the mutex without removing the live replacement.
  `Registration::keep` (after COMMIT) clears `e.replaced.take()` on matching `token` and drops it outside the mutex; rollback
  `Registration::drop` (`!keep`, matching `token` only) removes its own `map` entry and re-inserts `entry.replaced.take()` only
  when still `Some`, never resurrecting an old orphan already consumed and cleared by another committed write's
  `release_orphan`. Repeated Busy-orphan cleanup cycles therefore do not accumulate child flock fds for the lifetime of a
  `HistoryProvider`, and on last-provider drop `gc_locks` drops first.
