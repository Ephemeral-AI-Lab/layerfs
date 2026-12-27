# Control

> **Status:** Current architecture guide for LayerFS 2.0.0; maintained with the source.

The [experimental Windows control crate](../../../control/crates/layerfs-windows/src)
selects a private native home and launches the [WinFsp daemon](../engine/kernel-routes/winfsp.md#route-and-ownership)
once per Workspace. Init, fork, doctor and mount resolve either native
provider from the Store name. The owner daemon serves status, Commit,
checkpoint and terminal unmount for both. Recovery requires a released
owner lease and reuses the registered device and case settings. Pending
recovery checks the base before replacing the endpoint. A fresh mount
can request an [idle checkpoint timer](../engine/kernel-routes/winfsp.md#automatic-exports).
A restore always starts with that timer off.

[Windows PostgreSQL connect](../../../control/crates/layerfs-windows/src/postgres.rs)
verifies a single endpoint and the supplied role. The driver parses both
the login-free address and the caller's resolved URL. A new Store gets
`synchronous_commit=local` by default. A reconnect retains the setting
unless explicitly changed. A role or address change requires a new
password from stdin. Existing schemas require full validation of the
catalog and binding. A missing schema may be created once for a new
Store. A dry run creates neither schema nor Store record. Home creation
by the CLI is independent of that check.

A protected NTFS directory holds `pg-authority` and a separate
`login.dpapi` protected with the current Windows user's key and the Store
identity as entropy. Only the caller unlocks it. A short home writer
lock covers the final duplicate binding and revision checks and publication,
never PostgreSQL I/O. First registration renames a staged private directory.
A credential update replaces just the encrypted login. A failed local
registration after schema creation reports the remote effect. Nothing
automatically drops or re-creates that schema.

For the opt-in [SMB route](../../../control/crates/layerfs-windows/src/smb), the private Windows registration selects an independent WSL home. The Windows owner forwards management calls to the Linux CLI, which uses the Linux host Workspace and local SQLite Store. A mount-scoped Samba process exports only that Workspace. Guests receive data access through a SID-restricted invitation. Store access, Commit and unmount stay with the owner. With `--file-acls` the NT token carries the local account SID, and share access limits and file DACLs both apply. An SMB owner holds a non-shareable writer lease. Explicit pending recovery after a Windows owner or Samba failure requires the live Linux Workspace ID, project, Branch, path, FUSE device, kernel boot identity and an unmoved base. The replacement owner starts with no guests. See [operation and limits](../../../tools/windows-smb/cli.md).

A fresh [SMB mount](../../../control/crates/layerfs-windows/src/smb/owner.rs)
reserves its name before the first WSL call. A missing project or Branch
can be a definitive refusal. The bridge requires the CLI refusal status,
a structured lookup error, no stdout and successful removal of only the
two new empty directories. Only then can the Windows owner withdraw the
matching reservation under its lease. The daemon returns a named lookup
refusal only after withdrawing admission. If the reply is lost or unclear,
the owner preserves the registration for inspection. On failure the
Windows CLI reports the process status and both diagnostic streams,
including UTF-16LE launcher errors. Successful replies require UTF-8.

For normal unmount the owner queries the Linux dirty state before
checking open SMB handles. A busy result leaves the mapping attached.
This check cannot block racing opens. After disconnection Linux still
refuses to unmount a dirty Workspace. The owner retains its registration
and serves status and explicit Commit in that case.

**The question this layer answers:** Which machines, Stores, projects,
Sandboxes and buckets exist, where does each call run, and how does it
reach a machine, a daemon or a bucket?

Control holds the home's records and the management calls, and everything
that reaches a machine or the network on behalf of the engine. Layers are
`core < engine < control < api`: control depends on engine and core;
nothing in engine or core depends on it, and the API layer calls it.

## Picture

Each entity crate keeps records and calls; its driver module
(`layerfs-machine` `platform/`, `layerfs-store` `backup/`,
`layerfs-sandbox` `backend/`) does the work on a kernel, a provider or a
bucket, takes every input as an argument and writes no record.

```text
                     layerfs-inspect             layerfs-workspace
          worker server, inventory, tree,        Workspace calls, exec,
          doctor, machine/Store/project/backup   unmount guard
          calls + checks                                |
                            |                           |
                            v                           |
              +----> layerfs-sandbox <------------------+
              |      records, launch, exec, daemon channel;
              |      backend/: how a Sandbox runs (process, namespaces)
              |             |
              |             v
              +----> layerfs-store
              |      Store and project records and calls;
              |      backup/: how a Store is backed up
              |      (local_folder, minio, r2)
              |             |
              |             v
              +----> layerfs-machine
                     machine records and calls; platform/ (feature
                     machine): where Sandboxes run (host, docker,
                     apple_container, lima)
                            |
                            v
                      layerfs-home
                 (home, records, locks,
                  op, names, secrets, logs)
```

Arrows follow each crate's `[dependencies]`; edges may skip down the chain
(`layerfs-workspace` also reaches `layerfs-store` and `layerfs-machine`
directly), never up. What a machine or a Store reads of the Sandboxes that
use it comes through a trait, `layerfs_machine::MachineUsers` or
`layerfs_store::StoreUsers`, implemented in `layerfs_sandbox::users`.
`layerfs-machine` builds its platform adapters only with its `machine`
feature, which the guest worker's build leaves off
([`layerfs-machine/Cargo.toml`](../../../control/crates/layerfs-machine/Cargo.toml)).

## Topics

| Topic | Crates | What it covers | Pages |
| --- | --- | --- | --- |
| [Home](home/README.md) | `layerfs-home` | Opening a home, layout, record files, locks, the `op` intent, names, secrets, traces and the call log; the inventory of relationships | none |
| [Machines](machines/README.md) | `layerfs-machine` | Machine records and calls; one adapter per platform; the support table | [Platforms](machines/platforms.md), [Workers and reach](machines/workers-and-reach.md) |
| [Stores and projects](stores-and-projects/README.md) | `layerfs-store` (but `backup/`) | Store and project records, placement, leases, the open-Store cache, Store calls | [SQLite and PostgreSQL](stores-and-projects/sqlite-and-postgresql.md), [Projects](stores-and-projects/projects.md) |
| [Sandboxes](sandboxes/README.md) | `layerfs-sandbox`, `layerfs-workspace` | Sandbox records and lifecycle, Workspace calls, exec; the two backends; the inspect route | [Daemon channel and exec](sandboxes/daemon-channel-and-exec.md), [Backends](sandboxes/backends.md), [Inspection](sandboxes/inspect.md) |
| [Backups](backups/README.md) | `layerfs-store` `backup/` | Whole-Store backup to a bucket and restore | [Buckets](backups/buckets.md) |
| [Doctor](doctor/README.md) | `layerfs-inspect` `node/`, `tree/`, `doctor/` | One node tree for `tree` and the read-only doctors: reach and usability of the home, machines, workers, Sandboxes, daemons, Workspaces, Stores, projects and buckets | [Checks](doctor/checks.md), [Findings](doctor/findings.md) |

## Where each call runs

Every call goes through `layerfs-api`'s dispatcher, which hands it to a
control function. That function decides once, from records read under the
entity's lock, where the work runs: in the caller's process, in a
machine's worker, or in a Sandbox's daemon.

| Call | Caller's process | Machine's worker (when the Store's or Sandbox's machine is not local) | Sandbox daemon | Source |
| --- | --- | --- | --- | --- |
| `branch.*`, `commit.*`, `file.*` on a PostgreSQL Store | all of it: URL from the record, password resolved now, under the Store's lease; except the CLI's bounded reads, file writes and metadata writes on a Store whose record holds a `login_revision`, which go to the host worker's held sessions (#819 P-B, layerfs-project#274; every pre-send direct fallback emits a `worker.route` trace event and reason counter in `host_worker::read::route_counts()`, layerfs-project#290 R1; the lists are in [Host worker bootstrap](#host-worker-bootstrap)) | — | — | [`call.rs`](../../../control/crates/layerfs-store/src/admin/route/call.rs), [`postgresql.rs`](../../../control/crates/layerfs-store/src/admin/host_worker/postgresql.rs) |
| the same on a sqlite Store, machine local | all of it, on `store/<s>/store.sqlite` | — | — | [`executor.rs`](../../../control/crates/layerfs-store/src/admin/route/executor.rs) |
| the same on a sqlite Store, other machine | holds the lease, sends the record | `store.call`: opens `<root>/store/<s>/store.sqlite`, holds the lease there | — | `place.rs`, [`serve.rs`](../../../api/crates/layerfs-api/src/worker/serve.rs) |
| `project.init` | checks; walks and copies the folder | `project.stage` (parts), then `project.init` | — | [`init/run.rs`](../../../control/crates/layerfs-store/src/data/project/init/run.rs), [`init/send.rs`](../../../control/crates/layerfs-store/src/data/project/init/send.rs) |
| `project.export` | destination checks, strict local writer, atomic rename | `project.export` streams pinned tree records | — | [`project/export/run.rs`](../../../control/crates/layerfs-store/src/data/project/export/run.rs) |
| `project.delete` | record, durable intent and lock work | `project.delete.admit`, `project.delete`, `project.delete.entry`, `project.delete.release` | — | [`delete/run.rs`](../../../control/crates/layerfs-store/src/data/project/delete/run.rs), `project/family.rs` |
| `store.move` | phases, records, locks | `store.file` steps on the source and target | — | [`backend/sqlite/move_phases.rs`](../../../control/crates/layerfs-store/src/backend/sqlite/move_phases.rs) |
| `store.remove` | records, locks | `store.file` `remove` | — | [`sqlite/remove.rs`](../../../control/crates/layerfs-store/src/backend/sqlite/remove.rs) |
| `store.list`, `store.get` | records only; `--with live`: leases and `store.file` `stat`, compaction record and heads, when reached; `--with stats` opens the Store; `--with format` reads the format from the file's header or one `SELECT` | `store.file` `stat`, when reached; `store.format` for `--with format` | — | [`get.rs`](../../../control/crates/layerfs-store/src/admin/status/get.rs), [`live.rs`](../../../control/crates/layerfs-store/src/admin/status/live.rs), [`list.rs`](../../../control/crates/layerfs-store/src/admin/status/list.rs) |
| `store.compact` | the Store's lease; PostgreSQL dials its URL, a sqlite file here rebuilds in this process | `store.compact` (and `store.cancel` on a second connection): a sqlite file on that machine rebuilds there (spec S6, #42 D5) | — | [`compact.rs`](../../../control/crates/layerfs-store/src/admin/maintenance/compact.rs) |
| `store.upgrade` | the exclusive `op` and the Store's lease; PostgreSQL dials its URL, a sqlite file here upgrades in this process | `store.upgrade` (and `store.cancel` on a second connection): a sqlite file on that machine upgrades there (#804) | — | [`upgrade.rs`](../../../control/crates/layerfs-store/src/admin/maintenance/upgrade.rs) |
| `store.attach` | records; the Store's address and login are dialled here for a locally executing machine | `store.reach`: the machine's check | — | [`src/admin/with_users.rs`](../../../control/crates/layerfs-store/src/admin/with_users.rs) |
| `backup.create` | uploads to the bucket | `store.file` `stage`, `read`, `unstage` | — | [`jobs/create.rs`](../../../control/crates/layerfs-store/src/backup/jobs/create.rs) |
| `machine.*`, `store.create`, `store.connect`, `store.disconnect`, `store.detach`, `backup.connect`, `backup.disconnect`, `backup.list`, `backup.restore` | all of it | — | — | [Machines](machines/README.md), [Backups](backups/README.md) |
| `sandbox.create`, `sandbox.remove` | records, intent | `sandbox.host` with the internal host ops `sandbox.create` and `sandbox.close` (the worker runs the same host code on its own `linux-host`) | started, stopped | [`send.rs`](../../../control/crates/layerfs-sandbox/src/route/machine/send.rs), [`remove.rs`](../../../control/crates/layerfs-sandbox/src/lifecycle/remove.rs), [`machine/call.rs`](../../../control/crates/layerfs-sandbox/src/route/machine/call.rs) |
| `workspace.mount`, `commit`, `unmount`, `status` on a forwarded Sandbox | dials the daemon directly | — | serves it | [`direct.rs`](../../../control/crates/layerfs-sandbox/src/route/direct.rs) |
| the same, not forwarded | — (local machine: dials the daemon) | `sandbox.host`; the worker dials the daemon | serves it | `route.rs` |
| `workspace.exec` | checks the directory; keeps the command's record when forwarded (route `machine:<name>`) | runs `bash -c` through the Sandbox runtime (always the machine) | — | [`exec/call.rs`](../../../control/crates/layerfs-workspace/src/exec/call.rs) |
| `workspace.cancel` (`--exec E` for one command) | where the record is: here when forwarded (then rides `sandbox.host`) | else here; an unreached worker answers `{outcome: "unknown"}`, nothing changed | — | `workspace/exec.rs`, [`exec/settle.rs`](../../../control/crates/layerfs-sandbox/src/exec/settle.rs) |

| Platform | sqlite Store calls on macOS / Linux / Windows | Workspace calls skip the worker? | Source |
| --- | --- | --- | --- |
| `host` | caller / caller / worker | yes (the daemon is on this host) | [`host/profile.rs`](../../../control/crates/layerfs-machine/src/platform/host/profile.rs) |
| `docker` | worker / worker / — | no: ports publish only at container start | [`docker/adapter.rs`](../../../control/crates/layerfs-machine/src/platform/docker/adapter.rs) |
| `apple-container` | worker / — / — | no: ports publish only at create | [`apple_container/adapter.rs`](../../../control/crates/layerfs-machine/src/platform/apple_container/adapter.rs) |
| `lima` | worker / — / — | yes: an `ssh -L` forward | [`lima/adapter.rs`](../../../control/crates/layerfs-machine/src/platform/lima/adapter.rs) |

The machine whose calls run in this process
([`layerfs_machine::in_process`](../../../control/crates/layerfs-machine/src/route/runs_here.rs):
the built-in machine whose platform's executor is `Local` here, the host machine (`macos-host` or `linux-host`) on
macOS and Linux, none on Windows) is where a sqlite Store goes when
`store create` names no machine, one end of every `store move`, and the
machine a `backup restore` installs on; on a host with none those refuse
`Unsupported`. This computer is never a machine: see
[Platforms](machines/platforms.md#host-platformhost).

`plan` reads no worker record and dials nothing; the first worker call
dials `machine/<m>/worker.json` and a worker not recorded or not answering
is `Unavailable`, naming `layerfs machine start`. A build without the
`machine` feature (the guest worker's) has no adapters: there the guest's own `linux-host` is
local and every other machine a worker. The daemon serves no Store calls:
a mount's caller reads no Store (the daemon finds the Branch by name), and
a status's head read takes the Store's own route
([`executor.rs`](../../../control/crates/layerfs-store/src/admin/route/executor.rs),
[`direct.rs`](../../../control/crates/layerfs-sandbox/src/route/direct.rs)).
Store calls in a process pass the engine's kernel guard
([Stores and projects](stores-and-projects/README.md#invariants)). The
worker and daemon wire records are in [Bridge](../engine/bridge/README.md)
and [Workers and reach](machines/workers-and-reach.md).

## Extension points

Each is one crate-private sealed trait with no default methods, reached
through one exhaustive `match`; there is no public provider trait,
registry or factory.

| To add | Trait and match | Touch | Source |
| --- | --- | --- | --- |
| a platform | `Adapter`, `adapter()`; facts in `Platform::profile()` | `platforms/<p>/` (`profile.rs`, `adapter.rs`), one `Platform` variant, its `support.rs` rows, conformance arms | [`adapter.rs`](../../../control/crates/layerfs-machine/src/platform/adapter.rs), [Platforms](machines/platforms.md#adding-a-platform) |
| a Sandbox backend | `BackendAdapter`, `adapter()` | `backend/<b>/`, one `Backend` variant, one arm, one record type | [`backend/adapter.rs`](../../../control/crates/layerfs-sandbox/src/backend/adapter.rs), [Backends](sandboxes/backends.md) |
| a bucket provider | `Driver` (sealed by a private `Sealed` supertrait) | `bucket/<p>/`, one `Provider` variant in [`bucket/registry.rs`](../../../control/crates/layerfs-store/src/backup/bucket/registry.rs) | [`bucket/driver.rs`](../../../control/crates/layerfs-store/src/backup/bucket/driver.rs), [Buckets](backups/buckets.md) |

Every refusal of a platform, host and Store kind comes from the one support
table, and `control/SUPPORT.json` is generated from it
([Platforms](machines/platforms.md#support-table-supportrs)). A new Store
kind or kernel route is an engine change.

## Rules

| Rule | Enforced by |
| --- | --- |
| sqlite Store calls run in a process on the Store's kernel (the caller on the local host machine, else that machine's worker); PostgreSQL Store calls and bucket I/O run in the caller's process (the CLI's PostgreSQL reads and writes in the host worker on this computer); a sqlite Store is on exactly one machine; a PostgreSQL Store is on no machine: its Sandboxes run on every machine whose platform runs them | [`executor.rs`](../../../control/crates/layerfs-store/src/admin/route/executor.rs), [`support.rs`](../../../control/crates/layerfs-machine/src/table/support.rs) |
| Workers listen on loopback behind a secret; one attempt per call, no retry, no replay; an uncertain outcome is reported, never resent | [`guest/client.rs`](../../../control/crates/layerfs-machine/src/route/guest/client.rs) |
| A PostgreSQL password is resolved only in the caller, travels only in one worker request and the Sandbox's private daemon setup file, and is never written to a record, log, trace or `Debug` output; the host worker holds one only while a call or a session of that Store needs it, never on disk, with core dumps off (and, on Linux, not dumpable) | [`keys.rs`](../../../control/crates/layerfs-home/src/secret/keys.rs), [SQLite and PostgreSQL](stores-and-projects/sqlite-and-postgresql.md#credentials) |
| Drivers know nothing of the home and write no records | [`src/platform/mod.rs`](../../../control/crates/layerfs-machine/src/platform/mod.rs) |
| Stored and displayed values do not follow internal renames: the `NativeBackend` adapter is stored and shown as `"process"` | [`process/adapter.rs`](../../../control/crates/layerfs-sandbox/src/backend/process/adapter.rs) |
| sqlite Stores open with the Normal profile (WAL, synchronous=NORMAL), the only SQLite profile; their records carry the label `normal`; Durable execution is `NOT_RUN — disabled by owner until explicit reauthorization` | [`store.rs`](../../../control/crates/layerfs-store/src/admin/record/store.rs) |

The binding code rules for this layer are in the
[control guide](../../../control/AGENTS.md).

## Host worker bootstrap

A machine-enabled CLI on macOS or Linux can start the host worker process through its
internal `worker --host` entry. The host worker endpoint uses the real home's ID
and preserves its directory permissions. The process holds its lifetime lock
from endpoint setup through socket removal. It accepts ordinary and management
connections on separate Unix sockets, and checks the peer UID before exchanging
frames. Its bootstrap stays independent of guest root setup.

The accept loop lets the kernel hold ordinary connections once all 16
ordinary slots are occupied. Eight ordinary threads and two independently
reserved management threads serve the admitted connections. Admission uses a
fixed queue and a capped frame with an absolute deadline. The management
socket reports worker identity and can request a drain even when every
ordinary thread is occupied. The drain fences new operations, closes both
listeners, and joins admitted connections before releasing the lifetime lock.
The idle drain starts after 60 seconds without an admitted call, checked every
five seconds. Connections that never submit an authenticated operation leave
the idle deadline unchanged.

The CLI can route bounded local SQLite reads to the host worker after
argument and scope checks: `file.read`, `file.stat`, `file.list`,
`file.glob`, `file.grep`, `file.history`, `file.blame`, `commit.get`,
`commit.list`, `commit.diff`, `branch.list` (which also answers
`branch.get`), `project.stats` and the Store-wide `store.stats`
(`ReadMethod`: one list, with its argument and answer checks, for both
Store kinds; layerfs-project#274). Each answers within the engine's own
reply budget (48 KiB, 64 KiB for commit and branch list pages), far below
the worker's 1 MiB reply frame.
The envelope contains the Store and project names and the allowlisted
read arguments. The worker resolves the binding and checks the current
Store record under its admission lock. An endpoint path or request that
does not fit uses the direct route, chosen before dialing. An error reading
the worker's home identity is a definite refusal before any send. If operation
bytes may have been sent and no valid reply arrives, the caller reports
`Unknown` with a request ID, including when a success payload fails the
requested method’s schema. The caller owns the single public audit line.
A stdout failure after a complete result reports the known call outcome.
The same reads on a PostgreSQL Store
whose record holds a `login_revision` go to the same worker
(`store.postgresql_read`, #819 P-B) with the saved password and that
revision in the authenticated request. The worker re-reads the record under
the Store's lock, refuses another revision `Conflict`, takes the call's
lease for the call alone and runs it on a held session
([credentials](stores-and-projects/sqlite-and-postgresql.md#credentials)).
A record without a revision, a stopped host machine, or a request that does
not fit stays direct (P-A), chosen before dialing.

The CLI routes `file.write`, `file.edit`, `file.mkdir`, `file.rm`,
`file.cp`, `file.mv` and `file.apply` on the same Stores to the worker as
one `store.write` request each (S2.2). For `file write` and an unscoped
`file apply`, the CLI opens its stdin or `--from` input but leaves it unread
when the Store looks eligible. At the call boundary an eligible call
streams that input in bounded frames, and any other call reads it whole
and runs directly, as before. A single-change write sends one request
frame when it fits 64 KiB, and otherwise runs directly. The worker
commits only after it has read the input's end frame. A failure before the
caller has written that frame commits nothing and is a definite refusal
(the worker's own, when it refused early). After it, a lost or invalid
answer is `Unknown` with the request ID. An engine-uncertain outcome and
an answer the worker could not deliver are kept under
`machine/<host>/retained/` and reported by `machine.worker.retained`.
SDK calls, PostgreSQL writes and guest Stores use their existing routes.
The non-streaming metadata writes `branch.fork`, `branch.remove`,
`branch.merge`, `branch.publish` and `project.hide_path` go to the worker
the same way on both Store kinds, as one `store.write` request with no body
(`METADATA_METHODS`); `branch.remove` and `project.hide_path` run under the
home's place view there, as they do directly. Each answer is checked
against its method's success shape; one that fails it is `Unknown` with
the request ID, never run again.
See the [host exchange](machines/workers-and-reach.md#host-worker-exchange-20-implementation-plan).
