# Doctor

> **Status:** Current architecture guide for LayerFS 2.0.0; maintained with the source.

Six doctors each check one thing in a home (`home.doctor`,
`machine.doctor`, `store.doctor`, `project.doctor`, `sandbox.doctor`,
`backup.doctor`), then each thing directly on it, shallowly, and report what
is wrong and the step that fixes it, without changing anything. Store
`leftovers` (settled residue entries, dead `Stale` move intents, legacy
transfer fields, and local `store.sqlite.incoming` partial copies) are
reported read-only in `store.doctor` (under `store.operation`) and
`home.doctor` (`home.records`); other interrupted run or image artifacts are
in no report and LayerFS removes them itself ([Checks: leftovers](checks.md#leftovers)). The
user-facing contract is [calls.md: The doctors](../../../versioned/2.0.0/calls.md#the-doctors).

| | |
| --- | --- |
| Layer | [Control](../README.md) |
| Crates | `layerfs-inspect` (`doctor/`), `layerfs-api` (`calls/doctor/`, each family's `doctor.rs`), `layerfs-cli` (`output.rs` `doctor` for `--text`) |
| Source | [`layerfs-inspect/src/doctor`](../../../../control/crates/layerfs-inspect/src/doctor), [`layerfs-api/src/dispatch/answer`](../../../../api/crates/layerfs-api/src/dispatch/answer), [`layerfs-cli/src/output.rs`](../../../../api/crates/layerfs-cli/src/output.rs) |
| Uses | [Home](../home/README.md), [Machines](../machines/README.md) and [workers](../machines/workers-and-reach.md), [Stores and projects](../stores-and-projects/README.md), [Sandboxes](../sandboxes/README.md), [Backups](../backups/README.md), [Store diagnostics](../../engine/store/diagnostics.md), [Daemon control calls](../../engine/daemon/control-calls.md), [Bridge](../../engine/bridge/README.md) |
| Used by | [SDK](../../api/sdk/README.md): [`home.doctor`](../../api/sdk/home.md#homedoctor), [`machine.doctor`](../../api/sdk/machine.md#machinedoctor), [`store.doctor`](../../api/sdk/store.md#storedoctor), [`project.doctor`](../../api/sdk/project.md#projectdoctor), [`sandbox.doctor`](../../api/sdk/sandbox.md#sandboxdoctor), [`backup.doctor`](../../api/sdk/backup.md#backupdoctor) |
| Flows | each is a table call of its family, dispatched like any other; every doctor is `unopened` (it never creates the home) |

## Picture

```text
 layerfs home doctor            layerfs.home.doctor()         (Node)
 layerfs machine doctor <m>     layerfs.machine.doctor(m)
 layerfs store doctor <s> [--machine M]
 layerfs project doctor <p> [--full]
 layerfs sandbox doctor <x>
 layerfs backup doctor <b> [--full]
          |  call table: <family>/doctor.rs -> calls/doctor/answer.rs run
          v
 layerfs_inspect::doctor::runner::run(home, Thing {kind, name}, Options {full, build, machine})
   frame.rs  locate(thing) in the home's records (kinds.rs, home_tree)
               not there -> NotFound
             visit(thing)       its kind's checks, its own budget
                                (none for a Full check)
             each thing on it   shallow: own checks only, nothing beneath;
                                blocked by a stopped/failed parent -> not tried
             one progress event per finished thing
          v
 Report { tree, observed_ms }   report.rs
   long form  { ok, findings, not_checked, status, counts, observed_at, tree }
   short form { ok: true } alone, or { findings, not_checked }
```

## What it does

| Behaviour | Detail | Source |
| --- | --- | --- |
| Six table calls | Each family's `doctor.rs` is one table entry (`unopened`, the one doctor `FORM`); each reads its thing's name and options and calls `answer::run` with its `Kind` | [`dispatch/answer/mod.rs`](../../../../api/crates/layerfs-api/src/dispatch/answer/mod.rs), [`doctor.rs`](../../../../api/crates/layerfs-api/src/dispatch/answer/doctor.rs) |
| One runner | `run` locates the thing in the home's records (refused `NotFound` when it is not there), runs its kind's checks under the kind's budget, then gives each thing directly on it a shallow check, or a `not_checked` node with `blocked_by` when the parent blocks it | [`runner.rs`](../../../../control/crates/layerfs-inspect/src/doctor/runner.rs), [`kinds.rs`](../../../../control/crates/layerfs-inspect/src/doctor/kinds.rs) |
| Per-kind checks | Each kind registers its check ids in the order they run, each marked when only its Full check makes it, and the function that makes them (`KindDoctor`) | [`kinds.rs`](../../../../control/crates/layerfs-inspect/src/doctor/kinds.rs) |
| Report | A tree of nodes (`status`, `coverage`, one row per check), with the flat `findings` and `not_checked` lists front ends read first; see [Check report](checks.md#check-report) | [`report.rs`](../../../../control/crates/layerfs-inspect/src/doctor/report.rs), [`report.rs`](../../../../control/crates/layerfs-inspect/src/doctor/report.rs) |
| Leftovers | Store `leftovers`, dead `Stale` move leftovers, and local `store.sqlite.incoming` are reported read-only by `store.doctor` (`store.operation`) and `home.doctor` (`home.records`); no doctor deletes them. LayerFS sweeps them and other interrupted workspace/run/image artifacts at fixed points in later calls, one attempt each, only where it can prove nothing owns them; see [Leftovers](checks.md#leftovers) | [`leftovers.rs`](../../../../control/crates/layerfs-inspect/src/store/leftovers.rs), [`settle.rs`](../../../../control/crates/layerfs-store/src/admin/record/settle.rs), [`sweep.rs`](../../../../control/crates/layerfs-sandbox/src/record/sweep.rs), [`sweep.rs`](../../../../control/crates/layerfs-sandbox/src/image/copy/sweep.rs), [`jobs/create.rs`](../../../../control/crates/layerfs-store/src/backup/jobs/create.rs), [`with_users.rs`](../../../../control/crates/layerfs-store/src/data/project/with_users.rs) |
| Print | JSON by default (short form; `--detail` the long form); `--text` prints a count line (`N error(s), N warning(s), N notice(s), N not checked`, or `ok: every check was made and nothing was found`), each finding with its `from` and `fix`, then each `not_checked` entry | [`output.rs`](../../../../api/crates/layerfs-cli/src/output.rs) `doctor`, [`run.rs`](../../../../api/crates/layerfs-cli/src/run.rs) |

### The doctors

| Call | CLI | Its thing, then what it checks shallowly | Options | Budget per thing | Source |
| --- | --- | --- | --- | --- | --- |
| `home.doctor` | `layerfs home doctor` | the home; each recorded machine, each PostgreSQL Store (a sqlite Store is on its machine) and each bucket | `--progress` | home 30 s; machine 30 s, Store 10 s, bucket 10 s | [`home/doctor.rs`](../../../../api/crates/layerfs-api/src/families/home/doctor.rs), [`doctor.rs`](../../../../control/crates/layerfs-inspect/src/home/doctor.rs) |
| `machine.doctor` | `layerfs machine doctor <machine>` | the machine; each sqlite Store and each Sandbox on it | `--progress` | machine 30 s; Store 10 s, Sandbox 30 s | [`status/doctor.rs`](../../../../api/crates/layerfs-api/src/families/machine/status/doctor.rs), [`doctor.rs`](../../../../control/crates/layerfs-inspect/src/machine/doctor.rs) |
| `store.doctor` | `layerfs store doctor <store> [--machine M]` | the Store; each of its projects | `--machine` (a PostgreSQL Store only: one more `store.connection` probe from M; a sqlite Store refuses it `InvalidInput`), `--progress` | Store 10 s; project 10 s | [`status/doctor.rs`](../../../../api/crates/layerfs-api/src/families/store/status/doctor.rs), [`doctor.rs`](../../../../control/crates/layerfs-inspect/src/store/doctor.rs) |
| `project.doctor` | `layerfs project doctor <project> [--full]` | the project | `--full` (`project.data`), `--progress` | 10 s; none with `--full` | [`project/doctor.rs`](../../../../api/crates/layerfs-api/src/families/project/doctor.rs), [`project.rs`](../../../../control/crates/layerfs-inspect/src/store/project.rs) |
| `sandbox.doctor` | `layerfs sandbox doctor <sandbox>` | the Sandbox; each Workspace its daemon lists or the home records | `--progress` | Sandbox 30 s; Workspace 10 s | [`sandbox/doctor.rs`](../../../../api/crates/layerfs-api/src/families/sandbox/doctor.rs), [`doctor.rs`](../../../../control/crates/layerfs-inspect/src/sandbox/doctor.rs), [`workspace.rs`](../../../../control/crates/layerfs-inspect/src/sandbox/workspace.rs) |
| `backup.doctor` | `layerfs backup doctor <bucket> [--full]` | the bucket | `--full` (the write test); no progress events | 10 s; with `--full` none overall, the S3 probe capped at 30 s | [`backup/doctor.rs`](../../../../api/crates/layerfs-api/src/families/backup/doctor.rs), [`bucket.rs`](../../../../control/crates/layerfs-inspect/src/home/bucket.rs) |

A Workspace has no doctor of its own; its node is made by its Sandbox's
doctor. A check still running when its thing's budget ends is `not_checked`
with `reason: timeout`. In Node: `await layerfs.machine.doctor("lima1")` or
`await layerfs.store.doctor("team-db", { machine: "lima1" })`.

### Home

`home.doctor`'s own checks, in the order they run (`HOME` in `kinds.rs`).
Never dials a worker. An absent home is reported and stays absent; a folder
that is not a LayerFS 2.0 home fails `home.layout` and its records are not
read, and so does a machine's worker root, which is never moved or written.
A home whose data is there but whose `layerfs.json` is missing fails
`home.layout` too, with the fix `layerfs home init --adopt`: the data is
never moved, and the adopt writes only the marker (layerfs-project#752, c6).
A current home's id is cross-checked against its records' provider
names once the records scan is stable; a disagreement fails `home.layout`
with no fix. A check that does not apply is left out.

| Check | What is observed | Source |
| --- | --- | --- |
| `home.build`, `home.prerequisites` | The calling executable; host machine runtime prerequisites | [`install.rs`](../../../../control/crates/layerfs-inspect/src/home/install.rs) |
| `home.layout` | pass for a current layout; fail for a folder that is not a LayerFS 2.0 home (a `layerfs.json` of another layout or one that cannot be parsed, or anything but `layerfs.lock`, the integration folders and `.DS_Store` with no `layerfs.json`), "this build writes nothing in it", `fix: mv <home> <home>.old && layerfs home init`; fail for a home that lost its `layerfs.json` (a home's data with no marker; [`disk/layout.rs`](../../../../control/crates/layerfs-home/src/disk/layout.rs) `classify`, `DATA`), "a LayerFS home's data with no layerfs.json", `fix: layerfs home init --adopt`, with no records check, no `mv` and nothing written; fail for a machine's worker root (its data disk's content; [`disk/layout.rs`](../../../../control/crates/layerfs-home/src/disk/layout.rs) `worker_root_shape`), "a machine's worker root, not a LayerFS 2.0 home", `fix: unset LAYERFS_HOME`, with no records check and no `mv`; fail with the OS error and no fix when the system refuses to read `layerfs.json` or the folder; left out for a home not made yet; once the records scan is stable, fail with no fix when a machine `vm_name` or a Sandbox daemon name is not the provider name this id gives | [`home/doctor.rs`](../../../../control/crates/layerfs-inspect/src/home/doctor.rs), [`home/host_identity.rs`](../../../../control/crates/layerfs-inspect/src/home/host_identity.rs) |
| `home.records` | The records scan and record checks (`checks::check_local`, on a current-layout home only), each finding as an error or warning on the thing it is about, with its fix; no verdict when the record inventory changed or could not be read; see [Checks](checks.md) | [`home/doctor.rs`](../../../../control/crates/layerfs-inspect/src/home/doctor.rs), [`home/fingerprint.rs`](../../../../control/crates/layerfs-inspect/src/home/fingerprint.rs) |
| `home.bundle` | When a record names a machine whose calls run in its worker (its platform's executor on this host), or one whose record cannot say: the Linux bundle manifest (this version, `linux-<arch>`) and its files present | [`home/install.rs`](../../../../control/crates/layerfs-inspect/src/home/install.rs) |
| `home.host_daemon` | The daemon the host machine runs, as its Sandbox launch chooses it (`HostDaemon`, shared with `home.get`): its record's `daemon`, else the one beside this host's bundle; read from files. Missing or not executable: an error for a recorded one, a warning for the default (`fix: chmod +x <path>` where only the mode is wrong); its stamped commit (`layerfs-build-identity:`) against the calling build's (`Options.build`): another commit is a warning in `DaemonMismatch`'s words; unknown or dirty passes, saying it cannot compare | [`home/install.rs`](../../../../control/crates/layerfs-inspect/src/home/install.rs), [`home/get.rs`](../../../../control/crates/layerfs-inspect/src/home/get.rs) |
| `home.artifacts` | Each non-host machine's recorded `daemon` executable | [`home/install.rs`](../../../../control/crates/layerfs-inspect/src/home/install.rs) |
| `home.capacity` | `/bin/df -Pk` on the home, capped at 5 s (left out for a home not made yet, as its layout and records are), killed and reaped when late; under 2 GiB free is a warning (`capacity::room`), evidence `disk_free_bytes` | [`home/capacity.rs`](../../../../control/crates/layerfs-inspect/src/home/capacity.rs), [`machine/room.rs`](../../../../control/crates/layerfs-inspect/src/machine/room.rs) |

The inventory fingerprints only management paths (records, `worker.json`,
`control.json`, lease stamps under `open/`, `store.sqlite.incoming`, project,
Workspace and command records) before and after the records scan. A symlink
or an unreadable path makes it fail. It never descends into daemon runtime
trees, mounts, logs or SQLite payloads, and it is not a transaction: a
change undone between the two reads is not seen.

### Machine

Ten checks, in order (`MACHINE` in `kinds.rs`). What a probe finds is read
as `machine get --with live` reads it (`layerfs_machine::state`). A check
that does not apply is left out: a machine no provider holds (the host machine) has
no provider or data disk to probe, nor a worker where its calls run in this process, and a stopped machine's worker checks are not made. After a failed
check the ones that need it are not made, and the machine blocks what is on
it with the reason found.

| Check | What is observed | Source |
| --- | --- | --- |
| `machine.record` | `v`, name, platform, state, sizes and port; a broken record fails, `fix: layerfs machine remove <m>` | [`machine/doctor.rs`](../../../../control/crates/layerfs-inspect/src/machine/doctor.rs) |
| `machine.operation` | A running `op` is `busy` (no verdict) and stops the probes; an unresolved `create` or `remove` is an error whose fix is `layerfs_machine::state::settle` (`layerfs machine remove <m>`); a gone `start` or `stop` is a non-blocking `notice` that settles into `last_op` on the next machine write; a certain one a gone owner left holds nothing | [`machine/doctor.rs`](../../../../control/crates/layerfs-inspect/src/machine/doctor.rs), [`state.rs`](../../../../control/crates/layerfs-machine/src/status/state.rs) |
| `machine.configuration` | Its record makes a valid request to its provider (the home's id included) | [`machine/doctor.rs`](../../../../control/crates/layerfs-inspect/src/machine/doctor.rs) |
| `machine.provider` | The provider asked of the VM alone, capped at 10 s: running or stopped pass; a Docker Engine that does not answer is `engine_down` (fix starts Docker); a VM the provider does not hold is `missing` (`fix: layerfs machine remove <m>`); one it reports broken `failed` (`fix: layerfs machine start <m>`) | [`machine/doctor.rs`](../../../../control/crates/layerfs-inspect/src/machine/doctor.rs), [`dispatch.rs`](../../../../control/crates/layerfs-machine/src/platform/dispatch.rs) |
| `machine.state` | Recorded state against the observed one; a record a live read would change is a warning, `fix: layerfs machine get <m> --with live`; the record is not refreshed | [`machine/doctor.rs`](../../../../control/crates/layerfs-inspect/src/machine/doctor.rs) |
| `machine.worker.endpoint` | Saved loopback address, nonzero port, nonempty secret | [`machine/doctor.rs`](../../../../control/crates/layerfs-inspect/src/machine/doctor.rs) |
| `machine.worker.auth`, `.compatibility` | One authenticated hello within 5 s returning `ready: true` (`not_answering`, `fix: layerfs machine start <m>`); protocol and sealed bundle match this build (`outdated`, fix `replace_worker`: stop and start, the stop forced while Sandboxes are recorded on it) | [`diagnostic.rs`](../../../../control/crates/layerfs-machine/src/route/guest/diagnostic.rs), [`machine/doctor.rs`](../../../../control/crates/layerfs-inspect/src/machine/doctor.rs) |
| `machine.worker.retained` | host machine only: the records under `machine/<host>/retained/` (write outcomes a caller may not know, §8.5 of #819); pass when none, else a notice with `count` and the first five records; read from the home, no worker contacted | [`worker.rs`](../../../../control/crates/layerfs-inspect/src/machine/worker.rs), [`write.rs`](../../../../control/crates/layerfs-store/src/admin/host_worker/write.rs) |
| `machine.worker.ping`, `machine.capacity` | `worker.ping` with `capacity: true`: kind `worker`, positive pid, this version, and the data disk's free bytes; `machine.capacity` is a warning under 2 GiB free (`capacity::room`), its evidence adding `reclaimable_image_bytes` from the machine's image listing (what `machine prune --unused` frees), and that prune is its fix only when it is above 0. On `docker` it also reads the Engine's volumes' `layerfs.home` and `layerfs.machine` labels: a volume labelled with this home must name a machine record whose `vm_name` it is (a foreign home, a name its record does not match, or a machine with no record is an error; an unlabelled volume no record explains is a warning), with `fix: docker volume inspect <name>` and, for an orphan, the sqlite Stores recorded on the machine it names | [`serve.rs`](../../../../api/crates/layerfs-api/src/worker/serve.rs), [`machine/doctor.rs`](../../../../control/crates/layerfs-inspect/src/machine/doctor.rs) |
| `machine.network` | The worker's `network.inspect` (on the host machine, the caller, on Linux and as root only, since only root starts its Sandboxes there): IPv4 forwarding, `table inet layerfs`, and each `lfs*` link with the recorded Sandbox it is named for. Forwarding off or a missing table while Sandboxes are recorded fail; links no Sandbox recorded in the home owns, on any machine (the caller matches the report against all of the home's records: on a Linux host `linux-host` and a Linux Engine `docker` share one namespace, and a worker reads only its own machine's), are a warning listing them, with `ip link delete <link>` as the fix; when a Sandbox record of the home (or, in the worker, of the machine) cannot be read, no link can be told a leftover, so the check is `not_checked` (`unknown`), naming the read, with no delete fix; nothing is removed, because a Linux host's namespace is shared with other homes, and there is no `--fix` action (owner to confirm) | [`machine/network.rs`](../../../../control/crates/layerfs-inspect/src/machine/network.rs), [`machine/doctor.rs`](../../../../control/crates/layerfs-inspect/src/machine/doctor.rs) |

### Sandbox

`sandbox doctor` follows the saved route without `sandbox.get`, deployment,
Store open, lease, record refresh, new forward or lifecycle change, in the
18 frozen checks' order. Its records checks always run. A machine that is
not ready keeps every live check from being made: the Sandbox is one
`not_checked` entry with `blocked_by` its machine (and its node `coverage`
`none`). A running owner's operation is one with `reason` `busy`. Each live
check runs only when the one it needs did not fail; one that cannot apply
is left out. A failed check's `fix` is `layerfs sandbox remove <sandbox>`.
The Sandbox's records state comes from one function in `sandbox_target.rs`
(`recorded_state`), the place to switch to the Sandbox entity's own state.

| Check | What is observed | Source |
| --- | --- | --- |
| `sandbox.record`, `.machine_reference`, `.store_reference`, `.project_reference`, `.store_placement` | Record and the records it names; a sqlite Store must be on the Sandbox's machine | [`sandbox/doctor.rs`](../../../../control/crates/layerfs-inspect/src/sandbox/doctor.rs) |
| `sandbox.operation` | Live owner `pass`; an ended owner's certain or stopped/uncertain `op` is a non-blocking `notice` with no fix (dead ops settle on the next write) | [`sandbox/doctor.rs`](../../../../control/crates/layerfs-inspect/src/sandbox/doctor.rs) |
| `sandbox.runtime`, `.forward_process` | Process or namespaces daemon/init process, or a forward's carrier, matched by pid, start time and boot; never by pid alone. A runtime seen gone is not dialled | [`sandbox/runtime.rs`](../../../../control/crates/layerfs-inspect/src/sandbox/runtime.rs) |
| `sandbox.network` | A running namespaces Sandbox read on this kernel (not through a forward): its init stage's network namespace is not the reader's, and its host end `lfs<id12>` is there with the address its record keeps; else an error with the `sandbox remove` fix | [`machine/network.rs`](../../../../control/crates/layerfs-inspect/src/machine/network.rs), [`sandbox/doctor.rs`](../../../../control/crates/layerfs-inspect/src/sandbox/doctor.rs) |
| `sandbox.route`, `.worker_compatibility` | A machine whose calls run in this process: direct. Forward: the machine's `worker.json` must exist (else `not_checked`, blocked by the machine); no worker call. Other machines: one request of the internal worker op `doctor.sandbox` to an authenticated worker of this build, whose report (checks, `workspaces`, `listing`) is read in; a malformed or cut report leaves the Sandbox `not_checked` with `reason` `lost` | [`sandbox/remote.rs`](../../../../control/crates/layerfs-inspect/src/sandbox/remote.rs) |
| `sandbox.daemon_keys`, `.daemon_connect`, `.daemon_auth`, `.daemon_instance`, `.daemon_ready` | Saved loopback endpoint and 32-byte keys; a refused connection is an error (nothing listens), any other failure `not_checked`; authenticated channel; `Hello` without waiting for startup must name the saved instance and `ControlReady` (still starting: warning; retained: error). Records layout 4: every daemon of the Sandbox (one per Store, from `daemon/<store>/`) is checked, each into checks of its own merged into the Sandbox's (`Checks::absorb`; with several daemons each message starts `its daemon of Store <store>: `); a row is its worst observation, a daemon whose readiness did not pass is merged last so the Workspace gate sees it, and the Workspace nodes are every daemon's list | [`sandbox/channel.rs`](../../../../control/crates/layerfs-inspect/src/sandbox/channel.rs), [`sandbox/doctor.rs`](../../../../control/crates/layerfs-inspect/src/sandbox/doctor.rs) `local`, `daemon` |
| `sandbox.session` | `EndSession` for the doctor's own control session, only after a clean exchange | [`sandbox/channel.rs`](../../../../control/crates/layerfs-inspect/src/sandbox/channel.rs) |
| `sandbox.observation` | The saved keys file did not change while the daemon was read, and the folder of Workspace records could be read | [`sandbox/doctor.rs`](../../../../control/crates/layerfs-inspect/src/sandbox/doctor.rs) |

**Workspaces.** A Workspace has no doctor of its own. After a ready daemon,
`sandbox.doctor_workspaces` is read in pages of at most 32 rows under one
generation ([`doctor.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/status/doctor.rs)); each Workspace the daemon lists or the Sandbox's folder
records (the home's on a machine whose calls run in this process and for a forward, the worker's own
elsewhere) gets one shallow node named `<sandbox>:<name>` (its name, else
its path, else its id), recorded ones first: `workspace.mounted` (the mount
is present; being made or removed is a notice; held without a mount, or
recorded but not held, an error) and `workspace.activity` (`failed` or
`uncertain` is an error). Both fixes are `layerfs workspace unmount
<workspace> --discard --force`. A list that gave no verdict (`Busy`, a
changed generation, a lost reply, the deadline) leaves each Workspace
`not_checked` with `busy`, `lost` or `timeout`, or the Sandbox when none
is recorded. A daemon that is not seen ready blocks its Workspaces: each is
`not_checked` with `blocked_by` the thing at the root (`sandbox` with
`lost`, `unreachable`, `missing`, `not_answering`, `failed` or `busy`, or
the `machine` whose worker does not answer or is `outdated`), and none is
tried ([`workspace.rs`](../../../../control/crates/layerfs-inspect/src/sandbox/workspace.rs)). A folder of Workspace records that cannot be read is not an empty one:
`sandbox.observation` is `not_checked` with the read's error, and only the
daemon's rows name Workspaces. The runner adds the Workspaces the daemon listed to those the
home records before the first is checked, so `--progress` sends `self`,
then one `workspaces` event each.

### Store

Eight checks, in the frozen order (`CHECKS` in `store/doctor.rs`); no Store
data is scanned. A sqlite Store is reached where it lives: in this process
for a machine whose calls run here, else through its machine's worker (the internal worker op
`store.diagnose` with `cut: schema`, connect 5 s). A PostgreSQL Store is
reached from this computer, then, once that reached it, from every machine
attached to it (or `--machine` alone, which must be attached), one
`store.connection` row each with `from`.
Under a machine that is not ready only `store.record` is made: the rest are
`not_checked`, blocked by the machine.

| Check | What is observed | Source |
| --- | --- | --- |
| `store.record` | Its record reads and names it, its engine and its id (LF12) | [`doctor.rs`](../../../../control/crates/layerfs-inspect/src/store/doctor.rs) |
| `store.operation` | The record's `op`: running passes; a dead Store `op` never fails (it settles to `last_op` on the next call taking the record); a stale lease is a notice. Recorded `leftovers` (`store_copy`, `partial`, `backup_staged`, `restore_staging`, `compaction`, or newer builds' kinds), dead move leftovers, legacy transfer fields (`incoming_on`, unretired `last_transfer`), and host `store.sqlite.incoming` are warnings, strictly read-only (`layerfs store compact <store>` for `compaction`; `rm <path>` for unrecorded host `store.sqlite.incoming`; `store move` to another machine / `store remove` for `store_copy` and `partial`; recorded `backup_staged`, `restore_staging`, and unknown kinds are not cleared by this build). For a sqlite Store also the `<store>.compact-op` record beside its file, read through its machine: a live run passes, a dead leftover warns (unless `leftovers` already reported `compaction`) with `fix: layerfs store compact <store>` | [`doctor.rs`](../../../../control/crates/layerfs-inspect/src/store/doctor.rs), [`leftovers.rs`](../../../../control/crates/layerfs-inspect/src/store/leftovers.rs), [`settle.rs`](../../../../control/crates/layerfs-store/src/admin/record/settle.rs) |
| `store.connection` | A sqlite Store's file is where its record says, read through its machine; a PostgreSQL Store's server answers with the Store's user and saved password (a password this home does not hold fails with `layerfs store connect <s> <url> --password-stdin` as its fix); connect and login get 5 s, and a server silent past that fails the check, recorded as this computer's reach without a second dial (LF13) | [`doctor.rs`](../../../../control/crates/layerfs-inspect/src/store/doctor.rs) |
| `store.identity` | The id in its file is the one in its record; when it is not, `store.schema` is not made | [`doctor.rs`](../../../../control/crates/layerfs-inspect/src/store/doctor.rs), [`identity.rs`](../../../../control/crates/layerfs-store/src/admin/record/identity.rs) |
| `store.schema` | Its schema is the one this build reads; a file of an older format this build does not open (#776) fails with evidence `reason: outdated` and the fix `layerfs store upgrade <store>` when `store upgrade` takes its format (SQLite 2, #804), else `layerfs store remove <store>`. Its evidence carries `format: { version, latest, status, raw, variant }` (#804 §2): the format, the raw `user_version` (PostgreSQL `history_meta.schema_version`, one more connect and `SELECT`) and the recorded-source variant, read from the header whatever this build makes of it (`{ error }` when it cannot be read) | [`doctor.rs`](../../../../control/crates/layerfs-inspect/src/store/doctor.rs), [`diagnostic.rs`](../../../../control/crates/layerfs-store/src/backend/sqlite/diagnostic.rs) |
| `store.backups` | sqlite only: each bucket link's backup heads against the Store's; one behind is a notice, `fix: layerfs backup create <store> <bucket>` | [`doctor.rs`](../../../../control/crates/layerfs-inspect/src/store/doctor.rs) |
| `store.mount_holders` | The live mount admissions of a SQLite Store (read locally, or forwarded by its worker), compared with this home's Sandbox/Workspace records; a missing record is a warning with the unmount/offline-recovery fix, never a release | [`mount_holders.rs`](../../../../control/crates/layerfs-inspect/src/store/mount_holders.rs) |
| `store.gc_audit` | One bounded page (16) of the retained `done` operator-audit rows of a SQLite Store (read locally, or forwarded by its worker), returned as evidence; an unreadable page is `unknown`. The doctor changes no row and never releases or settles one | [`mount_holders.rs`](../../../../control/crates/layerfs-inspect/src/store/mount_holders.rs) |

### Project

| Check | What is observed | Source |
| --- | --- | --- |
| `project.record` | The project's record and its Store's record read; first the record's own operation, as `project get` reads it: a running Init or delete is `busy` (this check and `project.listed` are not judged), one whose owner is gone fails with `project delete`; else for a SQLite Store whose calls run in this process, `manifest` and `installed` decode with `Normal` (a Store on a worker is exempt: that worker's Sandboxes read the entry it keeps). An entry the home does not record, and an entry on record that cannot be used, fail with `project delete`. A failure here does not stop `project.listed` or `project.data` | [`store/project.rs`](../../../../control/crates/layerfs-inspect/src/store/project.rs), [`restored.rs`](../../../../control/crates/layerfs-store/src/data/project/record/restored.rs) |
| `project.listed` | The Store's own list (read where its calls run) holds the record's stack id, or its name for a record without one. Not listed: a notice, `fix` `layerfs project delete <project>`, which removes such an entry. A Store this host cannot open or whose file is gone, and a worker that does not answer (`machine`, `not_answering`), block it | [`store/project.rs`](../../../../control/crates/layerfs-inspect/src/store/project.rs), [`live.rs`](../../../../control/crates/layerfs-store/src/data/project/status/live.rs) |
| `project.data` (`--full` only) | Everything main's head and each live Branch's head reach, read and checked once per project in one pinned read view: each tree's namespace qualified, each object located, reconstructed, admitted and its children's context checked, as the whole-Store scan checks its rows ([Store diagnostics](../../engine/store/diagnostics.md#one-projects-data)). sqlite on this kernel and PostgreSQL in this process; sqlite on a machine through its worker's `store.diagnose` with `cut: project`, its `data` events passed back. The first 64 problems are findings (an unreadable object `not_checked` `lost`), the rest one counted finding | [`store/project.rs`](../../../../control/crates/layerfs-inspect/src/store/project.rs), [`diagnostic.rs`](../../../../control/crates/layerfs-store/src/backend/sqlite/diagnostic.rs) |

`project.data` runs only after `project.listed` passed and only for the
named project: a shallow check (`store doctor`'s of each project) never
makes it. It writes nothing to the Store and holds no lease; the Full
check has no time budget.

### Backup

Uses the bucket's own S3 configuration, signer, TLS policy and HTTP codec,
with the bridge's bounded resolver. The write test is the bucket's Full
check (`backup doctor --full`). Each subcheck (list, versioning, create,
reconcile and the read/delete probe) takes a fresh window from
`Instant::now()`, capped by the bucket's own budget, so a slow listing or
one lost exchange does not spend the time a signed write needs.

| Check | What is observed | Source |
| --- | --- | --- |
| `bucket.configuration`, `bucket.credentials` | Record version and name, provider `r2` or `minio`, endpoint, region, bucket, prefix; credential reference resolves (values never shown) | [`bucket.rs`](../../../../control/crates/layerfs-inspect/src/home/bucket.rs) |
| `bucket.transport`, `bucket.list` | One signed ListObjectsV2 under the prefix with `max-keys=1`; keys discarded | [`diagnostic.rs`](../../../../control/crates/layerfs-store/src/backup/s3_api/diagnostic.rs) |
| `bucket.write_capability` | `--full` only: versioning must read `Enabled`, else no PUT | [`diagnostic.rs`](../../../../control/crates/layerfs-store/src/backup/s3_api/diagnostic.rs) |
| `bucket.put`, `bucket.reconcile` | `--full` only: one single-part PUT with `If-None-Match: *` at `<prefix>/_layerfs_doctor/<64-hex token>/probe`; after an uncertain PUT, a GET of that key (token, bytes, version) instead of a resend | [`bucket.rs`](../../../../control/crates/layerfs-inspect/src/home/bucket.rs) |
| `bucket.get`, `bucket.delete` | `--full` only: GET and DELETE of the owned version only; a failed GET does not stop the DELETE | [`bucket.rs`](../../../../control/crates/layerfs-inspect/src/home/bucket.rs) |

Evidence keeps `cause`, `http_status`, `phase` (`dns`, `tcp`, `tls`,
`connection_before_send`, `exchange_after_send`, `http_response`) and an
allowlisted `s3_code`; never response bodies or listed keys. A DELETE or
reconcile that fails leaves `possible_retained_key` and `owned_version`.

## Invariants

| Rule | Enforced by |
| --- | --- |
| A doctor changes nothing: no lock waited for (the host worker probe, shared with `machine get --with live`, tries the startup lock and `worker.lock` once without waiting, only for a socket with no listener or without its private mode, never creates their files and releases them at once), no lease, record write, conversion, stale-lease removal, machine start or deployment; an absent home stays absent (`unopened`) | [`lib.rs`](../../../../control/crates/layerfs-inspect/src/lib.rs), [`doctor.rs`](../../../../control/crates/layerfs-inspect/src/home/doctor.rs), [`dispatch/answer/mod.rs`](../../../../api/crates/layerfs-api/src/dispatch/answer/mod.rs) |
| Each thing runs under its own budget; a Full check has none. No probe outlives its thing's budget (`Budget::limit`) | [`runner.rs`](../../../../control/crates/layerfs-inspect/src/doctor/runner.rs) `visit`, [`budget.rs`](../../../../control/crates/layerfs-inspect/src/doctor/budget.rs) |
| A thing whose parent is stopped or failed is not tried: one `not_checked` node with `blocked_by` the root of the block | [`runner.rs`](../../../../control/crates/layerfs-inspect/src/doctor/runner.rs), [`kinds.rs`](../../../../control/crates/layerfs-inspect/src/doctor/kinds.rs) |
| `ok` is true only when every check was made and nothing was found; a notice makes it false. A `not_checked` entry has `blocked_by` or `reason`, never both | [`report.rs`](../../../../control/crates/layerfs-inspect/src/doctor/report.rs), [`report.rs`](../../../../control/crates/layerfs-inspect/src/doctor/report.rs) `fill` |
| Every check id a kind gives is in its kind's list (a debug build panics otherwise); the lists are compared with `calls.json` `doctor.checks` | [`report.rs`](../../../../control/crates/layerfs-inspect/src/doctor/report.rs) `fill`, [`frame.rs`](../../../../control/crates/layerfs-inspect/tests/doctor/frame.rs) |
| One attempt: a lost worker, daemon or S3 reply is `not_checked` `lost`; nothing is resent, replayed or retried | [`diagnostic.rs`](../../../../control/crates/layerfs-machine/src/route/guest/diagnostic.rs), [`channel.rs`](../../../../control/crates/layerfs-inspect/src/sandbox/channel.rs), [`bucket.rs`](../../../../control/crates/layerfs-inspect/src/home/bucket.rs) |
| A doctor's worker receives only the internal ops `worker.ping`, `doctor.sandbox`, `network.inspect` or `store.diagnose`, after a compatible hello, and answers from its fixed root, never a caller path | [`diagnostic.rs`](../../../../control/crates/layerfs-machine/src/route/guest/diagnostic.rs), [`ops.rs`](../../../../api/crates/layerfs-api/src/worker/ops.rs) |
| The backup write test writes only after versioning is `Enabled`, and deletes only the version it owns; a refused or colliding PUT authorizes no delete | [`bucket.rs`](../../../../control/crates/layerfs-inspect/src/home/bucket.rs) |
| Secrets and arbitrary record fields are not reported | [`bucket.rs`](../../../../control/crates/layerfs-inspect/src/home/bucket.rs), [`doctor.rs`](../../../../control/crates/layerfs-inspect/src/machine/doctor.rs) |

## Limits and failures

| Limit or failure | Value or error | Source |
| --- | --- | --- |
| A thing not in the home | `NotFound` ("no `<kind>` named `<name>`"), exit 125; a machine only a Store or Sandbox record names is not there (that record's own check reports the reference) | [`kinds.rs`](../../../../control/crates/layerfs-inspect/src/doctor/kinds.rs) `locate` |
| `store doctor --machine` on a sqlite Store | `InvalidInput` | [`status/doctor.rs`](../../../../api/crates/layerfs-api/src/families/store/status/doctor.rs) |
| A wrong command line | exit 2 | [`run.rs`](../../../../api/crates/layerfs-cli/src/run.rs) |
| A report, whatever it finds | exit 0; `--fail-on error` exits 1 when a finding is an error (a warning, a notice or a `not_checked` entry still exits 0) | [`run.rs`](../../../../api/crates/layerfs-cli/src/run.rs), [`output.rs`](../../../../api/crates/layerfs-cli/src/output.rs) |
| Retained checks, message, evidence | 1024 checks, 4096 characters, 16 KiB; beyond them `truncated` | [`report.rs`](../../../../control/crates/layerfs-inspect/src/doctor/report.rs) |
| Budgets per thing | home, machine, Sandbox 30 s; Store, project, Workspace, bucket 10 s; a Full check none | [`kinds.rs`](../../../../control/crates/layerfs-inspect/src/doctor/kinds.rs) `KINDS` |
| Probe caps | `df` 5 s; provider 10 s; worker hello 5 s; Store worker connect 5 s; bucket probe 10 s, 30 s with the write test | target sources above |
| Frames | hello and ping 4 KiB (`MAX_HELLO`); diagnostic request and answer frames 64 KiB (`TooLarge`) | [`diagnostic.rs`](../../../../control/crates/layerfs-machine/src/route/guest/diagnostic.rs) |
| Daemon registry held | `Busy` makes each Workspace `not_checked` `busy`; `Changed` or `UnknownMethod` `lost`; no retry | [`channel.rs`](../../../../control/crates/layerfs-inspect/src/sandbox/channel.rs) |
| Build without `tls` for R2 or `https://` | `bucket.configuration` gives no verdict; nothing sent | [`bucket.rs`](../../../../control/crates/layerfs-inspect/src/home/bucket.rs) |
| R2 versioning | Not `Enabled` through its S3 API: list checks run, the write test stays unsupported | [`diagnostic.rs`](../../../../control/crates/layerfs-store/src/backup/s3_api/diagnostic.rs) |

## Demonstration

Commands are written from source and were not run while writing this page.
Give each a wall limit of at most 120 s.

| Test or example | Command | Platform | Shows |
| --- | --- | --- | --- |
| [`frame.rs`](../../../../control/crates/layerfs-inspect/tests/doctor/frame.rs) | `cargo +1.85.1 test --locked -p layerfs-inspect --test doctor frame` | any | The one runner with made-up kinds: a budget that runs out is `timeout`, a failed parent blocks what is on it without calling it, one progress event per finished thing, counts and status; every kind's check ids against `calls.json` `doctor.checks` |
| [`records.rs`](../../../../control/crates/layerfs-inspect/tests/doctor/records.rs) | `cargo +1.85.1 test --locked -p layerfs-inspect --test doctor records` | macOS, Linux | `home.records`: one finding per planted problem with its fix; a leftover `machine/native/` is one warning with `rm -rf`, or with `umount` while a file system is mounted under it (a disk image on macOS, a tmpfs on Linux where this process may mount; `NOT_RUN` printed otherwise); a home folder others may use is one finding, not repeated by the host worker's folder check; a foreign home (a `layerfs.json` of another layout) fails `home.layout` with the move fix and is left as it was; nothing written |
| [`sweep_run_root.rs`](../../../../api/crates/layerfs-api/tests/worker_ops/sweep_run_root.rs) | `cargo +1.85.1 test --locked -p layerfs-api --test worker_ops sweep_run_root` | macOS, Linux | The run root sweep removes an orphan run folder and an empty private root and keeps every owned entry (a recorded folder, a live daemon's, no or a fresh `owner` marker, a create in flight, a private root beside its folder or holding something, the image cache, a link's target); a worker sweeps when it starts and before a `sandbox create` |
| [`init_copy_hold.rs`](../../../../control/crates/layerfs-store/tests/project/init_copy_hold.rs) | `cargo +1.85.1 test --locked -p layerfs-store --test project init_copy_hold` | macOS, Linux | A `project.stage` discard leaves a folder copy an Init holds and removes a free one |
| [`sweep.rs`](../../../../control/crates/layerfs-sandbox/tests/image/sweep.rs) | `cargo +1.85.1 test --locked -p layerfs-sandbox --test image sweep` | macOS, Linux | The `image.artifact` step `sweep` removes the unpack temporaries of free images and keeps a live copy's and a running unpack's |
| [`sweep_points.rs`](../../../../api/crates/layerfs-api/tests/sandbox/sweep_points.rs) | `cargo +1.85.1 test --locked -p layerfs-api --test sandbox sweep_points` | macOS, Linux | A `sandbox create` on the host machine sweeps its run root first; the next `backup create`, or a `backup restore` that replaces the Store, removes stale staged snapshots, and keeps them while a create holds the Store's create lock |
| [`store.rs`](../../../../api/crates/layerfs-api/tests/worker_fault/store.rs) | `cargo +1.85.1 test --locked -p layerfs-api --features worker-fault --test worker_fault store` | macOS, Linux | A `project init` whose answer is lost names its copy in `log/uncertain.jsonl`; `project delete` of the project removes the copy and logs it in `log/sweep.jsonl` |
| [`host.rs`](../../../../control/crates/layerfs-inspect/tests/doctor/host.rs) | `cargo +1.85.1 test --locked -p layerfs-inspect --test doctor host` | macOS, Linux | The home's own checks: absent home stays absent; no worker dial; concurrent record rewrites give no verdict |
| [`report.rs`](../../../../control/crates/layerfs-inspect/tests/doctor/report.rs) | `cargo +1.85.1 test --locked -p layerfs-inspect --test doctor report` | any | Checks with no verdict are kept apart from established failures; retention bounds |
| [`doctor_machine_target.rs`](../../../../control/crates/layerfs-inspect/tests/standalone/doctor_machine_target.rs) | `cargo +1.85.1 test --locked -p layerfs-inspect --features machine --test doctor_machine_target` | macOS, Linux | The ten machine checks with a stand-in `docker` and workers: `engine_down` and its fix, no worker checks on a stopped machine, an outdated worker's forced stop, a nearly full data disk; the home unchanged |
| [`doctor_sandbox.rs`](../../../../api/crates/layerfs-api/tests/worker_ops/doctor_sandbox.rs) | `cargo +1.85.1 test --locked -p layerfs-api --test worker_ops doctor_sandbox` | macOS, Linux | Real authenticated channel; the 17 Sandbox checks then one node per Workspace; `Busy`, `Changed`, lost reply give no verdict and nothing is replayed |
| [`store_doctor.rs`](../../../../api/crates/layerfs-api/tests/worker_ops/store_doctor.rs) | `cargo +1.85.1 test --locked -p layerfs-api --test worker_ops store_doctor` | macOS, Linux | The Store's checks in the frozen order on this computer and through a real worker's `store.diagnose` |
| [`project_doctor.rs`](../../../../api/crates/layerfs-api/tests/worker_ops/project_doctor.rs) | `cargo +1.85.1 test --locked -p layerfs-api --test worker_ops project_doctor` | macOS, Linux | `project doctor --full` of a project whose sqlite Store is on another machine: the list and the data walk run in its worker, `data` events passed back |
| [`backup_target.rs`](../../../../control/crates/layerfs-inspect/tests/doctor/backup_target.rs) | `cargo +1.85.1 test --locked -p layerfs-inspect --test doctor backup_target` | macOS, Linux | S3 fault peer: no PUT without versioning, owned-version evidence after a lost PUT |
| [`targets.rs`](../../../../api/crates/layerfs-api/tests/doctors/targets.rs) | `cargo +1.85.1 test --locked -p layerfs-api --test doctors targets` | macOS, Linux | The six doctors through the call table, short and long forms; a thing not there is refused; no doctor makes or converts a home; one progress event per finished thing |
| [`home_machine.rs`](../../../../api/crates/layerfs-api/tests/doctors/home_machine.rs) | `cargo +1.85.1 test --locked -p layerfs-api --features machine --test doctors home_machine` | macOS, Linux | `home doctor` and `machine doctor` with a stand-in `docker` and worker: a clean home is `{"ok":true}`; a stopped machine blocks what is on it |
| [`sandbox.rs`](../../../../api/crates/layerfs-api/tests/doctors/sandbox.rs) | `cargo +1.85.1 test --locked -p layerfs-api --test doctors sandbox` | macOS, Linux | `sandbox.doctor` with a daemon that lists its Workspaces, and with one that is lost |
| [`doctor_full.rs`](../../../../api/crates/layerfs-api/tests/project/doctor_full.rs) | `cargo +1.85.1 test --locked -p layerfs-api --test project doctor_full` | macOS, Linux | `project doctor --full`: a damaged object is a `project.data` error in each project that reaches it; nothing written |
| [`doctor_targets.rs` (CLI)](../../../../api/crates/layerfs-cli/tests/doctor_output/targets.rs) | `cargo +1.85.1 test --locked -p layerfs-cli --test doctor_output targets` | macOS, Linux | Each doctor's help, a wrong command line and a missing thing never make a home; bad flags exit 2 |
| [`doctor.rs` (CLI)](../../../../api/crates/layerfs-cli/tests/doctor_output/report.rs) | `cargo +1.85.1 test --locked -p layerfs-cli --test doctor_output report` | Unix | `layerfs home doctor` prints one report (JSON or `--text`), exits 0 and changes nothing; `--fail-on error` exits 1 on an error finding and ignores warnings, notices and checks that were not made; `home leftovers` and `home prune` exit 2 |

The stand-ins and fault peers check the observation boundary; they do not
qualify live Docker, Lima, Apple Container, R2 or MinIO installations.

## Pages

| Page | What it covers |
| --- | --- |
| [Checks](checks.md) | The home's records check (scan and record checks), the report and its node rows, and where LayerFS removes leftovers itself |
