# SQLite and PostgreSQL

> **Status:** Current architecture guide for LayerFS 2.0.0; maintained with the source.

The two Store kinds' own calls: a sqlite Store's file created, moved and
removed across machines, and a PostgreSQL database connected with its
login, attached to machines and opened, within [Stores and projects](README.md).

| | |
| --- | --- |
| Source | [`src/backend/sqlite/`](../../../../control/crates/layerfs-store/src/backend/sqlite), [`src/backend/postgresql/`](../../../../control/crates/layerfs-store/src/backend/postgresql), [`src/admin/with_users.rs`](../../../../control/crates/layerfs-store/src/admin/with_users.rs), [`keys.rs`](../../../../control/crates/layerfs-home/src/secret/keys.rs) |

`sqlite/` and `postgresql/` never import each other; the kind-neutral root
chooses by `StoreKind`. Every sqlite Store opens with the Normal profile
(WAL, synchronous=NORMAL; its record's label is `normal`); Durable execution is
`NOT_RUN — disabled by owner until explicit reauthorization`.

## Create and remove (`sqlite/create.rs`, `sqlite/remove.rs`)

| Call | Does | Refusals |
| --- | --- | --- |
| `store.create <s>` | an empty Store at `store/<s>/store.sqlite` on the machine whose calls run in this process (`layerfs_machine::in_process`, `macos-host` on macOS and `linux-host` on Linux) when no `--machine` is named; under the home lock a `store/<s>/` with no record is first swept as a killed new-Store restore's ([backups](../backups/README.md)) | `Exists` (also while project records no Store record names stay in `store/<s>/project/`: the refusal names what the folder holds, its project records and any Store file, never a cause it did not find, since a Store removed in part leaves the same; `store::unrecorded`); `Unsupported` on a host with no such machine |
| `store.remove <s>` | settles any dead Store `op` into `last_op` + `leftovers`, deletes the file wherever it is (here or a worker `store.file remove`), its projects, and any leftover copies on other machines (`leftovers`, legacy `incoming_on`/`last_transfer.retired: false`, and older remove arguments). New remove intents keep only the active machine. The Store retains its original move identities until removal finishes. An old machine name alone cannot authorize deletion | `InvalidInput` for PostgreSQL (`store disconnect` keeps its data); `InUse`; `Conflict` if the Store moved meanwhile; a live `op` `Busy`; a step lock another call holds past its wait `Busy`, naming the lock; a restore folder the sweep could not remove `Failed`, the records kept |

Final local directory drain (`backend/drain.rs`) and physical lock custody:

- `drain::empty_record_last(dir, record)` and `drain::remove_locks_and_rmdir(dir)` are shared by `sqlite/remove.rs`
  (`remove_store_dir`), `sqlite/step_run.rs` (`StoreStep::Remove`) and `postgresql/connect.rs` (`store.disconnect`).
  `StoreStep::Remove` calls `empty_record_last` only in its `store.sqlite`-present arm (after `remove_sidecars`); its
  recordless real-directory arm removes only `.incoming` (`drain::remove_one(&incoming)`, after `copy::check_delete`
  proves it) and non-directory `.lock` side files (`drain::remove_locks_and_rmdir`, which skips `.lock`-named
  subdirectories) before a strict `rmdir`, refusing `Failed` with `ENOTEMPTY` on foreign files or subdirectories
  (such as `keep.txt` or `project/`) and leaving them in place, as on `main`. When `dir` is not a real directory
  (for example a symlink), the `else` arm calls `std::fs::remove_dir(&dir)` and never unlinks or follows a symlink.
  ([`drain.rs`](../../../../control/crates/layerfs-store/src/backend/drain.rs),
  [`remove.rs`](../../../../control/crates/layerfs-store/src/backend/sqlite/remove.rs),
  [`step_run.rs`](../../../../control/crates/layerfs-store/src/backend/sqlite/step_run.rs),
  [`connect.rs`](../../../../control/crates/layerfs-store/src/backend/postgresql/connect.rs)).
- Removal lock (`drain::removal_x_guard` -> `Lifetime::removal_exclusive`) locks `<dir>/store.sqlite.lock` in canonical `dir`
  without statting `store.sqlite` or checking its `nlink`, so hard-linked or partial leftover `store.sqlite` files still drain
  once `copy::check_delete` allows them. `remove_store_dir` and `Remove` take it only when `dir` is an existing real directory;
  an absent `dir` (`Remove` still checks `frame.owner()` and answers `removed: false`) takes no lock and creates no side file.
  Local `store.remove`'s `remove_store_dir` runs `staging::sweep_of` first, then checks `symlink_metadata(dir)` explicitly:
  `NotFound` means directory already absent (`local_proof`/`absent` still verified, steps and generation finished cleanly),
  any other error returns failure (never `outcome: removed`; `store.remove` answers outer `Failed` unfinished naming what stays,
  with `detail.cause { code: "Failed", ... }`), and `Ok` real `dir` takes one `removal_x_guard` held continuously through the
  final `local_proof` `fingerprint`/`absent` check, `store.sqlite` unlink and `empty_record_last`. A symlink `dir`
  takes no removal X and skips the `store.sqlite` unlink: where pre-drain `local_proof`/`absent` admits the path
  (no `store.sqlite` behind the symlink — if a `store.sqlite` is behind it, `fingerprint`/`absent` refuses `Conflict`
  first as on `main`), `empty_record_last` refuses `expected Store directory`,
  so local `store.remove` answers outer `Failed` unfinished (`detail.cause.code == "Failed"`, naming what stays),
  never unlinks the symlink and never answers `outcome: removed` (matching `main`'s `empty_record_last` refusal and `StoreStep::Remove`). A local `Session` holding
  Store S refuses that X with `Busy` (surfaced as outer `Failed` unfinished with `detail.cause.code == "Busy"`), and a local
  Store change after the earlier admission proof fails the in-X `fingerprint`/`absent` check (`detail.cause.code == "Conflict"`),
  both leaving the local Store file and records in place. Worker's `StoreStep::Remove` likewise holds `removal_x_guard` before
  `copy::check_delete` and propagates `lock_refusal` codes directly (`Busy`, `Conflict`, `Unsupported`, `Failed` on `Io`).
  On a nameless machine (`forget_on_nameless`) the `StoreCopy` `check_delete` (with the borrowed `steps` lock) or `absent`
  check likewise runs inside `remove_store_dir` under that held `removal_x_guard` immediately before unlink: a refusal of
  `check_delete`/`absent` there returns its direct `SdkRefusal` (`Conflict`, as on `main`) rather than the `unfinished`
  wrapper, while `removal_x_guard`/drain/step-lock failures keep `unfinished` naming what stays.
  Ordinary open/remove-adjacent steps (`drain::store_x_guard` -> `Lifetime::store_exclusive`) keep `check_database` (`nlink == 1`).
- Order under covering Store X (`empty_record_last` requires a real directory via no-follow
  `symlink_metadata(dir)?.is_dir()` as on `main`, returning `expected Store directory` on a symlink or
  non-directory without unlinking or following it): non-`record` entries other than non-directory `.lock` names first (every real
  subdirectory via `remove_dir_all` including `.lock`-named subdirectories, other files/symlinks via `remove_file`), then
  `record` (missing ignored), then non-directory `.lock` entries except `store.sqlite.lock`, then `store.sqlite.lock`, then
  immediate `rmdir`. After `rmdir` nothing at `dir` is deleted. If another
  non-cooperating or new entry appears before `rmdir`, `rmdir` fails `ENOTEMPTY` rather than deleting a new Store; on a failure
  before completion `store.remove` still reports what remains.
- Pre-drain checks keep their verdicts: `Remove` runs `copy::check_delete` and `copy::remove_sidecars` when `store.sqlite` exists,
  so an unproven `.incoming` or changed copy is still refused (`Conflict`) and never bypassed by draining; `Remove` removes its
  step lock through the existing `lock.remove` afterwards, and `.<store>.users.lock` outside `store/<s>/` is never removed.
- Local physical steps take destination/source Store X (`drain::store_x_guard`) after cache drain and before their last identity,
  heads, sidecar checkpoint, `absent`, no-replace link/rename or unlink; no flock crosses an RPC and every operation ID,
  fingerprint and step revalidation stays between steps:
  - `step_run.rs`: after `_users` lease, `Snapshot`, `Install` (which also runs `reclaim_scoped` under that X) and `Read` with
    `staged: false` take `store_x_guard`; `Retire` and `PrepareRemove` take it when `dir` is a real directory (skipping when `dir`
    is already absent so a retry never creates a lock file to fail on); `Remove` takes `removal_x_guard` inside its arm when
    `dir` is a real directory. `checkpoint_leftover_wal` uses `SqliteHandles::open_borrowed` (`writable=true, diagnostic=false`,
    `lifetime = store_x.cloned()`) and heads use `read_heads_under` so they borrow the step's X rather than contend on a second
    Store lock.
  - `admin/record/identity.rs` (`create_empty` publication) and `backup/copy/load.rs` (pull link): target Store X, re-check
    target absent (`absent` / `hard_link` no-replace), remove `<temporary>.lock` left by staging verification before
    `rename` / `hard_link`, and drop X before opening the published Store. `backup/jobs/restore.rs` takes destination Store X
    (`store_x_guard` -> SDK `Busy` on X contention, `InUse` on `refuse_open` sidecars, `Unsupported`/`Conflict` per `lock_refusal`)
    on new `hard_link` and replace arms. The replace arm runs pre-X cache close and `related.store_idle` (`replace_precheck`), then
    takes destination Store X once and inside that same guard compares linked heads with `remote::heads_under`, checks
    `refuse_open` and `sqlite_copy_identity_under` binding, verifies `staged` and renames — a cooperating `SqliteHandles` writer
    that commits and closes after pre-X checks is caught by the in-X heads comparison (`Conflict`, new heads never overwritten),
    and an open `Session` holding Store S refuses X `Busy` before replacement. Its new-Store `hard_link`
    arm also unlinks `staged` under that Store X right after `record.write` succeeds (before X releases), leaving `nlink == 1`;
    if that unlink fails after the record is written, the `Failed` refusal message explicitly states the Store is installed and
    its record is written and names the remaining staging file and I/O error (Store and record stay published, never unmade). `backup/jobs/staging.rs` sweeps an orphan staged link under removal X on its staging path (`removal_x_guard`, valid for a hard-linked `dest`) and finishes with `remove_locks_and_rmdir`. `move_phases.rs` takes source X around its
    local final fingerprint check. `layerfs-daemon/src/install/receive.rs` and `layerfs-store-service/src/store/install.rs`
    take Store X on the not-yet-published destination (side file created beside the parent dir) and run `file::absent` /
    `absent` and `rename` under it before dropping X to open the Store.
  - The sender-only `layerfs-project/src/store/install.rs` takes no local destination lock. Sibling files that stay outside
    Store custody include non-cooperating raw SQLite openers (`tools/substitution-proof` consumer support,
    `api/crates/layerfs-api/tests/store/{doctor_busy,upgrade}.rs`, `layerfs-project/tests/support/old_snapshot.rs`).

## Transfer (`sqlite/transfer/`)

`store.move <s> <machine>` moves a sqlite Store's file from the machine
whose calls run in this process (`macos-host` on macOS and `linux-host` on Linux) to a
machine's worker; `store.move <s> macos-host` (or `linux-host`) brings it back. One side is
always that machine, since the bytes pass through this process: between
two other machines the caller moves the Store to it, then on; each half is
its own operation; on a host with no such machine every move is
`Unsupported`
([`move_phases.rs`](../../../../control/crates/layerfs-store/src/backend/sqlite/move_phases.rs)).
Host SQLite calls and lease claims read the Store record once under its lock
on ordinary admission. Only a dead operation needs a separate settlement
and a fresh locked read, preserving home-before-Store lock order.

Worker calls, repair, reconciliation, project operations and compact share a per-Store users lock
through the last local lease. Upgrade and live file replacement, deletion
or raw reads try it exclusively after closing an idle cache. The lock file
survives Store removal. PID leases remain for older readers and host handoff.
The same exclusive gate checks live PID leases at snapshot, install,
retirement, removal and upgrade. Raw pieces keep their per-read users
guard and copy fingerprint without a per-piece PID scan.

Remote SQLite conversion uses `store.upgrade_fenced`. A current worker
also accepts the old `store.upgrade` worker verb through the same gate.
A caller never retries a refused conversion with the older verb. Upgrade
the worker first. Drain older processes before sharing a root because a
PID-only process can still open after the PID scan.

Move uses the existing `store.file` envelope. Stat must report `guarded_copy`
before transfer. The move supplies its operation ID in `store_record.placement`.
Each placement step uses a distinct wire verb (`snapshot-copy`, `read-copy`,
`write-copy`, `verify-copy`, `install-copy`, `entries-copy`, `remove-copy`).
A worker reconnected after stat must understand that step or reject it. Backup
reads and ordinary entry repair keep their original verbs. Use matching builds
for maintenance. Old local clients sharing the home cannot enforce the checks.

The existing step lock holds a fingerprint of the operation, copy state,
directory identity, file identity, size and change time, including the WAL
and sidecars of an installed copy. Each append checks ownership against the
open descriptor. A stable birth time permits reuse across appends. Otherwise
the writer updates the proof from that descriptor after each write. The sender
stops at the snapshot size even on a full final chunk. Verification
checks length, digest and heads before authorizing installation. The atomic
authority write records the source ID in `leftovers[].by`. Retirement after
restart checks that original ID against the saved fingerprint. Only explicit
removal of the active worker copy uses `prepare-remove`, which checks its
catalog and binding. Ambiguous or missing ownership evidence preserves files.
Removal records one uncertain `remove` intent after admission, preserving
the live owner and any worker close fence. Before deletion it rechecks the
intent, binding, machine and pending copies under the Store lock. Both legacy
`check` and `remove` interruptions retain the same original copy IDs for retry.
A move pins its binding from admission through publication. Before retiring
the source it compares the published operation, transfer and source evidence
with the current record. A mismatch preserves both copies. Local and worker
SQLite upgrades check the admitted binding in the engine transaction before
reporting a current format or converting a Store.
Move adds no explicit sync. Process recovery does not guarantee persistence
through power or VM loss.

Live progress and cooperative stops name the exact phase. After process death
the record reports the last recovery boundary. Snapshot keeps check, verify
keeps send (partial target), and record keeps install (possible target copy)
until the authority write also records retire. Older phase names remain readable.
Advancing to a new recovery boundary requires the same operation ID under
the Store lock. A delayed cleanup cannot clear a newer owner's operation.

```text
 check     record unblocked; sides (unchanged when already on machine: on a
           worker, the Entries step there first, which writes the project
           entries a move before it left out; a stopped worker Unavailable,
           a failed step refuses); InUse
           (leases, Sandboxes) under the Store lock; both executors reached
           (stopped -> Unavailable); target Stat: no file there (Exists), free >= bytes + WAL +
           max(1 GiB, bytes/10) (Capacity, detail {needed, free});
           write op {from, to}
 snapshot  source: the idle Store's bytes, sha256, heads
 send      Read pieces of <= 8 MiB from source -> Write to target's
           store.sqlite.incoming                     progress {done,total}
 verify    target: the copy's bytes, sha256 and heads are the snapshot's
 install   (op written uncertain first) rename incoming -> store.sqlite
 record    incomplete SQLite project records without an `op` are completed
           read-only from the local `store.sqlite` (`restored::complete_existing`),
           best effort: each one left incomplete is a line of log/repair.jsonl;
           on a worker target, the Entries step writes the project entries
           the worker keeps (best effort the same way: each project left,
           or a failed step, is a line of log/repair.jsonl);
           record names the new machine; last_transfer {.., by: op.id};
           leftovers appends {kind: "store_copy", on: from, by: op.id, at}
 retire    stop read a last time -> delete the source's copy (Retire here,
           Remove on a worker) -> matching leftovers entry and op dropped.
           store.get derives retired from the absence of the source store_copy
           with this exact move ID. Transfer size also follows this ID.
           The same update projects the retired flag for older readers.
           On records with a move ID this flag never authorizes cleanup.
           Older records without IDs keep their original flag.
           Once the delete is sent no stop is read: neither the worker's events
           nor the bookkeeping answer Stopped, which would report a deleted copy
           as kept (S2, B4); a record write that fails then answers retired: true
```

| Step (`StoreStep`) | On the side holding the file | Source |
| --- | --- | --- |
| `Stat` | exists, size, WAL size, partial `incoming` size, free bytes | [`step_run.rs`](../../../../control/crates/layerfs-store/src/backend/sqlite/step_run.rs) |
| `Snapshot` | the idle Store's bytes, sha256 and heads | same |
| `Stage`, `Unstage` | a consistent snapshot of the live Store beside it (`.backup`), for `backup.create` | same |
| `Read`, `Write` | one piece (at most 8 MiB); `Write` offset 0 starts the file again | same |
| `Verify`, `Install` | compare the copy with the snapshot; rename it into place (0600) | same |
| `Retire` | delete a copy the record does not name | same |
| `Remove` | delete the Store's whole directory on the machine | same |
| `Entries` | on a worker: the project entries it keeps beside the Store (`store/<s>/project/<p>/record.json`, which a Sandbox there and the doctor's `project.manifest` read), rebuilt from the Store file it holds by the record sent with the step (`restored::write_entries`, the restore's rebuild): one complete record per project the Store lists with a `main` Branch, written only where missing or incomplete (a new one without `created`, as the worker's own Init writes it, so a Sandbox call's record merges into it), nothing removed; answers `{ written, left }`. Before it only `project init` and a Workspace mount there (the Sandbox route writes the caller's record when the worker has none) wrote them, so a Store moved to a machine had none there until a mount | same, [`restored.rs`](../../../../control/crates/layerfs-store/src/data/project/record/restored.rs) |

Steps run in the caller's process for the host machine and in the machine's worker
(`store.file`, decoded once into `StepFrame`) for every other machine.
Paths come from the root and the Store's name only. Guest `store.upgrade`
takes the Store's step lock once before closing its cached handle and holds it
until the engine returns, even if the caller disappears. After checking format
support, the engine compares the record's binding with the live Store inside
the upgrade transaction. A delayed request for a replaced Store gets `Busy`
before settlement, conversion or a current-format success. An unstaged `Read`
takes the same lock while it opens and closes the live SQLite file. Both
refuse contention with `Busy`. Reads of a staged backup use a separate file.
Worker format, heads, schema and verify probes share the users lock for
an existing file. A worker still converting it refuses these probes with
`InUse`, leaving a lost upgrade reply unresolved until a later explicit
check can read the committed format. Recovery also tries the step lock before
reading the header, covering the interval before engine entry. A peer that
does not acknowledge this guard leaves the outcome unresolved. Before
conversion the worker writes the operation fingerprint in the existing
users lock. An old format is conclusive only after that exact request
entered and released the lock. A missing receipt keeps the operation
pending because delivery may still be in flight. Ordinary
format responses keep their existing shape. No diagnostic takes a PID lease.
Before publication, the worker confirms the installed copy on the existing
entries request. Local publication holds the target step lock and compares
the fingerprint inside the record lock. Lost confirmation retains the source.
The step lock keeps the original 32-byte proof while a second slot records
the expected result of rename or a sidecar unlink. After an interrupted
rename, cleanup checks the verified digest, inode, parent, size and times
under exclusive admission. After an unlink, every remaining file must match
the predicted fingerprint. Only a complete second slot permits recovery.
A successful transition restores the single proof. This covers process
interruption and makes no guarantee about a machine losing power.
The lock protects one worker operation at a time. It does not span the gaps
between move requests. Existing leases and operation records remain in force.

`Create` and `Snapshot` try the step lock once and return `Busy` on contention.
An active exclusive users lock also refuses competing steps with `InUse`.
For a step-only handoff, `Stage`, `Unstage`, `Write`, `Verify`, `Install`, `Retire`, `Remove` and
`Entries` serialize per Store on `store/.<s>.steps.lock` (`120 s` wait, `Unavailable`),
removed by `Remove` and `store.remove`; a local `Retire` (a source copy in
this home retired after a move, or a leftover cleaned) keeps it, as it keeps
the Store's folder and records. `store.remove` takes the step lock with no
home or Store lock held, before the ones it holds for its `op`, and holds it
until the Store's folder is gone. A contended step immediately refuses
removal with `Busy` (the settle of a dead `op`, the init-staged and export-staging
cleanup and the restore sweep below run before it, each releasing its locks).
Removal checks the Store's restore folders directly, including those without
a legacy `restore_staging` entry. It first sweeps under the home lock (a restore makes
its folder and the folder's lock file under it), before anything is deleted
or sent: a folder it could not remove (`log/sweep.jsonl` says why) answers
`Failed` and keeps the Store for the next `store remove`. Only folders whose
`store-name` names this Store participate. Other folders wait for a full
restore sweep. The name is written before downloading and removed after
the bytes. Under its final home and Store locks removal sweeps again for
any interrupted restore since the first sweep, then deletes the Store's folder, its Store file first
and its `record.json` last, so a folder that cannot all go keeps the record
and the next `store remove` finishes it (a Store on a machine no call
reaches goes the same way, by its records alone).
Every refusal there,
after the worker's `Remove` and the leftover copies' deletes ran (a folder
left, a home or Store lock's 120 s wait, the folder's own deletion), leaves
the `op` uncertain and answers `Failed` naming what was already deleted
(`detail.deleted`, the machines whose copy or file went; once this step
deleted the Store file in the home, the machine whose calls run in this
process too,
whether the Store was on it or an earlier move left a copy there, #373
review item 5), the cause (`detail.cause {code,
message}`, with the cause's own `detail` when it has one) and what stays,
never "nothing was changed" or "not removed" for bytes that are gone (S2);
a lock's "; nothing was changed", true of its own wait, is dropped from the
cause's words (`intent::cause_words`). A delete refused after a leftover
copy on another machine went (another copy's, or the worker's `Remove`)
answers the same way, `detail.deleted` naming the copies deleted so far
(`Unknown` stays `Unknown`; #373 review F4). A step that reads,
replaces or deletes the file first closes this process's open copy; a call
running on it is `InUse`
([`step_request.rs`](../../../../control/crates/layerfs-store/src/backend/sqlite/step_request.rs)).

| Case | What is kept | Cleared by |
| --- | --- | --- |
| a phase stops cooperatively (`Stopped`) | `last_op { name: "store.move", phase, at, outcome: "stopped" }` written under `intent::end_refusal` (plus `partial` on `to` at `send`/`verify`/`install`, `store_copy` on `to` at `record`, or `store_copy` on `from` with the move ID at `retire`, only when the stop came before the delete was sent; a stop after it does not end the move, which answers `moved`) | a moving `store move` (deletes leftover copies via `move_leftover::resolve`, which runs `leftovers::clean`, and clears `last_op` on success) or `store remove`; an `unchanged` `store move` to the current machine clears `last_op` (when `store.move`) and keeps leftover copies |
| a phase fails certain | whatever exists; `op` dropped without writing `last_op`; the refusal names the phase | — |
| `Unknown`, or any failure at `record` (both copies exist) | both copies; `op` uncertain until the next call that takes the record for an operation; `log/uncertain.jsonl` | the next call that takes the Store's record for an operation settles `op` into `last_op` and appends `leftovers` (`store_copy` / `partial`); a moving `store move` or `store remove` deletes leftover copies (`unchanged` to the current machine settles any dead `op` + `leftovers`, clears `last_op` when it was `store.move`, and leaves the target intact) |
| a retire that did not finish | the source's copy and its `leftovers` entry `store_copy` on `from` | the next `store move` that moves the Store (`unchanged` to the current machine keeps it) or `store remove` |
| a move that failed certain at `send`, `verify` or `install` | the target's `store.sqlite.incoming` (push or pull); `leftovers` entry `partial` on `to` (legacy `incoming_on` still read) | the next `store move` that moves the Store (`unchanged` to the current machine keeps it) or `store remove` (on the host machine, cleaning `partial` deletes only `store.sqlite.incoming`, never `store.sqlite`; doctor reports its bytes) |

The copy the record names is never touched, and nothing is deleted while
another operation holds the Store; [`settle.rs`](../../../../control/crates/layerfs-store/src/admin/record/settle.rs)
also unifies dead-intent settlement and lazy `leftovers` tracking across
`store.move`, `backup.create`, `store.compact` (recording `compaction` without
bypassing engine adoption) and `store.upgrade`
([`move_leftover.rs`](../../../../control/crates/layerfs-store/src/backend/sqlite/move_leftover.rs)).

## PostgreSQL (`postgresql/`)

This computer is the one place a PostgreSQL Store's address and login are
saved (owner, 2026-11-24). Machines are attached to the Store and dial with
both; no machine has an address or a login of its own.

```text
 store.connect(name, url, {user, password, synchronous_commit})
   refuse_login(url)          not an address alone, as the client
                              reads it: any `@` or `#`, a user or a
                              password, a URL it does not read
                              (passfile, sslpassword, sslmode=
                              verify-full, sslrootcert), `&` or `#`
                              before a key in its host, database or
                              a value (db&password=) -> InvalidInput
   no record                  new: user and password required, else
                              InvalidInput; synchronous_commit off |
                              local (default) | remote_write | on |
                              remote_apply, else InvalidInput
     Exists?                  same name, or (once read) same schema
                              binding, whatever address or login
     schema `layerfs`         empty database: create it, new binding;
                              existing: read its binding
     projects in the schema   --> project records; record written under
                              the home lock (re-checked), then the
                              password saved            outcome connected
   sqlite record              Exists
   PostgreSQL record          update: user/password given or saved; the
                              server must hold the same binding; record
                              and password written; then projects in the
                              schema with no record here --> project
                              records (record re-read under the home
                              lock; none if it changed)  outcome updated
```

| Call | Does | Refusals | Source |
| --- | --- | --- | --- |
| `store.connect` | records the database as a Store in the fixed `layerfs` schema: the URL exactly as given (an address alone: no user or password), `user`, schema, `synchronous_commit`, binding, a cursor key of this home's own, no machine; the password goes to the home's secrets as kind `login` under the Store's name. Before it writes a new Store's password and record, under the home lock, a `store/<s>/` with no record is swept and refused as `store.create` does (a killed new-Store restore's leftovers removed, other project records `Exists`), so a connected Store never takes project records over that its schema does not list. A new Store's schema that does not open is not connected, except one of an older format `store upgrade` brings forward (PostgreSQL 6 and 7, #804): it is recorded with its login and no project records, and the open's `OldStore` refusal answered (`Unsupported`, fix `layerfs store upgrade <s>`), so that fix finds the Store; the upgrade then records its projects. On a connected Store it changes the address, user, password or `synchronous_commit`, an omitted user or password keeping the saved one; the result is checked from this process against the same binding, and a new address, user or password then from each attached machine (`check_from`; one that fails refuses `Conflict` with `machines` and a detach `fix`), before the record and password are written, and the Store's open connections in this process are closed; then the projects its schema holds that this home has no record of (made by another home since, #1372) are recorded and answered as `projects`, as a first connect records them, over one read session and with the Store's record re-read under the home lock; a schema of an older format `store upgrade` brings forward records none, and any other failure there refuses the connect with the update saved. `dry_run` makes the checks only and answers `tested` (`here`, `machines`); every refused check names its `step` | `InvalidInput`, `Exists`, `Unavailable`, `Denied`, `Conflict`; `Unsupported` (`OldStore`) for an older schema, recorded when `store upgrade` brings it forward | [`connect.rs`](../../../../control/crates/layerfs-store/src/backend/postgresql/connect.rs), [`src/admin/with_users.rs`](../../../../control/crates/layerfs-store/src/admin/with_users.rs) `connect` |
| `store.disconnect` | forgets the Store, its saved password and its attachments; PostgreSQL data stays; for a real local `store/<s>/` residue directory (`real_dir`) drains it through `drain::empty_record_last` under local `drain::removal_x_guard` (`Lifetime::removal_exclusive`, which skips `check_database` so multi-link residue drains), removes child and `store.sqlite.lock` side files before immediate `rmdir`, and leaves `.<s>.users.lock` outside the folder alone; for a non-real `dir` (`!real_dir`: symlink or absent `dir`, taking no local X) it keeps `main`'s `std::fs::remove_dir_all(&dir)` fallback (`remove_dir_all` on a symlink unlinks the symlink itself unfollowed, never touching the link target's database; on an absent `dir` it fails `NotFound` as `Failed`); local Store X is dropped together with `users`, `store`, `lock` before the `postgresql::retire` host-worker RPC so local X is never held across the RPC | `InvalidInput` for sqlite (`store remove`); `InUse` while leased or a Sandbox uses it; `Busy` on local Store X flock contention (`lock_refusal`), `Unsupported`/`Conflict`/`Failed` per `lock_refusal` | same |
| `store.attach <s> --machine <m>` | checks the Store from the machine with the saved URL and login (in this process on a locally executing machine, else through the worker's `store.reach`): the server answers, its schema holds this Store, and the role has what a Sandbox's reads and writes need (the schema's `USAGE` and `CREATE`, the database's `TEMP`, each table's and sequence's privileges; never what only a compaction needs, which `store compact` checks itself); the machine's platform must run PostgreSQL Sandboxes. Only then is `<m>` added to the record's `attached` list and its reach recorded; an attached machine is checked again (`checked`). `dry_run` checks, takes no lock and records nothing (`tested`); a refused check names its `step` and `machine` | `InvalidInput` (sqlite), `NotFound`, `Unsupported`, `Unavailable`, `Denied`, `Conflict` | [`check.rs`](../../../../control/crates/layerfs-store/src/backend/postgresql/check.rs) `attach`, [`src/admin/with_users.rs`](../../../../control/crates/layerfs-store/src/admin/with_users.rs) `attach` |
| `store.detach <s> --machine <m>` | removes `<m>` from `attached` and forgets its reach, under the home lock and the Store's, once no Sandbox of the Store's projects is on it | `InUse` (counted and named, with the removals as `fix`), `NotFound` (not attached), `InvalidInput` | [`check.rs`](../../../../control/crates/layerfs-store/src/backend/postgresql/check.rs) `detach`, [`inventory.rs`](../../../../control/crates/layerfs-sandbox/src/status/inventory.rs) `store_idle_on` |
| Store calls | open the schema in this process with the URL resolved now | — | [`open.rs`](../../../../control/crates/layerfs-store/src/backend/postgresql/open.rs) |
| Host read session | one read-only session per process for Sandbox host operations: a status's head read, on every route; opened with the light check on first read, checked with one empty query before each use (a dead one is replaced, not retried), closed after 60 s unused | — | [`reader.rs`](../../../../control/crates/layerfs-store/src/backend/postgresql/reader.rs) |

A PostgreSQL Store is on no machine. Its Sandboxes run on every attached
machine whose platform runs PostgreSQL Sandboxes (#536 C4). This computer
is the control process (home, records, secrets, the saved connection); it
is never a machine. The host machine (`macos-host` or `linux-host`) is the built-in machine whose platform
runs Sandboxes directly on the host OS; what it allows (a shared loopback,
a local executor) comes from its platform, not its name, and it runs a
Store's Sandboxes only once attached. `store connect` attaches nothing.
With no `--machine`, `sandbox.create` uses the one attached machine (none
attached is refused with the attach as its fix; several are listed in
`next.machines` and one must be named). `sandbox.create` on a machine
that is not attached is refused
`InvalidInput` with `layerfs store attach <s> --machine <m>` as its fix, and
on an attached one still checks from the machine that it reaches this Store.
A record is read as it is: there is no migration and no state for a record
written by an earlier build (owner, 2026-11-19 and 2026-11-24: no backward
compatibility in 2.0). A record without the fields above fails through the
normal path: a call that dials it needs its `user` and the saved password
(`login::dial`), and is refused `InvalidInput` with `layerfs store connect
<s> <url> --password-stdin` as its fix when this home holds none. A URL is
never cleaned, stripped or rewritten (the e0aa26e149 review's Decision,
owner-confirmed 2026-11-24): `store connect` writes the address given, and
`store attach`, `store detach` and `machine remove` change only the
`attached` list.

A Store's URL is read only as its client reads it
([`postgresql/address.rs`](../../../../control/crates/layerfs-store/src/backend/postgresql/address.rs),
`postgres::Config`, tokio-postgres 0.7's `UrlParser`, which
`layerfs-persistence` re-exports as `PostgresConfig`); LayerFS keeps no
parser of its own and no rewriting. A URL holds a login
(`address::holds_login`) when it has any `@` after its scheme, when its
client reads a user or a password in it, or a host holding an `@` (a login
written percent-encoded, `postgres://alice%3Ap%40db/app`, which the client
reads as the host `alice:p@db`; no real host holds an `@`), when its client
does not read it (what it does not read cannot be told apart), or when its
percent-decoded text holds, in any case, a login key followed by `=`
anywhere: `user`, `password` (the client's), `passfile`, `sslkey`,
`sslcert`, `sslpassword`, `oauth_client_secret`, `scram_client_key` and
`scram_server_key` (libpq 18's keys of a password, a password file, a
client key or certificate and its password, an OAuth client secret, and a
SCRAM client or server key; a ClientKey alone authenticates as the role).
The key list is fixed, with no grammar guessed:
`postgres://h/db?application_name=me?password=p` and
`postgres://h:5432/db/password=p@ss` hold one. Such a URL is shown as
`postgresql://<hidden: not an address alone>` with no `server`, never
dialled and never rewritten. Any other URL is shown and stored exactly as
written (`address::shown`), and `target` (a row's `server`, a refusal's
host) is its client's hosts, ports and database. Text the client reads as
part of a host, database or value and that names no login key is the
client's: `postgres://h/db&sslmode=require` is the database
`db&sslmode=require`, accepted, and refused by the server if there is no
such database.
`machine.remove` detaches the machine from every Store and forgets its reach.

### Who connects

What was seen when a side dialled the database is kept beside the record,
in `store/<s>/observed.json` with the `at` a live read writes:
`here` (this computer) and `reach.<machine>`, each `{ at, ok, latency_ms,
server_version, error }`
([`observed.rs`](../../../../control/crates/layerfs-store/src/admin/status/observed.rs)).
Writers: `store.connect` (this computer's, from its own check once saved,
first connect or update), `store.attach` (its check), `store.doctor` (this computer, measured
with the same check, then every attached machine, or `--machine` alone) and
a Sandbox create on a machine (`{ at, ok: true }`, on the host after the
reply, [`send.rs`](../../../../control/crates/layerfs-sandbox/src/route/machine/send.rs)
`reach`). `here` is this computer, the process that holds the connection;
the host machine's reach is `reach.macos-host` or `reach.linux-host`, like any machine's, and neither
is read as the other. A
writer runs after its Store I/O, under the Store's lock, and writes nothing
once the record is gone; a write never fails its call and moves no
`generation`. `connect.rs` reads it back: `reach` (this computer's) and
`machines`, one `{ machine, reached, reach }` per attached machine
(`store get`; `store list` and `home get --with tree` give the names).
Nothing converts a sqlite Store into PostgreSQL: a project reaches
PostgreSQL only by an Init into it.

### Credentials

A PostgreSQL Store's record holds its `user`; its password is a home secret
of kind `login` under the Store's name (`secret/login/<store>.json`,
`{ password, changed }`, mode `0600` in a `0700` folder;
[`login.rs`](../../../../control/crates/layerfs-store/src/backend/postgresql/login.rs)).
`login::dial` puts both into the address it dials (`address::with_login`),
from this computer and for every attached machine alike. Only an address
alone is dialled (`refuse_login`, below). `with_login` reads the URL it
makes back with the client and refuses it, undialled, unless the client
reads exactly the user and password and the address's hosts, host
addresses, ports and database. A record that names no `user` is refused
`InvalidInput` naming the missing field; a password this home does not hold
is refused `InvalidInput` with `layerfs store connect <store> <url>
--password-stdin` as its fix (`login::password_fix`). `store get` answers
`password_saved` and `password_changed_at`, never the password.

```text
 Store record: url postgres://h/db  user <user>  attached [m, ...]
 secret/login/<store>.json: password, changed (0600)
      |  each call, in the caller only
      v
 address::with_login -> <user>:<percent-encoded password>@h/db  (memory,
                         read back by the client before it is dialled)
      v
 machine reach(spec, url) -> postgresql field of ONE request
      |  host machine: same process; else worker sandbox.host, whose decode
      |  drops url and password from the Store record it keeps
      v
 DaemonStore::Postgres in the daemon setup -> <sandbox>/config/daemon.setup
                                              0600 in a 0700 folder
```

| Rule | Source |
| --- | --- |
| The login is a saved one, and only an address alone is dialled or recorded: `refuse_login` refuses `InvalidInput` a URL that holds a login (`holds_login`, above: an `@`, a user or password the client reads, a login key and `=`, or one the client does not read, such as an unknown key like `passfile`, `sslpassword`, `sslrootcert`, `sslkey` or `sslcert`, an `sslmode` other than `disable`, `prefer` or `require`, or a bad value) or holding a `#` (the client reads it as text, other readers end the URL there); an `@` or `#` of the address itself is written `%40` or `%23`, which the client decodes. A refusal of a URL the client does not read names what it refuses only by a key or value from fixed lists (`sslmode=verify-full`, `sslrootcert`, the value of `port`), never by other URL text (a value the client would read but for a `#` in it, `sslmode=require#f`, is named by that `#`; `sslrootcert` adds where a private CA is trusted: on Linux, where `native-tls` is OpenSSL, in the system's trusted roots, or in `SSL_CERT_FILE`, which `openssl-probe` reads in the process that dials only: a Sandbox's daemon starts with a cleared environment; on macOS, where it is the Security framework, which reads no such variable, in the login or system keychain); `sslmode=require` verifies the server's certificate chain and host name (the engine's `native-tls` connector, with its defaults), so `verify-ca` and `verify-full` are refused rather than dialled; any refusal of a URL holding a `#` names `%23`. The refusal's fix (`connect::refuse_url`) names `<url>` and `<user>`, never URL text: a URL that holds a login gets `layerfs store connect <s> <url> --user <user> --password-stdin` on a first connect or when it holds a login, and one refused only for a `#` on a connected Store gets the connect of the address alone. A password not saved is `InvalidInput` with `login::password_fix` | [`postgresql/address.rs`](../../../../control/crates/layerfs-store/src/backend/postgresql/address.rs), [`postgresql/connect.rs`](../../../../control/crates/layerfs-store/src/backend/postgresql/connect.rs), [`postgresql/login.rs`](../../../../control/crates/layerfs-store/src/backend/postgresql/login.rs) `dial` |
| Every byte of the user and password outside `A-Z a-z 0-9 - . _ ~` is percent-encoded | [`postgresql/address.rs`](../../../../control/crates/layerfs-store/src/backend/postgresql/address.rs) `percent` |
| Put in again on each call; the full URL is never written to a record, log, trace or `Debug` output | same; [`machine/frame.rs`](../../../../control/crates/layerfs-sandbox/src/route/machine/frame.rs) `decode` |
| The daemon runs `--config <setup file>`; the setup is in neither its arguments nor its environment; `DaemonStore` prints `url` as `[redacted]` | [`spawn/daemon.rs`](../../../../control/crates/layerfs-sandbox/src/spawn/daemon.rs), [`store.rs`](../../../../engine/crates/layerfs-protocol/src/provision/store.rs) |

#### A running daemon and a changed address or login

A daemon dials what its setup file held when it started. When `store connect`
changes the Store's address, user or password, a running daemon keeps the
earlier one, and `store connect` itself ends none. The Store's next mount in
that Sandbox settles it, under the guard every mount of the Sandbox holds
(Ephemeral-AI-Lab/layerfs#1277):

```text
 mount -> the daemon answers -> its daemon.setup (0600) names this mount's URL?
   yes                                   used
   no, it holds no Workspace             to be replaced
   no, it holds some                     Unavailable, naming them; --force: to be replaced
   only synchronous_commit differs       to be replaced when it holds none, else used
   its setup cannot be read              used

 to be replaced -> this side reaches the server this mount names?
   yes                                   ended with what it holds; a new one starts
   no                                    Unavailable; nothing is ended, --force or not
```

| Rule | Source |
| --- | --- |
| The two URLs are compared in memory on the side that runs the Sandbox, then overwritten; the refusal of a daemon in use names neither address nor login | [`place.rs`](../../../../control/crates/layerfs-sandbox/src/route/place.rs) `dials` |
| A daemon holds none when no Workspace of its Store is recorded and it says so itself: a mount that could not be released is recorded nowhere, and one that does not say is not idle | `dials_this`, `holds_none` |
| The server is checked before the daemon is ended: it answers with this login, is the same Store and holds the project. Only a mount that is to replace a daemon for its address, login or setting, or one of an older build, `--force` or not, makes it: any other daemon that gave no answer in time is ended by `--force` with no such check, whatever it dials | `reaches` in [`place.rs`](../../../../control/crates/layerfs-sandbox/src/route/place.rs) and [`send.rs`](../../../../control/crates/layerfs-sandbox/src/route/machine/send.rs) |
| The check holds the Sandbox folder's guard, so other mounts, unmounts and removals in that Sandbox wait for it: at most 5 s, or the URL's `connect_timeout`, for a server that takes no login, and 5 s more for one that takes it and then says nothing. Each such mount waits anew. The check has a connection of its own, which closes with its answer or at that limit (`closes_after`), so a refused mount leaves no thread and no session behind and no other call waits on it | `reach_in_time` in [`reader.rs`](../../../../control/crates/layerfs-store/src/backend/postgresql/reader.rs) |
| `store connect` writes `dial_revision`, 16 random bytes in hex and no secret, when the address, user or password changes (`login_revision` changes on every connect) | [`connect.rs`](../../../../control/crates/layerfs-store/src/backend/postgresql/connect.rs) `Update::save` |
| The Sandbox's entry of the daemon keeps the revision of the last mount placed on it (`dials`), told by the mount's answer or by `placed` in its refusal; the doctor compares the two (`daemon.login`) and asks nothing. It says nothing of a mount placed by a worker of a build before `dials` that kept the earlier daemon, of a daemon whose setup file could not be read, or after a `store connect` that ended between saving the login and the revision; the next mount still compares the two URLs | [`entry.rs`](../../../../control/crates/layerfs-sandbox/src/record/entry.rs), [`probe/daemon.rs`](../../../../control/crates/layerfs-inspect/src/doctor/probe/daemon.rs) `login` |
| A remaining limit: two logins have no order, so a mount that read the login before a `store connect` saved the new one takes a daemon of the new login for another. While the earlier login still works, it ends that daemon when idle, and with `--force` one in use too, whose Workspaces' changes not committed are lost; without `--force` it is refused. The next mount settles it | |
| A daemon that can make no session at all (the server is down, or the password was changed there only) refuses the mount `Unavailable` in plain words, with `layerfs store get <store> --with live` as its fix | [`open.rs`](../../../../control/crates/layerfs-store/src/backend/postgresql/open.rs) `daemon_session_refused` |

If the earlier address or login stops working, the daemon may be unable to
Commit or release a mount intent. Restore access before trying to preserve
edits. `layerfs workspace unmount <workspace>` destroys uncommitted changes
and can leave cleanup pending. Check the reported Commit outcome and
[cleanup instructions](../../api/sdk/workspace.md#workspaceunmount).

#### Held sessions in the host worker (#819 P-B)

A Store record written by `store connect` (new or updated) carries
`login_revision`: 16 random bytes in hex, not a secret, new on every such
write and never reused. The CLI plans bounded reads for SQLite and
PostgreSQL in the same [host read route](../../../../control/crates/layerfs-store/src/admin/host_worker/read.rs).
Each worker still validates its own envelope. The CLI's bounded reads (the host worker's read
list, [Host worker bootstrap](../README.md#host-worker-bootstrap)) send the
saved password with that revision to the host worker
(`store.postgresql_read`). Under the Store's lock the worker re-reads the
record and refuses `Conflict` unless the revision matches, the record is
unblocked and the host is admitted. It then takes a held read-only session
([`postgresql/pool.rs`](../../../../control/crates/layerfs-store/src/backend/postgresql/pool.rs)),
probing it if it was idle, and only with the session in hand takes the
call's lease, under the Store's lock with the record checked again; it runs
the call once and drops the lease when the call ends. A read waiting for a
session, or for its probe, holds no lease, so `store disconnect` and
`store upgrade` are never held off by a read that has not started.

| Rule | Value |
| --- | --- |
| Session identity | Store key, login revision and the address dialled with the sent password. Revisions have no order; the record does: a call naming another revision than the sessions' is compared, under the Store's lock, with the record's current revision. The current one replaces the old identity (idle sessions close, lent ones close when they come back); any other is refused `Conflict` with nothing run and the sessions untouched, so a late call admitted before a rotation never displaces the newer login |
| Retire | `store connect` (update) and `store disconnect` send `store.postgresql_retire { store, revision }` naming the revision they replaced or removed, past their own locks, to a running worker only. The worker never retires the record's current revision; a lost retire changes nothing, since the record comparison refuses the old revision anyway |
| Before reuse | one Light check within 5 s on one held session ([engine](../../engine/store/postgresql.md)). What a read asks for first (`first_read`: a file read's history context, else the project by its name) goes in the same message once the session has prepared its statement, so a repeated read pays one round trip for both; the call finds it answered. If the check fails, every idle session of the Store closes, that reply with them, and the call opens exactly one new session. This is a route decision, as a mount reader's `usable()` is, taken before the call's lease and with at most that one read sent: nothing is retried |
| After the call | `Unknown` or `StaleStore` drops the session; any other outcome keeps it. A guard gives the session's slot back on every path, a panic included |
| Bounds | 4 sessions per Store and 8 per worker process, idle, lent and reserved (owner, 2026-11-27); an idle session of another Store closes to make room; idle ones close after the open-Store reaper's idle time, and on drain. A read starts only once it holds one of its Store's slots (a reservation, taken without waiting); nothing waits inside the pool. The slot is taken before the read's record is checked, so a read refused there may have closed another Store's idle session, which that Store's next read replaces with one login |
| Threads | an ordinary thread reads the request, checks it and hands a PostgreSQL read to the worker's own PostgreSQL lane (8 threads, up to 64 reads handed over and unanswered), so PostgreSQL reads never hold an ordinary thread or slot. A read its request alone refuses (another worker generation, an invalid request ID, a method the route does not serve, arguments `serve` would refuse) is answered on the ordinary thread with the refusal the lane would give, and takes no lane place or slot; a handed-over request keeps only the fields a host request is read by, so each is small ([per-lane memory](../machines/workers-and-reach.md#host-worker-exchange-20-implementation-plan)). A lane thread starts the oldest queued read whose Store has a free slot. A read of a busy Store waits in the queue, on no thread, and a Store whose sessions are stuck never holds the threads another Store's reads need. Lane threads sleep until a read is queued or one ends; nothing wakes them on a timer. Queued reads whose caller has closed its socket (end of file, hang-up or error; bytes the caller sends are not a close) are dropped unrun before any queued read starts and whenever a read is handed over |
| Full lane | at 64 unanswered reads the ordinary thread answers the read at once `Unavailable` (`detail { state: postgresql-reads-full, reads: 64 }`), naming the load, and never waits on the PostgreSQL lane. The answer comes after the request was read; §8.5 allows that because nothing of the read ran |
| Password lifetime | the worker reads no secret from its environment or the home and writes none. One helper ([`layerfs_home::wipe`](../../../../control/crates/layerfs-home/src/secret/wipe.rs)) overwrites a buffer's whole allocation, spare capacity included, between compiler fences; control forbids `unsafe` code, so these are ordinary writes that `black_box` makes likely to stay, not guaranteed as `write_volatile` would be. Overwritten before they are freed: a host frame that carries a login (`args.password`), once decoded or sent, and the CLI's trial frame that checks the request fits, in the worker and in the CLI; the decoded request in the worker once answered, refused or dropped unrun, and the CLI's request value on every path; the address dialled with the password, built in a buffer sized so it never grows, once the call ends or when it is refused; the pool's copy of a Store's address when its identity is replaced or its last session closes; the URL handed to a session's open once it is open; the saved login `store connect` kept to put back, the password a connect was given and the address it dialled, the saved password a call read, and the copy and text of a saved login as it is written or read. Still holding a copy, not overwritten: the PostgreSQL client's parsed settings (the check that reads the dialled address back, and each open session's, kept while it lives, as reconnects within it need them) and its authentication exchange; JSON printing and parsing internals; and freed allocator memory of those. A core dump cannot hold any of them (below) |
| Core dumps | the host worker sets `RLIMIT_CORE` to 0 before it reads its first request; on Linux it also clears `PR_SET_DUMPABLE` as soon as it decodes its first PostgreSQL request, before any session holds the password, so another process of the user cannot read or trace it from then on. The request frame holding that first password is decoded just before; setting the flag at start would hide every worker's environment from the check that proves it cleared. macOS has no non-dumpable flag: there only the core file limit is set, and a debugger of the same user can still attach |
| Upgrade | `store upgrade` renews the login revision when it writes its `op` (§8.7) and sends the worker `store.postgresql_retire` for the revision it replaced, past its locks. While `op` stands the worker admits no PostgreSQL read; a call admitted at the old revision is refused `Conflict`, and no session held before the upgrade serves after it. A record with no revision gets none and stays direct |
| Ping | the worker's ping and `machine doctor`'s ping evidence report `postgresql { stores, idle, lent, writes, reads, queued }`: `lent` counts slots reserved or lent, `writes` the write slots among them, `reads` the calls (reads and single-change writes) handed over and unanswered, `queued` those not yet started |
| Login order | `store connect` saves a new password before it writes the record with the new revision, so a revision is never visible without its password. When the record cannot be written, an update puts the saved login it replaced back and a first connect removes the one it saved; a put-back or removal that fails is said in the refusal |
| Records without a revision | 2.0 keeps no compatibility path for them: such a record stays on the direct route (P-A) until `store connect` is run again |

#### Held write sessions (#819 P-B writes)

The CLI's file writes (`write`, `edit`, `mkdir`, `rm`, `cp`, `mv`, `apply`)
and metadata writes (`branch fork`, `remove`, `merge`, `publish`, `project
hide-path`) on a PostgreSQL Store whose record holds a login revision go to the host
worker as `store.write`, the request the SQLite host route sends, with the
record's `login_revision` and the saved password added
([`write.rs`](../../../../control/crates/layerfs-store/src/admin/host_worker/write.rs)).
The route is chosen before anything is sent, under the same conditions as
a read: the CLI, the host machine not stopped, the record unblocked and
the request within the host envelope; any other write stays direct (P-A).
The worker admits a write as it admits a read (the record re-read under
the Store's lock, the revision compared, the lease taken only once a
session is in hand) and runs it once on a held write session
([`postgresql.rs`](../../../../control/crates/layerfs-store/src/admin/host_worker/postgresql.rs)
`serve_write`).

| Rule | Value |
| --- | --- |
| Session | a writable Store service (`StoreService::open_postgres`): its writer (reopen enabled, #817), its lane connection, its control reader and the Workspace readers its calls' private Workspaces open and hand back, with its own private overlay directory. A session is of one kind: a read session never serves a write, nor a write session a read. It is lent to one call at a time; closing it stops its overlay owner and removes its directory |
| Bounds | the same 4 sessions per Store and 8 per process, both kinds counted, idle, lent and reserved. Write slots lent at once are at most 2 per Store and 4 per process (half of each bound), so reads always keep the other half; an idle session of the other kind, of this Store or another, closes to make room |
| Before reuse | the same one Light check, on the write session's writer (`postgres_session_current`). A failure closes every idle session of the Store, both kinds, and the call opens one new write session: a route decision before any byte of the write is sent |
| After the call | `Unknown` or `StaleStore` drops the write session; any other outcome keeps it, also a refusal whose overlay broke, which ended with its call. An uncertain outcome is recorded before its answer, as on the SQLite route ([host worker exchange](../machines/workers-and-reach.md#host-worker-exchange-20-implementation-plan)) |
| Single-change writes | read by an ordinary thread, their header checked there (`host_write::header`), and handed to the PostgreSQL lane, as a read is: they never run on an ordinary thread, so one waiting on a held Store writer (the publication lane, up to its `lock_timeout`, 30 s) holds no ordinary thread. The lane starts one only when its Store and the process have a free write slot, so at most 4 lane threads wait on writers and the other 4 keep serving reads |
| Streamed writes | `write` and an unscoped `apply` come in on the write socket and wait for a write thread as on the SQLite route; a write thread starts the oldest waiting write that can start: a SQLite write, or a PostgreSQL write whose Store has a free write slot, taken then. One that has none waits with nothing sent but its request, and later writes start meanwhile |
| Outcome boundary | unchanged from the SQLite route: a worker lost before the input's end is sent leaves the write `Unavailable`, nothing committed; after the end, `Unknown`. A session lost in flight (a server restart, a terminated backend) ends that write alone: `Failed`, with nothing changed on the Branch, before its Commit, and `Unknown` once the Commit may have happened; waiting writes run once on new sessions, or are refused before anything is sent when no session can be opened. A new session (read or write) the server refused is said plainly, its code still `Failed` (`postgresql::open::new_session_refused`): "the PostgreSQL server refused a new session (it may be restarting, or the database, user or password changed); nothing was sent and nothing was committed" for the engine's `Refused { status: "Rejected" }`, "no new session to the PostgreSQL server could be made (it may be restarting or unreachable); …" for `"Closed"`, with the fix `layerfs store get <store> --with live`; the message names no address or login. Nothing is resent |
| Password copies | the CLI's request value and trial frame as for a read; the encoded request frame once sent on the write socket; the worker's decoded request and each held write's arguments once answered or dropped. A write session's reader factory keeps one copy of the dialled address for the readers it opens, while the session lives |
| Connections | one write session holds its writer and, while used, its lane connection and control reader, plus the readers its calls open and keep idle; up to 4 write sessions per process (8 with idle ones) on top of the read sessions. All of them count against the server's `max_connections` |

Memory: a held session keeps its Store service's caches (up to 16 MiB of
immutable objects, filled only as its calls read: at most 128 MiB for a
worker's 8 sessions), at most 1 MiB of storage caches that its last file read
left for the next, and, while a call runs, that call's private overlay
(4 MiB page cache); a write's streamed input is read in bounded frames as
on the SQLite route. No buffer grows with the file, the list of changes or
the number of writes.

The URL is never rewritten for a machine; which URLs a machine refuses is
[Reach](../machines/workers-and-reach.md#reach-reachrs).

## Related

- [Stores and projects](README.md): records, routes and leases.
- [Machines: workers and reach](../machines/workers-and-reach.md): `store.file`, `store.reach` and the loopback refusal.
- [Backups](../backups/README.md): `Stage` and `Unstage` for `backup.create`.
- [Store: SQLite](../../engine/store/sqlite.md), [Store: PostgreSQL](../../engine/store/postgresql.md): what the engine opens.
- [API: store](../../api/sdk/store.md).

