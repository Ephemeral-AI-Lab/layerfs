# Checks

> **Status:** Current architecture guide for LayerFS 2.0.0; maintained with the source.

The check-code catalogue of the [doctor](README.md): every code a probe can
give, what each kind's probe reads, the invariants the codes stand for, what
left the doctor, and where LayerFS removes leftovers itself. The codes have
one source, `CHECKS` in
[`probe/checks.rs`](../../../../control/crates/layerfs-inspect/src/doctor/probe/checks.rs);
this page and `calls.json` `doctor.checks` are tested against it
([`check_codes.rs`](../../../../control/crates/layerfs-inspect/tests/doctor/check_codes.rs)).

| | |
| --- | --- |
| Source | [`layerfs-inspect/src/doctor/probe`](../../../../control/crates/layerfs-inspect/src/doctor/probe): one file per kind, a folder for a probe with helpers (`home/`, `machine/`, `store/`) |

## Check codes

A code is `<kind word>.<check>`. Rows are in `CHECKS` order: by kind in the
order of the [ten kinds](README.md#the-ten-kinds), each kind's codes in the
order its probe runs them. A node with several findings answers the first in
this order; the next shows once that one is fixed.

| Code | Kind | Statuses | Meaning |
| --- | --- | --- | --- |
| `home.layout` | home | error | the home's folder layout is not current: not a LayerFS 2.0 home, a machine's worker root, a home's data with no `layerfs.json`, or an id its records' provider names disagree with |
| `home.record` | home | error | a record cannot be read (one finding, the first unreadable record); a record rewritten during the read can show once, and a rerun clears it |
| `home.disk` | home | warning | under 2 GiB free at the home |
| `machine.provider` | machine | error, notice | the provider is silent (an Engine that does not answer), the VM missing or broken (error), or stopped (notice); a machine a Store or Sandbox names with no record and not built in is missing |
| `machine.daemon` | machine | error, warning | on the host machine: the daemon beside this CLI (`<cli dir>/layerfs-daemon`, on Linux its bundle's, or the one of the build folder the internal `LAYERFS_BUILD` names) cannot be located (error), is missing or not executable, or is of another build (warning); no machine record's `daemon` is read |
| `machine.allow_other` | machine | notice | on the host machine of a WSL2 Linux, when the daemon beside this CLI is fine: `/etc/fuse.conf` does not hold `user_allow_other` (or cannot be read), so `workspace mount --host --allow-other`, which Windows programs need to open a host mount through `\\wsl.localhost`, would be refused; the message names the line and the daemon's commands that add it without joining it to a last line that has no newline; for a file it cannot read, which those commands would append to blind, it asks to make the file readable instead (#1227). Nothing is written ([`machine/share.rs`](../../../../control/crates/layerfs-inspect/src/doctor/probe/machine/share.rs), #1207) |
| `machine.bundle` | machine | error | on a worker machine: the sealed bundle for this version is missing |
| `machine.disk` | machine | warning | under 2 GiB free on the data disk |
| `worker.answer` | worker | error | the worker does not answer an authenticated hello within 5 s |
| `worker.build` | worker | error | the worker answers and is of another build (protocol or bundle); its Sandboxes are `not_checked`, blocked by it |
| `worker.retained` | worker | notice | the worker retains write records (outcomes a caller may not know). Only the host worker kept them, and the host machine has no worker node since #900, so no probe reports it; the check stays in the catalog |
| `sandbox.runtime` | sandbox | error | the runtime is not the recorded one: pid, start time and boot, never pid alone. A worker's own record of a Sandbox it started has a `runtime_id` and no `id`, so it counts as a runtime there, and only there: under a worker's root the record's state is read as is (`in_worker`, `SandboxRecord::status_in_worker`), because the worker has no machine records. A home record with a `runtime_id` and no `id` is a create that has not answered (on `native` the start writes it first) and has no runtime (`broken` `missing`, as Workspace writes refuse it); a record that `ended()` wrote (`id: null`) still has no runtime |
| `sandbox.network` | sandbox | error | a running namespaces Sandbox's network is not there: its own namespace, its host end `lfs<id12>` with its recorded address |
| `daemon.ended` | daemon | notice | no daemon of its Store is recorded in its Sandbox's folder or, on the host, its endpoint says definitively that the recorded daemon is gone ([daemon liveness](../sandboxes/README.md), one-root §3.4a: missing keys, nothing listening, identities refused or another instance; it ended itself idle, crashed or was killed; a daemon that does not answer in time is busy and reads `not_checked` `timeout` or answer lost, never `ended`): ended: its Workspaces are closed and it is replaced at the next mount. Its Workspaces are then `not_checked`, blocked by it. A worker probes the daemons of the Stores the caller's home records (`stores`) and those its own folder records |
| `daemon.answer` | daemon | error | the daemon does not connect, authenticate or answer Hello within 5 s (in a Sandbox other than the host environment; the host's is `daemon.ended`) |
| `daemon.phase` | daemon | warning, error | the daemon is installing or starting (warning) or retains a startup failure (error) |
| `daemon.store_session` | daemon | error | Hello's `store_session` is quarantined, uncertain or stale (`StaleStore`): the daemon cannot read its Store |
| `daemon.login` | daemon | warning | the daemon is fine by itself, but was started before `store connect` last changed its PostgreSQL Store's address or login, so it may still dial the earlier one ([a changed login](../stores-and-projects/sqlite-and-postgresql.md#a-running-daemon-and-a-changed-address-or-login)). Told from the home's records alone: the Store's `dial_revision` and the Sandbox's entry of the daemon |
| `workspace.listed` | workspace | error | a recorded Workspace is not listed by its daemon, or a listed one is not recorded |
| `workspace.root` | workspace | error | the daemon does not report a ready kernel mount for the Workspace |
| `workspace.activity` | workspace | error | an uncertain outcome, a mount that a failed request stopped, or retained custody (Ephemeral-AI-Lab/layerfs#747) |
| `store.connection` | store | error | the Store cannot be connected to or logged in to within 5 s (a sqlite file not where its record says; a PostgreSQL server silent, refusing the user or the saved password) |
| `store.identity` | store | error | the Store's id does not match its record |
| `store.format` | store | error | the Store's format is not this build's |
| `store.mount_holders` | store | error, notice, not_checked | a live mount holder this home owns whose `liveness` is not `live` (error); holders of another home on a shared Store (notice); more than 64 rows (`not_checked`, `reason: incomplete`) |
| `store.backup` | store | notice | a linked bucket's backup heads are behind the Store's |
| `store.leftovers` | store | warning | the Store's record holds a dead owner's `op` or a leftover of an ended operation: the maintenance call it names (`store compact`) settles and deletes them; the doctor does neither ([Store leftovers](#store-leftovers)) |
| `store_reach.connection` | store_reach | error | the machine cannot reach the PostgreSQL Store (worker op `store.reach`, 5 s) |
| `project.record` | project | error | the project's record cannot be read |
| `project.listed` | project | notice | the Store lists a project the home does not record (a stray entry) |
| `project.manifest` | project | error | the project's manifest, in the copy its Sandboxes read, is missing or incomplete (Ephemeral-AI-Lab/layerfs#749) |
| `bucket.reach` | bucket | error | the bucket does not answer one signed request within 5 s |
| `bucket.credentials` | bucket | error | the bucket refuses the credentials, or they cannot be read |

A `not_checked` verdict names a code only when one check was tried
(`store.mount_holders` past 64 rows); a blocked node or a node whose probe
gave no verdict (`timeout`, `busy`, `lost`, `cancelled`) carries
`blocked_by` or `reason` instead ([findings](findings.md#the-finding)).

## What each probe reads

Probes are thin: the facts come from the entity crates, and a probe maps them
to one verdict. None takes a lock, writes a record or scans data (D1).

| Kind | Reads | Budget | Source |
| --- | --- | --- | --- |
| home | the layout (`layerfs.json`, the folder's shape), every record parsed, the provider-name cross-check, the host install and its build stamp, `df` at the home | 5 s | [`probe/home/`](../../../../control/crates/layerfs-inspect/src/doctor/probe/home) |
| machine | provider state (`layerfs_machine::status::{live, state}`), the daemon executable and stamp (host, native) or the sealed bundle and recorded daemon (worker machines), free space on the data disk | 5 s | [`probe/machine/`](../../../../control/crates/layerfs-inspect/src/doctor/probe/machine) |
| worker | one authenticated hello (protocol, bundle) of a worker machine's worker | 5 s | [`probe/worker.rs`](../../../../control/crates/layerfs-inspect/src/doctor/probe/worker.rs) |
| sandbox | runtime match by pid, start time and boot; a namespaces Sandbox's network | 2 s | [`probe/sandbox.rs`](../../../../control/crates/layerfs-inspect/src/doctor/probe/sandbox.rs) |
| daemon | channel connect, auth, Hello with `store_session` | 5 s | [`probe/daemon.rs`](../../../../control/crates/layerfs-inspect/src/doctor/probe/daemon.rs) |
| workspace | the paged `sandbox.doctor_workspaces` list (32 rows a page) with whether the daemon records its kernel mount as mounted and what stopped the mount, if anything did | 5 s | [`probe/workspace.rs`](../../../../control/crates/layerfs-inspect/src/doctor/probe/workspace.rs) |
| store | connect, login, id and format (a sqlite Store on a worker machine through the worker op `store.diagnose` cut `schema`); live mount holders with the `liveness` `store repair-mount-holders … preview` gives; linked buckets' backup heads; last, from the record and this computer's files, a dead owner's `op` and the Store's `leftovers` with their sizes (`store.leftovers`) | 5 s | [`probe/store/`](../../../../control/crates/layerfs-inspect/src/doctor/probe/store) |
| store_reach | the worker op `store.reach` on that machine | 5 s | [`probe/store_reach.rs`](../../../../control/crates/layerfs-inspect/src/doctor/probe/store_reach.rs) |
| project | its record, the Store's project list, the manifest its Sandboxes read (the worker's copy for a sqlite Store on a worker machine) | 2 s | [`probe/project.rs`](../../../../control/crates/layerfs-inspect/src/doctor/probe/project.rs) |
| bucket | one signed request (`layerfs_store::backup::bucket::probe`) | 5 s | [`probe/bucket.rs`](../../../../control/crates/layerfs-inspect/src/doctor/probe/bucket.rs) |

A mount holder is "owned by this home" when its row names a Sandbox this
home records or recorded; only those can be orphan, and whether one is
orphan is the repair call's own `liveness`, not a second rule in the
doctor, so a healthy docker Workspace's holder is never reported. An orphan holder raises an error on the Store while project checks continue.
The doctor offers settle and release only when the preview proves the holder
is dead. An uncertain holder may still protect a live mount.

## Invariant catalogue

Each invariant the doctor stands for, the node that owns it and the code
that reports a breach.

| Invariant | Owner node | Check |
| --- | --- | --- |
| Every record parses and names a known machine | home | `home.record` |
| A machine named by a Store or Sandbox has a record or is built in | machine | `machine.provider` (missing) |
| The worker is this build's | worker | `worker.build` |
| A Sandbox's runtime is the recorded one (pid, start, boot) | sandbox | `sandbox.runtime` |
| A daemon's Store session is usable | daemon | `daemon.store_session` |
| A daemon dials its Store as the home records it | daemon | `daemon.login` |
| Every recorded Workspace is listed by its daemon, and every listed one is recorded | workspace | `workspace.listed` |
| No Workspace is broken or holds an uncertain outcome | workspace | `workspace.activity` |
| The Store's id and format match its record | store | `store.identity`, `store.format` |
| No dead owner's `op` or leftover waits for a maintenance call | store | `store.leftovers` |
| Every live mount holder this home owns has a Sandbox and Workspace | store | `store.mount_holders` |
| Every attached machine reaches the PostgreSQL Store | store_reach | `store_reach.connection` |
| Every project record is listed by its Store, with a complete manifest | project | `project.listed`, `project.manifest` |

## What is not a doctor check

| Fact | Where it is |
| --- | --- |
| A project's or Store's data (missing or damaged objects) | [`project verify` and `store verify`](../../../versioned/2.0.0/calls.md#data-verification) |
| A bucket's write, read and delete | `backup test-write <bucket>`, which changes the bucket |
| Leftover `lfs*` links, forwarding, the firewall table, Docker volume labels | `machine get --with live`: `network` and `volumes` ([`network.rs`](../../../../control/crates/layerfs-inspect/src/machine/network.rs), [`volumes.rs`](../../../../control/crates/layerfs-inspect/src/machine/volumes.rs)); the worker op `network.inspect` feeds it |
| A SQLite Store's retained operator-audit rows | `store get --with live`: `gc_audit` |
| A machine's recorded state against the observed one | the machine probe reports what it observes; `machine get --with live` refreshes |
| Exec records and orphan Workspace folders | swept by LayerFS ([Leftovers](#leftovers)) |
| What an ended Store operation left on a machine (a Store's `leftovers`) | a check: `store.leftovers`, with the rows and sizes `store get` shows as `leftovers` and `leftover_bytes` ([Store leftovers](#store-leftovers)) |

## Leftovers

What an interrupted operation left on disk, LayerFS removes itself: a later
call sweeps it at a fixed point, and only an entry it can prove nothing
owns. No call lists or removes them and no doctor's answer holds them.
`machine stats --with space` still counts run folders as `other_runs`.

```text
 machine start (worker serve)  ----------> run root sweep (worker root)
 sandbox create on a machine (worker) ---> run root sweep (worker root)
 sandbox create on host machine (this process) -> run root sweep (the home)
 machine load-image, sandbox create --image, when it copies an image:
   PruneGate, own ImageLock -> export containers of free images (Docker)
                            -> image.artifact step "sweep": free images' .tmp-*
 backup create (Creating lock + lease) ---> backup.staging, store.sqlite.backup
 backup restore replacing the Store (lease) -> the same, in the home
 the call that settles an Init, or
   clears its init_staged entry ---------> its incoming/init-<id> copy
 each removal or failure -> one line of <side root>/log/sweep.jsonl
```

Each sweep is one attempt and never fails the call it rides on: a removal
that fails is logged (`{ at, kind, path, outcome: "failed", message }`) and
left for the next sweep, and a removed entry is logged with
`outcome: "removed"` (and `bytes` when measured). The run root sweep stops
after 20,000 directory entries or 2 s (`BOUNDS`); the image sweep gets the
same time bound; a removal already started finishes. A sweep takes no lease
or daemon connection of its own, follows no link, never opens a Store's
files, a lock file or an overlay database, never enters a run folder's
`workspaces/` while only listing it, and does not descend into a directory
on another device. What an integration keeps in a home (`secret/`,
`runtime/`, `job/`, `stat/`, `preset/`) is never swept.

| Kind | Entry | Swept by | Removed when (else kept) |
| --- | --- | --- | --- |
| `run_folder` | `run/<name>/` in a side's run root | a worker when it starts serving and before each `sandbox create` it runs; on the host machine, before `sandbox create`; all through [`sweep.rs`](../../../../control/crates/layerfs-sandbox/src/record/sweep.rs) `run_root` | no Sandbox record of that side names it and none is being created; its `owner` marker is older than 60 s (`OWNER_QUIET`); the record that marker names has no live daemon (pid, start time and boot), or is gone; the mount table lists nothing at or under it or its `<name>.root` |
| `empty_root` | `run/<name>.root/` | the same sweep | it is empty, its run folder is gone and it is not a mount point; `rmdir` only |
| `image_tmp` | `run/images/.tmp-<hex>.2-<id>/` | a copy of an image to that machine, under its prune gate ([`sweep.rs`](../../../../control/crates/layerfs-sandbox/src/image/copy/sweep.rs)) | the image's copy lock is free and its unpack lock can be taken without waiting |
| `export_container` | an image export container labelled `layerfs.role=image-export` with this home's id | the same copy, before the step | the copy lock of its image can be taken without waiting |
| `backup_staging` | `store/<s>/backup.staging`, `store.sqlite.backup` | the next `backup create` of that Store, or a `backup restore` that replaces it ([`jobs/create.rs`](../../../../control/crates/layerfs-store/src/backup/jobs/create.rs)) | the Store's `backup.lock` is held by the sweeping call |
| `init_copy` | `incoming/init-<16 hex>/` in a worker root | the call that settles its Init: on the machine that holds the copy ([`settle.rs`](../../../../control/crates/layerfs-store/src/data/project/record/settle.rs) `discard_staged`, logged in that worker root) or from the home ([`with_users.rs`](../../../../control/crates/layerfs-store/src/data/project/with_users.rs) `discard_copy`); or the call that clears the Store's `init_staged` entry, such as `project delete`, `store compact` or `store move` ([`leftovers.rs`](../../../../control/crates/layerfs-store/src/admin/record/leftovers.rs) `discard_init_staged_copy`) | nothing holds the copy's folder lock |

### Store leftovers

What an ended Store operation left on a machine and the Store's record
names (`leftovers` entries `{ kind, on, by, at, size, project, copy }`:
`store_copy`, `partial`, `backup_staged`, `restore_staging`, `compaction`,
`init_staged`, and the legacy `incoming_on` and `last_transfer.retired:
false`) has one name everywhere: `store get` answers `leftovers` (one row
per visible entry; an entry of the operation still running is left out)
and `leftover_bytes`, the sum of the sizes known (null when none is). A
size comes from the entry, else for a `store_copy` from the move that left
it (`last_transfer.bytes`), else, on a machine whose calls run here, from
the file itself (`store.sqlite.incoming` for `partial`, `store.sqlite` for
a `store_copy` on a machine the record does not place the Store on)
([`get.rs`](../../../../control/crates/layerfs-store/src/admin/status/get.rs)
`leftovers_shown`). `tree` shows none of it.

`store doctor` reports them and changes nothing (doctors are read-only,
owner decision I1, 2026-12-07): its last check, `store.leftovers`, is a
`warning` when the record holds a dead owner's `op` or any leftover, with
evidence `{ op: { name, phase, id, standing } | null, settled_by,
leftovers, leftover_bytes, cleaned_by }` (`leftovers` and
`leftover_bytes` as `store get` answers them) and a `no_fix_reason` that
names `layerfs store compact <store>`, the maintenance call that settles
the operation and deletes every kind; no remedy is proven (D6)
([`leftovers.rs`](../../../../control/crates/layerfs-inspect/src/doctor/probe/store/leftovers.rs)).
It reads the record and this computer's files only: no lock, worker,
settle, delete, record write or `sweep.jsonl` line.

One cleanup deletes them, `leftovers::clean`
([`leftovers.rs`](../../../../control/crates/layerfs-store/src/admin/record/leftovers.rs)),
run only by maintenance calls: one attempt an entry, the stop read before
each delete and never after a delete on another machine was sent; an entry
leaves the record only once its bytes are gone. Who runs it decides where a
failure goes:

| When | Callers | Settles a dead `op` first | A failure |
| --- | --- | --- | --- |
| `Before` | `store.move`, `store.compact`, `store.upgrade`, `backup.create` (not its own machine's staged copy, which it unstages itself under `backup.lock`), `backup.restore`, before each begins its `op` | yes; that settle, a live operation holding the Store and a stop are the call's answer | `sweep.jsonl` (`store_leftovers`), the entry kept and the next tried |
| `After` | `store.upgrade` after its commit point | no | `sweep.jsonl`; never the call's answer |
| `Strict` | `store.remove` and `project.delete` (the staged Init copies) | no | the first is the call's answer |

A `compaction` entry is the engine's own: only the next `store compact`
removes it.

## Related

- [Doctor](README.md): the node model, the walk, budgets and statuses
- [Findings](findings.md): the finding contract, remedies and safety
- [Home](../home/README.md): the records and layout the home probe reads
- [Workers and reach](../machines/workers-and-reach.md): the hello frame and worker ops
- [Sandboxes](../sandboxes/README.md): Sandbox records and the daemon channel
- [Stores and projects](../stores-and-projects/README.md): mount holders and their repair
