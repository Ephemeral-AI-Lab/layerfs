# Home

> **Status:** Current architecture guide for LayerFS 2.0.0; maintained with the source.

The home is the folder of JSON records that says which machines, Stores,
projects, Sandboxes and buckets exist, plus the locks, intents, names,
secrets and logs every control call shares.

| | |
| --- | --- |
| Layer | [Control](../README.md) |
| Crates | `layerfs-home` |
| Source | [`layerfs-home/src`](../../../../control/crates/layerfs-home/src), [`src/`](../../../../control/crates/layerfs-home/src) |
| Uses | [Bridge](../../engine/bridge/README.md) (`SdkValue`, `SdkRefusal`, process identity) |
| Used by | [Machines](../machines/README.md), [Stores and projects](../stores-and-projects/README.md), [Sandboxes](../sandboxes/README.md), [Backups](../backups/README.md), [Doctor](../doctor/README.md), [API calls](../../api/calls/README.md) |
| Flows | [Call](../../flows/call.md) |

The crate knows no entity: machine, Store, Sandbox and Workspace records
build on its record files, locks and `op` intent. [Opening a home](#opening-a-home)
says how the first call creates one and why a folder that is not a LayerFS
2.0 home is refused rather than written; [the root and its
home](#the-root-and-its-home) says where a call looks for its home.

## Windows record checks

The Windows [record tests](../../../../control/crates/layerfs-home/tests/windows_home.rs)
use an isolated NTFS folder whose owner supplied a private inheritable
ACL. The caller must establish that property before using these operations.
The [Windows file code](../../../../control/crates/layerfs-home/src/disk/windows.rs)
accepts absolute drive paths, rejects named streams and reparse points,
and holds each ancestor without delete sharing. It does not establish the
volume type, drive mapping or ACL. General Windows credential saves, credential
removal, Unix traversal permission changes, filesystem capacity, log cursor
identity and log reset are unavailable. The operating system user and SYSTEM
are the only principals granted access in the Windows test fixture.

### Native Windows CLI controller records

The dedicated [record owner](../../../../control/crates/layerfs-home/src/secret/windows.rs)
is limited to entries under `<root>/windows-nfs/<workspace-id>` for the
current Home layout. The private root, Home, parent and new directory all
undergo the [NTFS checks](../../engine/store/sqlite.md) for this user.
Creation uses fresh names. Open pins each single-link file against writes
and replacement. No operation repairs ownership or ACLs.

`client.dpapi` stores the sealed client credential before Bind.
`binding.dpapi` stores the namespace and mount after the offer. New
bindings also seal the guard and Store volume and file numbers, project,
stack, Branch and scope, Workspace, service owner and operation id. The
original UNC path and NFS port are for the
[late unmount observer](../../engine/kernel-routes/nfs.md#after-loss-of-a-windows-unc-daemon).
They never replace the control endpoint in `client.dpapi`.
The [registration evidence](../../../../control/crates/layerfs-store/src/backend/sqlite/windows_registration.rs)
stays out of the control request and the public result. Older bindings
supply no loss evidence.

Only after independent proof of loss and a matching catalog read can the
controller create `release.dpapi`. It records the one operation selected
for a conditional write. Its existence precludes another automatic
attempt, even if the original call lost its answer. It does not establish
success. Check the Store for the result.

Only standalone bindings that seal `late_umnt` can participate in a
later handoff. A [successful release](../../engine/store/sqlite.md#lost-windows-mount-registrations)
can yield a new, purpose-specific DPAPI message for the complete original
binding. It travels once through an anonymous pipe. The observer reopens
the original guard exclusively, compares the protected message with the
sealed binding and checks the operation against `release.dpapi`. Before
trying the old socket it creates `drain.dpapi` with exclusive creation.
This records one attempt. None of the disk records is a valid message.
Keep all records, including on timeout or an incomplete handoff.

The scope distinguishes Home id, Workspace id and record type. A caller
needs both verified records and a matching authenticated service.
Unreadable or missing data stops the call. The owner never adopts a
different service or sends a second mutation. Retain the records and
`runtime` directory on failure, uncertain delivery and terminal Close.
A [file cleanup receipt](../../engine/daemon/control-calls.md#letterless-unc)
covers only this Workspace's numeric overlay. Keep the controller records,
runtime guard and template even after `CLEANED`.
The startup private key of the service never goes into any record.

A [home lock](../../../../control/crates/layerfs-home/src/lock/home_windows.rs)
can be taken again by its thread with the same spelling. Windows grants
a single exclusive open or returns a failure immediately. The wait values
in the Unix table below do not describe this check. The
[entity lock](../../../../control/crates/layerfs-home/src/lock/entity_windows.rs)
also pins its parent chain. Its handle closes on release or process exit.
The file stays in place. A caller needing a file ID or deletion gets an
explicit refusal. An abandoned name alone never identifies an owner.

A record write creates a new temporary file, writes its full value and
renames it once. On failure after creation the refusal gives the retained
temporary path in `NOT_CLEANED`. The generation counter uses an exclusive
open and leaves unparseable state alone. An intent can identify this
process by PID and a per-process random marker. An explicitly unowned
intent or zero PID has no user process. Another owner's state is unknown
and blocks recovery. A reused PID does not establish ownership.

The [Windows NFS daemon stage](../../engine/daemon/control-calls.md#windows-direct-nfs)
uses a private input stream. The [Windows CLI](../../api/sdk/windows-nfs.md)
uses home.init and home.get with this local home. Its call trace records
the caller and a validated host Workspace handle. It records sizes for
private controller JSON and rename arguments. A pasted UNC share in the
Workspace field is refused before constructing the log arguments.
The home does not start a machine or own a drive mapping.

## Picture

```text
 ~/.layerfs/                  the default LayerFS root: the home and its
                              clients' folders (LAYERFS_ROOT names another)
   home/                      the root's home; a legacy root that holds
                              layerfs.json is the home itself
   dsh/  connect/             clients' folders: LayerFS never reads or moves them

 <home>/                      <root>/home, or <root> while it holds layerfs.json
   layerfs.json               {layout: 5, id: <32 hex>}
   layerfs.lock               home lock (flock; host processes only)
  machine/<m>/  record.json  worker.json (0600)  start.lock
   machine/<host>/run/        0755: Sandbox run folders, <name>.root,
                              images/ cache (<host>: macos-host or linux-host)
   store/.<s>.users.lock      permanent shared worker use / exclusive SQLite maintenance
   store/<s>/    record.json  lock  store.sqlite (sqlite on the host machine)
                 store.sqlite.incoming        a move's partial copy
                 backup.lock  backup.staging  store.sqlite.backup
                 open/<pid>   one lease per process using the Store
                 project/<p>/record.json
   store/.<s>.steps.lock      per-Store step lock (outside store/<s>/)
   sandbox/.<n>.lock          permanent whole-operation discovery turn
   sandbox/<n>/  record.json  lock               (records layout 5)
                 daemon/<s>/record.json  daemon/<s>/control.json (0600)
                              one per Store a daemon of runs in it
                 workspace/<id>.json  <id>.unmount  <id>.unmount-lock
                 workspace/<id>/exec/<x>.json  one per running command
   backup/<b>/record.json     provider, url, prefix, region, access key id
   secret/<kind>/<name>.json  0600: PostgreSQL Store passwords (login), bucket keys
   log/                       uncertain.jsonl; leases, exec, repair .jsonl
                              and their <name>.1.jsonl; rotate.lock
   trace/calls.jsonl          the call log; calls.1.jsonl  calls.lock

 /layerfs/data/               a machine's data root: its worker's root
   store/<s>/    record.json (name and kind)  store.sqlite
                 store.sqlite.incoming  store.sqlite.backup
   store/.<s>.steps.lock      per-Store step lock (outside store/<s>/)
   sandbox/<n>/  as in a home, for the Sandboxes its worker serves
   run/          a home's run root (machine/<host>/run/), at the top
   incoming/init-<16 hex>/    a project.init's folder copy (or `init_staged` leftover)
   log/          worker.log  worker.1.log (0600)
                 exec.jsonl  exec.1.jsonl  rotate.lock
 /layerfs/state/              0700, beside the data root: secret,
                              worker.pid

 write_record(path, value)
   private_dir(parent) 0700 -> .<name>.<pid>.<n>.tmp 0600 -> rename(path)
```

A machine's worker keeps the same paths under its own root
(`/layerfs/data` in the machine). That root is not a home: it has no
`layerfs.json`, is never created or converted and serves each request under the home
id its caller sent
([`disk/guest.rs`](../../../../control/crates/layerfs-home/src/disk/guest.rs)).
[Files](#files) says who writes each entry and when it goes.

## The root and its home

A caller names a LayerFS root, never a home (owner, 2026-11-28): the
root it names (the SDK's `client({ root })`, MCP's `--root`), else
`LAYERFS_ROOT`, else `$HOME/.layerfs`. The root holds the home in
`home/` and each client's folder beside it (`dsh/` for dsh-layerfs,
`connect/`). A root that holds `layerfs.json` itself is the home: a
legacy `~/.layerfs`, used as it is until it moves;
[`home move`](#moving-or-copying-a-home) moves it into `home/`.

```text
 root:  explicit root? ----------------------> it
        LAYERFS_ROOT set (not empty)? -------> it
        else --------------------------------> $HOME/.layerfs
        (it must be absolute, else InvalidInput)
 home:  <root>/layerfs.json exists? ---------> <root>      (legacy)
        else --------------------------------> <root>/home
```

| Fact | Source |
| --- | --- |
| The check is one `lstat` of `layerfs.json`; an unreadable or broken one still names the root as the home, so its own refusal is what the caller sees | [`disk/root.rs`](../../../../control/crates/layerfs-home/src/disk/root.rs) `root`, `home_in` |
| The bare CLI, Node, MCP and the Store-side project discovery share it: each asks the library | [`run/call.rs`](../../../../api/crates/layerfs-api/src/dispatch/run/call.rs) `home` |
| The host worker the CLI starts gets `LAYERFS_ROOT` set to the open home, which holds `layerfs.json` and so is its own home | [`route/host/client.rs`](../../../../control/crates/layerfs-machine/src/route/host/client.rs) |

## Opening a home

This build converts nothing and knows no older layout (owner, 2026-11-19:
"cut and cleanup old incompatible aggressively, no lfs, and fallback to old
2.0 or 1.x", and of the conversion code, "just drop it. we will never need
it").

```text
 open(home)
   worker root? ----------------------> answer the caller's home id; no write
   detect(home)  (reads only)
     Current(3) ----------------------> use the home
     WorkerRoot ----------------------> Unsupported, fix `unset LAYERFS_ROOT`;
                                        nothing written, never moved or initialized
     DataWithoutMarker --------------> Unsupported, fix
                                        `layerfs home init --adopt`;
                                        nothing written
     Foreign -------------------------> Unsupported, fix
                                        `mv <home> <home>.old && layerfs home init`;
                                        nothing written
     Container -----------------------> InvalidInput, fix
                                        `export LAYERFS_ROOT=<home>`;
                                        nothing written or moved
     Empty
       take layerfs.lock, detect again
         Empty   -> create layerfs.json (layout 5, new id)
         Foreign -> Unsupported, the same fix
     layerfs.json or the folder listing refused by the system -> Failed
                                        (`unreadable`, the OS error, no fix)
```

| Layout | Recognised by | Source |
| --- | --- | --- |
| Empty | no folder; or no `layerfs.json` and nothing but what 2.0's own layout allows before it: `layerfs.lock` (the home lock `open` takes first); the temporary `.layerfs.json.<pid>.<n>.tmp` it is renamed from (seen mid-write, or left by a killed process); the folders reserved for integrations, `runtime/`, `job/`, `stat/` and `preset/` ([Top-level names](#top-level-names); `@layerfs/runtime` makes `runtime/` before the first call), each a folder; and macOS's `.DS_Store`. `log/` is not in the set: every `log/*.jsonl` writer runs after the home is open | [`disk/layout.rs`](../../../../control/crates/layerfs-home/src/disk/layout.rs) `detect`, `own_name`, `INTEGRATION` |
| DataWithoutMarker | no `layerfs.json`, and the entries are a home's own data beside what `Empty` allows: `store/`, `machine/`, `sandbox/`, `backup/`, `secret/`, `trace/`, `log/`, `incoming/` and `generation` (a file; each other one a folder), with at least one `machine/`, `store/` or `sandbox/` record that decodes (`has_record`); those names with no such record are `Foreign` (layerfs-project#752, c6). Not a worker's root (`worker_root_shape` is told first) and never an `Empty` home: adopted only on purpose | same, `classify`, `DATA`, `data_without_marker` |
| WorkerRoot | no `layerfs.json`, and the content of a machine's worker root: at least one of `store/`, `sandbox/` and the local backends' run root (`machine/<host>/run/`); `incoming/init-<16 hex>/` or `log/worker.log`; and none of `trace/`, `backup/` or `layerfs.json` (layerfs-project#752, c5) | same, `worker_root_shape`, `worker_root` |
| Current (5) | `layerfs.json` with `layout: 5` and a 32-hex `id` | same, `LAYOUT_VERSION` |
| Earlier (3, 4) | A valid layout 3 home is checked for legacy machine folders, placements, Sandbox runtimes and PostgreSQL attachments. An old host name or a custom machine occupying a reserved host name refuses the open before writing. Home doctor lists the paths together. On its first ordinary open, a compatible layout 3 or 4 home retains its id and adopts layout 5 under the home lock after its id and compatibility are checked again. Doctor only observes. The five [Windows Workspace controller calls](../../api/sdk/windows-nfs.md#matching-installations) retain a recognized earlier marker even if they observe it on the second read under the lock. They skip built-in machine creation in that home. | `legacy_host.rs` |
| Container | no `layerfs.json`, and only folders (and `.DS_Store`), at least one, none of them one of LayerFS's own top-level names ([Top-level names](#top-level-names)): a LayerFS root named as a home, holding `home/` and its clients' folders, or only clients' folders before the home is made. Never a home, and never moved aside | same, `is_container`, `OWN` |
| Foreign | `layerfs.json` with any other layout number, or one that cannot be parsed: not JSON, no layout number, or layout 3 with no 32-hex `id` (MIG, RC-8); or no `layerfs.json` and anything else in the folder (a reserved name that is a file included) | same, `parse` |
| refused `Failed` | a `layerfs.json` (or a home folder listing) the system refused to read (EACCES, EIO, EISDIR): `unreadable` in the detail, the OS error, no fix; it may be a real 2.0 home | same, `records.rs` `unreadable` |

Every call whose entry opens the home runs `open` first
([`run/call.rs`](../../../../api/crates/layerfs-api/src/dispatch/run/call.rs));
`home.init` runs it itself, to say what it did. A current home costs one
read of `layerfs.json`; an empty one, one listing of the folder.

Several callers, threads or processes, may make the first call on one home
at once. A first call or `home init` that makes the home holds
`layerfs.lock`, renames `layerfs.json` into place whole and writes the
home's data only after it. So `detect` judges what a listing found, other
than nothing, only when a second read, after the listing, still finds no
`layerfs.json`: a home so made meanwhile is `Current`, never `Foreign` or
`DataWithoutMarker`. A caller that found the folder empty waits for the lock
and detects again. A maker that dies leaves an empty home (the lock, perhaps
the temporary) or a current one. The exception is `home move`, which brings
`layerfs.json` after the data and holds no lock at `<to>`: a call on `<to>`
before `layerfs.json` arrives is judged by what the folder holds then. It is
refused over data, and over nothing yet it makes a home there
([Moving or copying a home](#moving-or-copying-a-home)).

| Call | On a foreign folder | Source |
| --- | --- | --- |
| any call that opens the home | refused `Unsupported`, "not a LayerFS 2.0 home; this build writes nothing in it", with the fix `mv <home> <home>.old && layerfs home init`; refused before the home lock, so nothing is written, not even `layerfs.lock` or the call log | [`disk/layout.rs`](../../../../control/crates/layerfs-home/src/disk/layout.rs) `foreign`, `foreign_fix`; [`calls.rs`](../../../../control/crates/layerfs-home/src/log/calls.rs) `append` |
| `home.init` | the same refusal; on an empty home `outcome: "created"`, on a current one `"unchanged"` | [`get.rs`](../../../../control/crates/layerfs-inspect/src/home/get.rs) `init` |
| `home.get` | `state: "broken"`, `reason: "outdated"`, the same `fix`; it reads only | same, `get` |
| `home.doctor` | `home.layout` fails with `no_fix` (no proven remedy); `home.record` is not run | [`doctor/probe/home/layout.rs`](../../../../control/crates/layerfs-inspect/src/doctor/probe/home/layout.rs) `read` |
| any of them, on a LayerFS root opened as a home | refused `InvalidInput`, "a LayerFS root, not a home", with the fix `export LAYERFS_ROOT=<folder>`; `home.get` answers `broken`, `reason: "unsupported"` with that fix; `home.doctor`'s `home.layout` fails with it. Nothing is written or moved | [`disk/layout.rs`](../../../../control/crates/layerfs-home/src/disk/layout.rs) `container`, `container_fix` |

A folder whose entries are a home's own data, with at least one entity record
that decodes, and which has no `layerfs.json` is not foreign and is never
moved: it is a home that lost its marker (layerfs-project#752, c6).

| Call | On a home that lost its `layerfs.json` | Source |
| --- | --- | --- |
| any call that opens the home | refused `Unsupported`, "holds a LayerFS home's data but no layerfs.json", with the fix `layerfs home init --adopt`; refused before the home lock, so nothing is written, not even `layerfs.lock` or the call log | [`disk/layout.rs`](../../../../control/crates/layerfs-home/src/disk/layout.rs) `data_without_marker`, `data_without_marker_fix`; [`log/calls.rs`](../../../../control/crates/layerfs-home/src/log/calls.rs) `append` |
| `home.init` | the same refusal without `--adopt`; with `--adopt` it takes the home lock, detects again, writes `layerfs.json` only — the whole `home_id` its machine records keep (`id_source: records`), else for older records the longest provider-name prefix they agree on plus a random tail (`prefix`), else a fresh id (`fresh`); records that disagree or cannot be read are refused `Failed` — never moves, rewrites or initializes the data, and answers `outcome: "adopted"` with `id`, `id_source` and the read only audit's `warnings` | [`home/init.rs`](../../../../control/crates/layerfs-inspect/src/home/init.rs) `init`, `adopted`, `adopted_id`, `whole_id`, `recorded_prefixes`, `audit` |
| `home.get` | `state: "broken"`, `reason: "missing"`, the same `fix` and `message`; it reads only | same, `get` |
| `home.doctor` | `home.layout` fails with `no_fix` (no proven remedy); `home.record` is not run | [`doctor/probe/home/layout.rs`](../../../../control/crates/layerfs-inspect/src/doctor/probe/home/layout.rs) `read` |

The fix keeps the old folder and makes a new, empty home at the path.
Nothing in it is carried over. A worker's root is not a home: `open`
answers the home id its caller sent and writes nothing, and `home.init`
there is refused `InvalidInput`. The root is never created, converted or
cleared
([`disk/guest.rs`](../../../../control/crates/layerfs-home/src/disk/guest.rs)).

A folder that is not a worker's root this process serves, but whose content
is one, is refused before it would be read as empty or as another home's:

| Call | On a machine's worker root | Source |
| --- | --- | --- |
| any call that opens the home | refused `Unsupported`, "a machine's worker root, not a LayerFS home; this build writes nothing in it: point LAYERFS_ROOT at your LayerFS root", with the fix `unset LAYERFS_ROOT` (no 2.0 build reads `LAYERFS_HOME`); refused before the home lock, so nothing is written, not even `layerfs.lock` or the call log | [`disk/layout.rs`](../../../../control/crates/layerfs-home/src/disk/layout.rs) `worker_root`, `worker_root_shape`, `worker_root_fix`; [`log/calls.rs`](../../../../control/crates/layerfs-home/src/log/calls.rs) `append` |
| `home.init` | the same refusal (it runs `open`); never `mv` or `home init` on the data disk | [`home/init.rs`](../../../../control/crates/layerfs-inspect/src/home/init.rs) `init` |
| `home.get` | `state: "broken"`, `reason: "unsupported"`, the same `fix`; it reads only | same, `get` |
| `home.doctor` | `home.layout` fails with `no_fix` (no proven remedy); `home.record` is not run | [`doctor/probe/home/layout.rs`](../../../../control/crates/layerfs-inspect/src/doctor/probe/home/layout.rs) `read` |

A real home that lost its `layerfs.json` keeps `trace/` or `backup/`, so
it is not a worker's root: it is `DataWithoutMarker`, adopted with
`layerfs home init --adopt`. The shape check answers on content alone.

## What it does

| Behaviour | Detail | Source |
| --- | --- | --- |
| Finds the home | in the call's root: the explicit root, else `LAYERFS_ROOT`, else `$HOME/.layerfs`; the home is `<root>/home`, or the root while it holds `layerfs.json` ([the root and its home](#the-root-and-its-home)); a relative root is `InvalidInput` | [`run/call.rs`](../../../../api/crates/layerfs-api/src/dispatch/run/call.rs) |
| Names each record's path | one folder per entity kind, one identity per entity (its name); projects nest under their Store, Workspaces under their Sandbox | [`disk/paths.rs`](../../../../control/crates/layerfs-home/src/disk/paths.rs) |
| Reads the layout | `layerfs.json` holds `layout` and a 16-byte random `id` written once; any other layout is a foreign home, `Unsupported` ([Opening a home](#opening-a-home)), an unreadable file `Failed`; reading never writes | [`disk/layout.rs`](../../../../control/crates/layerfs-home/src/disk/layout.rs) |
| Writes records | one JSON value per file, replaced whole by a rename; bytes as `{"hex": ..}`; entity records carry `"v": 1` first | [`record/file.rs`](../../../../control/crates/layerfs-home/src/record/file.rs) |
| Keeps unknown fields | a typed record reads its known fields and keeps every other field (unknown or mistyped) exactly as read, in file order; a changed field keeps its place, a new one comes last | [`record/fields.rs`](../../../../control/crates/layerfs-home/src/record/fields.rs) |
| Records one intent | a multi-step operation writes `op` before its first effect and drops it with its result in one write | [`intent.rs`](../../../../control/crates/layerfs-home/src/record/intent.rs) |
| Checks names | each kind of name is a type checked once by `parse` | [`names.rs`](../../../../control/crates/layerfs-home/src/names.rs) |
| Keeps secrets | saved PostgreSQL logins and bucket keys in `secret/<kind>/<name>.json`, put into an in-memory URL or request per call; worker secret and daemon keys in 0600 files | [`keys.rs`](../../../../control/crates/layerfs-home/src/secret/keys.rs), [`secret/saved.rs`](../../../../control/crates/layerfs-home/src/secret/saved.rs) |
| Says a state | the one state of a machine, Store, project, Sandbox or Workspace: `ready`, `busy`, `stopped`, `blocked`, `broken` or `unknown`, each with its companion keys and no other (`op`, `blocked_by`, `reason` and `fix`, `observed_at`); `State::write` sets them on a result, and `State::blocks` gives what needs a thing its `blocked` state, naming the root of the block | [`state.rs`](../../../../control/crates/layerfs-home/src/reply/state.rs) |
| Counts record changes | `generation`, a number that moves when a record of the home is written or removed ([below](#the-generation-counter)) | [`record/generation.rs`](../../../../control/crates/layerfs-home/src/record/generation.rs) |
| Folds refusal codes | the fourteen public codes and the raised codes each holds; a refusal's `fix` line and the flat fields its next call needs | [`outcome.rs`](../../../../control/crates/layerfs-home/src/reply/outcome.rs) `CODES`, `FOLDS`, `with_fix`, `with_next` |
| Streams events | one event stream and per-call `Stop` request per running call: progress (`phase`: `{ phase, done, total }`), a worker's events, command output | [`events.rs`](../../../../control/crates/layerfs-home/src/reply/events.rs) |
| Names this process | pid, kernel start time and boot id, so a reused pid does not keep an `op` or lease alive | [`process.rs`](../../../../control/crates/layerfs-home/src/record/process.rs) |
| Writes traces and the call log | `LAYERFS_TRACE` lines and `trace/calls.jsonl` | [`trace.rs`](../../../../control/crates/layerfs-home/src/log/trace.rs), [`calls.rs`](../../../../control/crates/layerfs-home/src/log/calls.rs) |
| Reads a log by cursor | one window of a log file and the one file it rotates to: its last lines, or the lines after or before a cursor that names the file's identity; shared by `home.log` (identity and cursor text) and the inspect route | [`tail.rs`](../../../../control/crates/layerfs-home/src/log/tail.rs), [Inspection](../sandboxes/inspect.md#the-cursor) |
| Prints JSON | whole numbers only; non-UTF-8 bytes as `{"base64": ..}`; worker frames carry byte values as attachments | [`value.rs`](../../../../control/crates/layerfs-home/src/json/value.rs) |

### Entities

| Entity | Identity | Children | Source |
| --- | --- | --- | --- |
| Machine | folder name | worker record | [`disk/paths.rs`](../../../../control/crates/layerfs-home/src/disk/paths.rs) |
| Store | folder name | projects, leases | same |
| Project | `<store>/<project>` | none | same |
| Sandbox | folder name, unique in the home | Workspaces | same |
| Workspace | `<sandbox>:<absolute path>` or `<sandbox>:<name>` | none | [`names.rs`](../../../../control/crates/layerfs-home/src/names.rs) |
| Bucket | folder name | none | [`disk/paths.rs`](../../../../control/crates/layerfs-home/src/disk/paths.rs) |

Relationships (a machine's Stores and Sandboxes, a Store's or project's
Sandboxes) are derived when needed, never stored
([`inventory.rs`](../../../../control/crates/layerfs-sandbox/src/status/inventory.rs)).

### Inventory

The relationships no record stores, read when a call needs them
([`inventory.rs`](../../../../control/crates/layerfs-sandbox/src/status/inventory.rs),
in `layerfs-sandbox`):

| Read or check | Answers |
| --- | --- |
| `machines`, `stores_on`, `sandboxes_on`, `hosted_on` | every machine record; the sqlite Stores and Sandboxes of a machine; old Firecracker records a Lima machine hosted |
| `sandboxes_of_store`, `sandboxes_of_project` | the Sandboxes of a Store or project |
| `can_remove_machine` | `machine.remove`: `InUse` while it holds sqlite Stores, Sandboxes or hosted Firecracker records (a PostgreSQL Store is on no machine); next fields `stores`, `sandboxes`, `machines`; held by Sandboxes alone, `fix` `layerfs sandbox remove <s> && … && layerfs machine remove <m>`, none when its record says it is stopped |
| `can_change_machine` | `machine.update`: `InUse` while Sandboxes are recorded on it; next field `sandboxes`; `fix` `layerfs sandbox remove <s> && …`. The built-in host environment counts only while a daemon of it is not gone (daemon liveness, [sandboxes](../sandboxes/README.md); one whose daemons are all gone, ended idle, crashed, killed or never recorded, holds nothing whatever Workspace records they left, one-root §3.4a: `built_ins::idle`), and it is never a step of a `fix`: when it holds, the message adds that it is never removed and that its daemons end by themselves once its Workspaces are unmounted, and a fix that would only have changed or removed the machine is none. (`machine.stop` has no such check: it closes every Sandbox on the machine, one root, one build, 2026-12-09) |
| `store_idle` | `store.move`, `remove`, `disconnect`, `backup.restore`: `InUse` while another live process holds a lease or a Sandbox records a daemon of the Store (records layout 5; removes stale leases); next field `sandboxes`; with no live holder, `fix` `layerfs sandbox remove <s> && …`; the host environment as for `can_change_machine` (a gone host daemon, [daemon liveness](../sandboxes/README.md), holds no Store, whatever Workspace records it left, one-root §3.4a; once the check passes the host environment closes it with its Workspaces, `built_ins::forget_gone`: its process ended if it still runs, its `daemons` entry, its record folder `daemon/<s>/`, its Workspace records and its run folder `daemon/<s>/` with every overlay go; a mount left under the run folder refuses) |
| `can_remove_project` | `project.delete`: `Busy` while a Sandbox that runs a daemon of the project's Store may hold a Workspace of the project (its Workspace records here name it, or they are its machine's worker's) |

Each `InUse` or `Busy` lists what holds the entity in `detail.related` as
`{kind, name}`; an `InUse` also names them in the next fields above, flat
beside `error` (ruling R-LF2-1), and a `fix` may join several commands
with `&&`. Layout 3 keeps each Sandbox at `sandbox/<name>/`, so a Sandbox
by name is one read; only the relationships list `sandbox/*`.

### Files

Entries of the [picture](#picture) beyond records, locks and leases. `<root>`
is the home or a worker's root.

| Entry | Written by | Goes | Source |
| --- | --- | --- | --- |
| `layerfs.json`, `layerfs.lock`, `machine/macos-host/` (macOS) or `machine/linux-host/` (Linux), `machine/docker/` | `home.init`, or the first call of any other kind except `home.get` (which reads a home without opening it), on an empty or missing folder; `docker`'s record carries its `vm_name` | never | [`disk/layout.rs`](../../../../control/crates/layerfs-home/src/disk/layout.rs), [`adapter_spec.rs`](../../../../control/crates/layerfs-machine/src/record/adapter_spec.rs) `ensure_built_ins` |
| `machine/docker/worker.log.ended` | a copy of an ended worker's log, taken out of its stopped container | in the call that read it | [`docker/lifecycle.rs`](../../../../control/crates/layerfs-machine/src/platform/docker/lifecycle.rs) `ended` |
| `<home>/run/image-lock/<machine>/<hex>.lock`, `<hex>.json` | one copy of an image on one machine: the `flock` it holds to its end, and its owner record (`pid`, `pid_start`, `pid_boot`, machine, image, since, `since_ms`, and `phase` once the copy names one: `export`, `send`, `unpack`), which `machine.images` reads for a copy's `busy` item, never testing the `flock`; the folder itself is the prune gate, an exclusive `flock` `machine.prune` holds while it runs and a copy passes before it writes | both end with the copy, and the next copy overwrites a record an owner left by dying; `machine.remove` deletes the machine's folder | [`lock.rs`](../../../../control/crates/layerfs-sandbox/src/image/copy/lock.rs) `ImageLock`, `PruneGate` |
| `<root>/store/.<s>.steps.lock` | `store.file` steps (`flock`, immediate refusal for Create, Snapshot and unstaged Read, bounded wait for remaining steps) | `StoreStep::Remove` and `store.remove`. A local `StoreStep::Retire` (the copy in this home retired after a move to another machine, or a `store_copy` leftover cleaned) leaves it, with the Store's folder and records, which still name the Store: the lock holds the copy fingerprint across restarts. Removal for a machine without a provider name also requires the original move's matching proof before deleting a local copy. The lock goes with `store.remove` | [`sqlite/step_run.rs`](../../../../control/crates/layerfs-store/src/backend/sqlite/step_run.rs), [`sqlite/remove.rs`](../../../../control/crates/layerfs-store/src/backend/sqlite/remove.rs) |
| `<root>/store/<s>/store.sqlite.incoming` | the receiving side of a `store.move` | renamed to `store.sqlite` at install | [`sqlite/step_run.rs`](../../../../control/crates/layerfs-store/src/backend/sqlite/step_run.rs) |
| `store/<s>/backup.lock` | `backup.create`, which holds its `flock` to its end | never; the file stays | [`jobs/create.rs`](../../../../control/crates/layerfs-store/src/backup/jobs/create.rs) `Creating` |
| `<root>/store/<s>/store.sqlite.backup`; `store/<s>/backup.staging` | `backup.create`: the snapshot staged beside the Store's file, and in the home the copy fetched from a worker | when the create ends | same, [`sqlite/step_run.rs`](../../../../control/crates/layerfs-store/src/backend/sqlite/step_run.rs) `Stage`, `Unstage` |
| `<root>/sandbox/<n>/workspace/<id>.json` | a mount, once it succeeded: `{ v, id, name?, branch, path, namespace, created }`. `id` is the Workspace's 64 hex digits; `namespace` is the daemon's number for it, which names its overlay database `overlay/<namespace>.sqlite` in the run folder | its unmount | [`record/workspace.rs`](../../../../control/crates/layerfs-sandbox/src/record/workspace.rs), [`discovery.rs`](../../../../control/crates/layerfs-sandbox/src/record/discovery.rs) `token_of`, [`workspaces.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/roster/workspaces.rs) |
| `<id>.unmount`, `<id>.unmount-lock` | an unmount: who owns it, and its lock | the Sandbox's removal | [`unmount_guard.rs`](../../../../control/crates/layerfs-sandbox/src/record/unmount_guard.rs) |
| `workspace/<id>/exec/<x>.json` | a command's start | its end; a stale one at the next exec of its id, cancel, unmount or Sandbox removal, with a line in that side's `log/exec.jsonl` | [`record/exec.rs`](../../../../control/crates/layerfs-sandbox/src/record/exec.rs), [`exec/settle.rs`](../../../../control/crates/layerfs-sandbox/src/exec/settle.rs) |
| `/layerfs/data/incoming/init-<16 hex>/` | the parts of a `project.init` folder copy; no lock or lease is taken | every outcome the worker knows | [`init/staged.rs`](../../../../control/crates/layerfs-store/src/data/project/init/staged.rs) |
| `/layerfs/state/secret`, `worker.pid` | each worker launch | `/layerfs/state` is a tmpfs on `docker` and goes with each container; on a VM its files are replaced by the next launch | [`disk/guest.rs`](../../../../control/crates/layerfs-home/src/disk/guest.rs), [`setup/worker.rs`](../../../../control/crates/layerfs-machine/src/setup/worker.rs), [`docker/lifecycle.rs`](../../../../control/crates/layerfs-machine/src/platform/docker/lifecycle.rs) |

The run root's entries are in [Backends](../sandboxes/backends.md#the-run-folder).
The run root is (`paths::run_root`) `machine/macos-host/run/` in a home on
a Mac and `machine/linux-host/run/` in a home on Linux (named for the
side's kernel and role, #819 R), and `run/` in a worker's root, which
serves one machine. A root is a worker's when
this process's worker marked it (`guest::serve_root`, by the path it was
given and by its canonical path), which the worker does before its start's
sweep and before it serves a request. The `machine/native/run/` of earlier
development builds is not read, swept or converted; leftover run directories
are ignored rather than reported as `home.record` findings ([`doctor/probe/home/scan.rs`](../../../../control/crates/layerfs-inspect/src/doctor/probe/home/scan.rs)).
A worker's `machine/linux-guest/run/` of earlier builds is not read either.
Inspection still keeps the private parts of any `run/<name>/` and
`machine/<folder>/run/<name>/` restricted, whichever run root this build
reads.
What an interrupted operation leaves of these LayerFS removes itself, at
fixed points in later calls and only where it can prove nothing owns it;
each removal is a line of `log/sweep.jsonl`
([Doctor: leftovers](../doctor/checks.md#leftovers)).

### Where each record lives

| Sandbox on | `sandbox/<n>/record.json` | `daemon/<s>/` (each daemon's record and `control.json`) | Workspace and command records | Run folder | Source |
| --- | --- | --- | --- | --- | --- |
| the host machine (`macos-host` or `linux-host`) | the home, with `environment` and `daemons` | the home | the home | the home's `machine/<host>/run/` | [`send.rs`](../../../../control/crates/layerfs-sandbox/src/route/machine/send.rs) `host_args`, [`discovery.rs`](../../../../control/crates/layerfs-sandbox/src/record/discovery.rs) `save_sandbox` |
| a machine with a worker | the home, without `environment`; the worker's root, with `environment` | the worker's root | the worker's root | the worker's root | [`send.rs`](../../../../control/crates/layerfs-sandbox/src/route/machine/send.rs) `in_worker` |

Machine, project and bucket records are only in the home. A Store's record
is in the home; a worker's root that holds a sqlite Store's file keeps
`{ v, name, kind }` beside it, written only when it changed
([`send.rs`](../../../../control/crates/layerfs-sandbox/src/route/machine/send.rs)
`in_worker`).

### Top-level names

| Names | Whose | Source |
| --- | --- | --- |
| `layerfs.json`, `layerfs.lock`, `generation`, `machine/`, `store/`, `sandbox/`, `backup/`, `log/`, `trace/`, `run/` (`run/image-lock/<machine>/`, the image copy locks), `tmp/` (the private folders of this home's Store calls, overlay template and merge spill, when the system's temporary directory is not on a local disk, such as a `/tmp` on tmpfs; made only in a home that has its `layerfs.json` (or a machine worker's own root); each is locked by its process, and the next process to make one removes those whose process ended without closing) | LayerFS's: every path it builds in a home starts with one of them (`OWN`, with `secret/`) | [`disk/paths.rs`](../../../../control/crates/layerfs-home/src/disk/paths.rs), [`disk/layout.rs`](../../../../control/crates/layerfs-home/src/disk/layout.rs) `OWN`, [`image/copy/lock.rs`](../../../../control/crates/layerfs-sandbox/src/image/copy/lock.rs) |
| `secret/` | LayerFS's PostgreSQL Store passwords (kind `login`) and bucket keys, `secret/<kind>/<name>.json` | [`secret/saved.rs`](../../../../control/crates/layerfs-home/src/secret/saved.rs) |
| anything else, such as `dsh/` in a legacy home | not LayerFS's: never read, reported or moved; `home move` leaves it in the old folder (`left`) | [`home/relocate.rs`](../../../../control/crates/layerfs-inspect/src/home/relocate.rs) |
| `runtime/`, `job/`, `stat/`, `preset/` | an integration's. LayerFS never reads a build from `runtime/` (dsh-layerfs's `runtime/<version>-<sha12>/` folders included): a CLI uses the bundle and host daemon beside itself ([Builds](../machines/workers-and-reach.md#where-the-bundle-and-the-host-daemon-come-from)), and no home or user cache holds a build for it (there is no `~/.cache/layerfs/bundle/` place). LayerFS creates none of them; made before the first call they leave the folder a new home ([Opening a home](#opening-a-home)), and neither the home doctor's records scan (four fixed folders) nor a leftover sweep (which never lists the home itself) lists, reads or reports them | [`doctor/probe/home/scan.rs`](../../../../control/crates/layerfs-inspect/src/doctor/probe/home/scan.rs) `scan`, [`sweep.rs`](../../../../control/crates/layerfs-sandbox/src/record/sweep.rs) |

### The `op` intent

```text
 op: { id: "op-<16 hex>", name, phase, args,
       owner: {pid, pid_start, pid_boot}, started, updated, uncertain }

 begin -> write op -> move phase ... -> success: result + drop op (1 write)
                                   \-> certain failure: drop op
                                   \-> uncertain: keep op, uncertain=true,
                                       append log/uncertain.jsonl
```

| Owner alive | `uncertain` | Standing | A new operation on the entity |
| --- | --- | --- | --- |
| yes | any | `Running` | `Busy`, naming the operation, phase and pid |
| no | true | `Unresolved` | `Unresolved`, naming the call that shows it and the call that clears it |
| no | false | `Stale` | proceeds; the intent holds nothing |

### Locks and leases

| Lock or file | Guards | Wait, then | Source |
| --- | --- | --- | --- |
| `layerfs.lock` | record writes, name claims, Sandbox-name uniqueness | 120 s, `Unavailable` | [`lock/home.rs`](../../../../control/crates/layerfs-home/src/lock/home.rs) |
| `machine/<m>/start.lock` | a machine start, stop, create or remove; a create makes the folder before each open and takes the file the folder still links (`take_current_making`), and removes the folder, while holding its lock, when it records no machine | 600 s, `Unavailable` | [`boot.rs`](../../../../control/crates/layerfs-machine/src/lifecycle/boot.rs), [`lock/entity.rs`](../../../../control/crates/layerfs-home/src/lock/entity.rs) |
| `store/<s>/lock` | leases, `op` and phase writes, the Store record | 120 s, `Unavailable` | [`lock/entity.rs`](../../../../control/crates/layerfs-home/src/lock/entity.rs) |
| `sandbox/<n>/lock` | the Sandbox and Workspace records | 120 s, `Unavailable` | [`record/sandbox.rs`](../../../../control/crates/layerfs-sandbox/src/record/sandbox.rs) |
| `sandbox/.<n>.lock` | a whole Sandbox create, close or remove, Workspace mount and discovery cleanup; the permanent sibling survives deletion of `sandbox/<n>/` | 60 s, `Busy` | [`record/turn.rs`](../../../../control/crates/layerfs-sandbox/src/record/turn.rs) |
| `machine/<host machine>/serve.lock` | the first host mount's create of the built-in host environment (`ensure_host`); concurrent first mounts wait on it | 60 s, `Busy` | [`lifecycle/create.rs`](../../../../control/crates/layerfs-sandbox/src/lifecycle/create.rs) |
| `machine/<host machine>/mount.lock` | a host mount of any Store, held shared from its admission (under the home lock, on a host machine that is not stopped) until its daemon is recorded; `machine stop` looks once whether one is held, after it recorded `stopped` | none | [`lifecycle/host_mount.rs`](../../../../control/crates/layerfs-sandbox/src/lifecycle/host_mount.rs) |
| `store/<s>/open/<pid>` | a lease: this process uses the Store | taken under the Store lock | [`lease.rs`](../../../../control/crates/layerfs-store/src/admin/open/lease.rs) |

`generation` is an eighth lock file, a leaf: its `flock` is taken last, for
one read and one write, and nothing is taken while it is held
([the generation counter](#the-generation-counter)).

Waits are readiness waits, not retries. Within one process, calls take
turns before the file lock (a `flock` belongs to the open file
description); a thread that holds the home lock takes it again at once,
however the home is spelled. Takes meet by the device and inode of
`layerfs.lock`, which a take opens (making the home folder and the file
when missing) before it waits; a take under the spelling this thread
already holds opens nothing.

### Names

| Kind | Rule | Type | Source |
| --- | --- | --- | --- |
| machine, Store, project, Sandbox, bucket, Workspace name | 1–63 of `a-z 0-9 _ . -`, first and last a letter or digit, not a Windows device name (`con`, `nul`, `aux`, `prn`, `com1`–`com9`, `lpt1`–`lpt9`) | `MachineName`, `StoreName`, `ProjectName`, `SandboxName`, `BucketName`, `WorkspaceName` | [`names.rs`](../../../../control/crates/layerfs-home/src/names.rs) |
| project | always `<store>/<project>`; a bare name is refused even when one Store holds it | `ProjectRef` | same |
| Workspace | `<sandbox>:<absolute path>` or `<sandbox>:<name>` | `WorkspaceRef` | same |
| built-in machines | `macos-host` (macOS) or `linux-host` (Linux), `docker`; refused as new machine or Sandbox names | `BUILT_IN` | same |

A bad name is `InvalidInput`. `listed` takes a folder name the home
already holds as it is.

### Names outside the records

Every name LayerFS gives a provider or a run folder starts with
`layerfs-<id16>-`, the home id's first 16 hex digits, so two homes on one
host never share one (layerfs-project#752; c2). Names made before c2 use
`layerfs-<id8>-`, and the oldest use `lfs-<id8>-`: a record that keeps one
still reads, and this build computes neither. Eight hex digits pin only 32
bits, so an old name cannot prove more than that two ids share their first
8 digits; the doctor's id cross-check reads one under that cap
([`names.rs`](../../../../control/crates/layerfs-home/src/names.rs)
`provider_prefix`, `legacy_prefix`, `matches_provider_name`). No name is
computed for a record that lacks one (owner, 2026-11-19).

| Name | Form | Rule | Source |
| --- | --- | --- | --- |
| A machine's VM or worker container | `layerfs-<id16>-<machine>`; each character of the machine name that is not an ASCII letter or digit becomes `-`; a name made before c2 keeps `layerfs-<id8>-` (and the oldest, `lfs-<id8>-`) and still reads | recorded as `vm_name` by every `machine.create` and in a new home's `docker` record; the host machine has none | [`machine.rs`](../../../../control/crates/layerfs-machine/src/record/machine.rs) `vm_name`, `built_in`; [`create.rs`](../../../../control/crates/layerfs-machine/src/lifecycle/create.rs) |
| Its data volume (`docker`, `apple-container`) | `<vm_name>-data` | follows the VM name | [`docker/lifecycle.rs`](../../../../control/crates/layerfs-machine/src/platform/docker/lifecycle.rs), [`apple_container/status.rs`](../../../../control/crates/layerfs-machine/src/platform/apple_container/status.rs) |
| A machine record without `vm_name` | none | made by an earlier build: it reads `broken` `outdated`, and every machine call that needs its VM or container is refused `Failed` (it has no `vm_name`, no call repairs it, nothing outside the home was touched) with the fix `layerfs machine remove <machine>`, which removes the record alone (widened to the chain of what is on it, UI2-8); a call on a sqlite Store on it is refused `Unavailable` with `blocked_by {machine, reason: outdated}`, as `store list` shows that Store, and the same fix (LF10); the built-in `docker` is then recorded again with its 2.0 name by the next call | [`machine.rs`](../../../../control/crates/layerfs-machine/src/record/machine.rs) `provider_name`, `no_vm_name`; [`executor.rs`](../../../../control/crates/layerfs-store/src/admin/route/executor.rs) `plan` |
| A Sandbox's run folder | `layerfs-<id16>-<sandbox>` under the run root, with its private root `<that name>.root` beside it; an earlier build wrote `layerfs-<id8>-` and the oldest `lfs-<id8>-` | a recorded Sandbox is opened under the name its record holds: this build reopens the current `layerfs-<id16>-<sandbox>` and the earlier `layerfs-<id8>-<sandbox>` (no prefix is stripped), in the run root this home computes, and so are its daemons' records, each in `daemon/<store>` of the folder its own recorded name gives (`reopen.rs` `ours`, #980), and a daemon started there makes its `daemon/<store>` in the folder its environment's record names and keeps that name (`environment_name`, `boot.rs` `start_daemon`); any other recorded name, `lfs-<id8>-` included, is refused with the fix `layerfs sandbox remove <sandbox>`, which removes its records alone and names the run folder and daemon process it left; the run root's sweep considers only `layerfs-` names | [`serve.rs`](../../../../control/crates/layerfs-sandbox/src/lifecycle/serve.rs) `sandbox_name`; [`reopen.rs`](../../../../control/crates/layerfs-sandbox/src/record/reopen.rs); [`boot.rs`](../../../../control/crates/layerfs-sandbox/src/lifecycle/boot.rs); [`force_remove.rs`](../../../../control/crates/layerfs-sandbox/src/lifecycle/force_remove.rs) |
| An unpacked image | `images/<64 hex>.2`; `.2` is the cache layout (file times restored); no other form is read | shared by the run root's Sandboxes | [`rootfs/cache.rs`](../../../../control/crates/layerfs-sandbox/src/backend/namespaces/rootfs/cache.rs) |
| Not prefixed | a Lima data disk `lfs<8 hex>` (a hash of the VM name: its ext4 label `lima-<disk>` holds 16 bytes); a Sandbox's cgroup `/sys/fs/cgroup/layerfs/<container id>`; the image build's temporary names (`lfs-image-*`); a retired docker backend's container, only as its daemon record names it (no name is computed for it) | each keeps its own form | [`lima/status.rs`](../../../../control/crates/layerfs-machine/src/platform/lima/status.rs) `disk_name`, [`instance/cgroup.rs`](../../../../control/crates/layerfs-sandbox/src/backend/namespaces/instance/cgroup.rs), [`machine_image.py`](../../../../control/crates/../../tools/machine_image.py), [`record/sandbox.rs`](../../../../control/crates/layerfs-sandbox/src/record/sandbox.rs) `retired_container` |

On a worker the prefix is the caller's: each request carries the home's id
and its prefix
([`send.rs`](../../../../control/crates/layerfs-sandbox/src/route/machine/send.rs)
`host_args`).

### Secrets

| Secret | Where it lives | Source |
| --- | --- | --- |
| PostgreSQL password | the Store's password in `secret/login/<store>.json` (0600, `{ password, changed }`), saved by `store connect`; with the record's `user` it is put into an in-memory URL on each dial. A record naming no `user` is refused `InvalidInput`; a password this home does not hold is refused `InvalidInput` with the fix `layerfs store connect <store> <url> --password-stdin`; no other password reference is read | [`secret/saved.rs`](../../../../control/crates/layerfs-home/src/secret/saved.rs), [`postgresql/login.rs`](../../../../control/crates/layerfs-store/src/backend/postgresql/login.rs) |
| Bucket key | its id (`access_key`) in `backup/<bucket>/record.json`, its secret in `secret/bucket/<bucket>.json` (0600); a record with no `access_key` is refused `Failed` with the fix that connects it again | [`bucket/record.rs`](../../../../control/crates/layerfs-store/src/backup/bucket/record.rs) `credentials`, [`bucket/secret.rs`](../../../../control/crates/layerfs-store/src/backup/bucket/secret.rs) |
| Worker secret | `machine/<m>/worker.json` (0600) | [`keys.rs`](../../../../control/crates/layerfs-home/src/secret/keys.rs) |
| Sandbox daemon keys | `sandbox/<n>/daemon/<store>/control.json` (0600), one per daemon (records layout 5) | same |
| A daemon's private key and, for a PostgreSQL Store, its URL with the password | `config/daemon.setup` (0600, in a 0700 folder) of a started Sandbox's run folder: under the home for a Sandbox on the host machine | [`spawn/daemon.rs`](../../../../control/crates/layerfs-sandbox/src/spawn/daemon.rs) `prepare`, [`store.rs`](../../../../engine/crates/layerfs-protocol/src/provision/store.rs) `DaemonStore` |

A copy of a home carries its secrets: every `worker.json` and every
daemon's `control.json`, each started host-machine Sandbox's `daemon.setup`, and every
PostgreSQL Store password and bucket key in `secret/`.

### Moving or copying a home

`layerfs home move <to>` is the one supported move
([SDK](../../api/sdk/home.md#homemove), [`home/relocate.rs`](../../../../control/crates/layerfs-inspect/src/home/relocate.rs)).
Nothing copies a home.

```text
 home move <to>     (unopened, quiet; one attempt)
   home current (layout 5), <to> absolute, new or empty, same filesystem,
   not inside a moved entry                         else refused, no effect
   take layerfs.lock; same id again
   nothing runs: host worker locks free, no live Store lease,
   no restore folder's lock held (backup.restore), no host-machine
   Sandbox with a runtime id (the host environment only
   while a daemon of it runs)                          else InUse, no effect
   rename each own entry into <to> (layerfs.json, then layerfs.lock, last)
     a rename fails -> put back what moved, Failed
   rewrite paths into moved entries:
     machine/*/record.json      daemon, image_archive
     sandbox/*/record.json      every text in daemon and environment
     sandbox/*/daemon/*/record.json  directory, inner, labels (layout 5)
     machine/*/run/*/owner      0600 file renamed over it
   generation moves once            -> {home, left: what stayed}
```

| Fact | Consequence | Source |
| --- | --- | --- |
| Each call finds its home in its root, named by an absolute path | a home moved into `<root>/home` is found by the same root, the default `~/.layerfs` included; one moved anywhere else is named by its new path as the root (it holds `layerfs.json`) | [`run/call.rs`](../../../../api/crates/layerfs-api/src/dispatch/run/call.rs) |
| It renames the home's own top-level entries (LayerFS's names and the integration folders) one by one, not the folder | `<to>` may sit inside the old folder (`~/.layerfs` into `~/.layerfs/home`); a client's `dsh/` or `connect/` stays where it was (`left`) | `relocate.rs` `own_entries`, `rename_all` |
| A started local Sandbox's record holds its run folder's absolute path (`daemon.directory`), and the run folder's `owner` marker holds the real path of the record's folder | rewritten when they name a moved entry, in both the named and the real spelling of the old home; a path into a folder that stayed is left as it is | `relocate.rs` `Moved::mapped`, [`discovery.rs`](../../../../control/crates/layerfs-sandbox/src/record/discovery.rs) `local_fields`, [`lifecycle/boot.rs`](../../../../control/crates/layerfs-sandbox/src/lifecycle/boot.rs) `mark_owner` |
| A run folder's `config/daemon.setup` and `config/helper.spec` hold absolute paths and are read only by the start that wrote them | left as they are: the move is refused while a host-machine Sandbox is open, the only one that could read them again | [`spawn/daemon.rs`](../../../../control/crates/layerfs-sandbox/src/spawn/daemon.rs), [`instance/spec.rs`](../../../../control/crates/layerfs-sandbox/src/backend/namespaces/instance/spec.rs) |
| A machine record may name a file in the home or outside it: `daemon` (an older home's host machine record, often under `runtime/`; written by the retired `machine update --daemon` and ignored, as the host daemon is the one beside the CLI) and `image_archive` | one under a moved entry is rewritten; one outside is neither moved nor rewritten | [`machine.rs`](../../../../control/crates/layerfs-machine/src/record/machine.rs) |
| A machine's records name its VM, container and volume (`vm_name`) and its worker's loopback endpoint, not a path in the home; a worker's root records paths under `/layerfs/data` | machines, their Stores and their Sandboxes are unchanged by a move | [`machine.rs`](../../../../control/crates/layerfs-machine/src/record/machine.rs) `provider_name` |
| The id in `layerfs.json` is written once and read as it is | a move keeps it. A copy would have the original's id, so the same `layerfs-<id16>-` prefix and the same recorded `vm_name`s: both homes would drive the same VMs, containers and volumes (a `docker` start replaces the worker container of that name and mounts the same volume), and on a machine a Sandbox of one name has the same record and run folder for both. So no call copies a home | [`disk/layout.rs`](../../../../control/crates/layerfs-home/src/disk/layout.rs), [`docker/lifecycle.rs`](../../../../control/crates/layerfs-machine/src/platform/docker/lifecycle.rs) `start` |
| The id in `layerfs.json` is cross-checked against every machine `vm_name` and every Sandbox daemon name, once the records scan gave a stable verdict (`home.layout`) | a replaced id, or a record copied from another home, fails `home.layout` as an error with no fix; a whole home is never moved aside for it. A copy carries the original's id and records, so it agrees and passes: this check cannot tell a copy from its original | [`doctor/probe/home/layout.rs`](../../../../control/crates/layerfs-inspect/src/doctor/probe/home/layout.rs) `identity`, [`doctor/probe/home/host_identity.rs`](../../../../control/crates/layerfs-inspect/src/doctor/probe/home/host_identity.rs) |
| A process that keeps using the old path after the move (one that was waiting for the home lock) writes there | move a home only while nothing else uses it; the old folder, left with `home/` and clients' folders, is a [LayerFS root](#the-root-and-its-home): named as the root, it finds the moved `home/`; opened as a home, every call refuses it | `relocate.rs` `nothing_runs` |

### The generation counter

`<home>/generation` holds one decimal number. It moves by one each time a
record of the home is written or removed, and never for a read, so a client
that keeps what `home get --with tree` answered reads the records again only
when `home.get`'s `generation` differs. It is not a version of any record
and orders nothing: two changes may share one read.

| Moves it | Where |
| --- | --- |
| a machine, Store, project, bucket, Sandbox or Workspace record written | `MachineRecord::write`, `StoreRecord::write`, `ProjectRecord::write`, `discovery::save_project`, `BucketRecord::write`, `SandboxRecord::write_in`, `WorkspaceRecord::write` |
| one of those removed | the machine, Store, project, bucket, Sandbox and Workspace removals, and the rollbacks of a create that had published its record |

A write moves it by calling `generation::moved(home)` (or `moved_above(path)`
where the writer holds only a record's path), so a write opts out by not
calling it: `layerfs.json`, secrets, a command's `exec` record, a lease, an
observation a later package may keep in a file do not move it. Under a machine's worker root there is no `layerfs.json`, and
nothing is counted. Counting is best effort under the file's own `flock`:
a count that cannot be written changes no outcome. A reader takes no lock
and reads 0 until the first change.

### Traces and the call log

| Output | Written when | Source |
| --- | --- | --- |
| `LAYERFS_TRACE` file | each connection to a worker appends `{at, event: "worker.connection", op, worker, sent, ms}`; with `LAYERFS_TRACE_STEP` too, one `{at, event: "step", op, step, us, ms}` line per timed step: `dispatch`, then `lease`, `store_open` and `call` for a Store call in this process (a worker-routed call asks its worker for its steps), and op `close` (`stores`, `sessions`) when a process closes its Stores | [`trace.rs`](../../../../control/crates/layerfs-home/src/log/trace.rs) |
| `trace/calls.jsonl` | every public call through the dispatcher (CLI, Node, direct `layerfs_api::call`) appends one line when it ends | [`calls.rs`](../../../../control/crates/layerfs-home/src/log/calls.rs) |

```json
{"v":1,"at":1793000004120,"ms":212,"client":"node","argv":["file","write","demo/app","main","/index.ts","<5321 bytes>"],"outcome":"ok","kind":"Committed","commit":"<66 hex>","tag":"ci:run-42"}
```

| Field | Meaning |
| --- | --- |
| `v` | line format, `1` |
| `at`, `ms` | wall-clock start (ms since the epoch) and duration on a monotonic clock |
| `client` | `cli`, `node` or `rust`; a line from before the Python binding was removed may say `python` |
| `argv` | the CLI words that would make the same call, rendered from the call table and the checked arguments ([`call_log.rs`](../../../../api/crates/layerfs-api/src/dispatch/run/call_log.rs)); a call refused before its arguments were checked logs `[family, call]` |
| `outcome` | `"ok"` or the refusal code as it was raised (`home.log` answers its public code); messages and `detail` are never logged |
| `kind`, `commit`, `layer` | the result's word (a capitalized `kind`, or a migrated call's `outcome`) and the Commit or Layer a saving call saved or names; no other result value |
| `tag` | per-call `log_tag`, else `LAYERFS_LOGS_TAG`; at most 128 bytes, no control characters, else dropped |

Values are cut to 200 characters. Content and Json arguments and every
argument its table entry flags `redact` (today the Text arguments `command`,
`message`, `old`, `new`, `password`, `url`, `pattern` and every path
argument: `path`, `left_path`, `right_path`, `from_path`, `to_path`,
`path_prefix`) are logged as `<N bytes>`; a path counts its normalized form,
one leading `/` stripped (`/a` and `a` are both `<1 bytes>`), and a glob or
grep `pattern` counts its own bytes. A refusal contributes only its code: its message and
`detail` are never logged.

No line is written for a running or killed call, worker requests, a
call's internal parts, commands outside the call table (`help`,
`--version`, `worker`), usage errors or a call whose entry
is `quiet` (`home.get`, `home.log`, `home.clear_log`, `home.move`, `sandbox.log`,
`machine.log`, and the monitoring reads `sandbox.files`, `machine.files`
and `machine.stats`). The six doctors are table calls and log a line. `LAYERFS_LOGS=0` turns the log off for the process; it is
independent of `LAYERFS_TRACE`.

## Invariants

| Rule | Enforced by |
| --- | --- |
| A reader sees the old record or the new one, never a part: write to a private temp file, then rename | [`record/file.rs`](../../../../control/crates/layerfs-home/src/record/file.rs) `write_record` |
| Records are private: files 0600, folders 0700. The run root `machine/<host>/run/` (`run/` in a worker's root) is 0755, as the backends require. Under the namespaces backend (`linux-host`, and every worker's root) `traversable` adds only o+x to each folder from the run root up to the home or worker's root that lacks it, so a Linux home and its `machine/` and `machine/linux-host/` are 0701: commands run as another identity and must pass, never list. A worker's root and its `store/` and `sandbox/` are made 0755 by its launcher. `home.doctor`'s records check (`home.record`), which scans the home only, accepts both modes: a home folder is an error only with a group bit or with read or write for others (mask `076`); a Store's own folder must be 0700 and a record file 0600 (mask `077`) | [`record/file.rs`](../../../../control/crates/layerfs-home/src/record/file.rs) `private_dir`, `traversable`; [`send.rs`](../../../../control/crates/layerfs-sandbox/src/route/machine/send.rs) `host_args`; [`setup/worker.rs`](../../../../control/crates/layerfs-machine/src/setup/worker.rs); [`doctor/probe/home/scan.rs`](../../../../control/crates/layerfs-inspect/src/doctor/probe/home/scan.rs) `folder`, `store_folder`, `file_mode` |
| A record holds facts and at most one `op`; states such as `running` are derived when read; reading never clears an intent | [`intent.rs`](../../../../control/crates/layerfs-home/src/record/intent.rs) |
| Liveness compares pid, kernel start time and boot id, so a reused pid is not the owner; a compaction's recorded owner also compares its PID namespace, so a probe in another namespace never reads it as live | [`intent.rs`](../../../../control/crates/layerfs-home/src/record/intent.rs), [`process.rs`](../../../../control/crates/layerfs-home/src/record/process.rs) |
| Lock order is home, start, Store, Sandbox; none is held across a worker call, a VM boot or a byte transfer, except `start.lock` across its start | [`lock/home.rs`](../../../../control/crates/layerfs-home/src/lock/home.rs), [`boot.rs`](../../../../control/crates/layerfs-machine/src/lifecycle/boot.rs) |
| A stale lease (its process gone) is removed under the Store lock by the next lease taker, or by `store.move`, `store.remove` and `store.disconnect`, and logged to `log/leases.jsonl`; reads leave it | [`lease.rs`](../../../../control/crates/layerfs-store/src/admin/open/lease.rs) |
| Only host processes take `layerfs.lock`; a worker's root is never treated as a home | [`lock/home.rs`](../../../../control/crates/layerfs-home/src/lock/home.rs), [`disk/guest.rs`](../../../../control/crates/layerfs-home/src/disk/guest.rs) |
| A password never reaches a record: `store.connect` refuses a URL that names a user or carries a password; the record keeps the `user` only; the password is a home secret | [`postgresql/connect.rs`](../../../../control/crates/layerfs-store/src/backend/postgresql/connect.rs) `refuse_login`, [`postgresql/login.rs`](../../../../control/crates/layerfs-store/src/backend/postgresql/login.rs) |
| A trace or call-log line that cannot be written changes no outcome and is not retried | [`trace.rs`](../../../../control/crates/layerfs-home/src/log/trace.rs), [`calls.rs`](../../../../control/crates/layerfs-home/src/log/calls.rs) |
| A call-log line is one `write` on a file opened `O_APPEND` and closed, so a long-lived process never writes into a rotated or reset file; nothing is written where `layerfs.json` is absent | [`calls.rs`](../../../../control/crates/layerfs-home/src/log/calls.rs) |

## Limits and failures

| Limit or failure | Value or error | Source |
| --- | --- | --- |
| Home lock, Store lock, Sandbox lock held by another | `Unavailable` after 120 s, nothing changed | [`lock/home.rs`](../../../../control/crates/layerfs-home/src/lock/home.rs), [`lock/entity.rs`](../../../../control/crates/layerfs-home/src/lock/entity.rs) |
| Machine start lock held | `Unavailable` after 600 s | [`boot.rs`](../../../../control/crates/layerfs-machine/src/lifecycle/boot.rs) |
| Discovery turn (project `serve.lock`, Sandbox `sandbox/.<n>.lock`) held | `Busy` after 60 s | [`record/discovery.rs`](../../../../control/crates/layerfs-store/src/data/project/record/discovery.rs) |
| Live `op` on the entity | `Busy` | [`intent.rs`](../../../../control/crates/layerfs-home/src/record/intent.rs) |
| Dead owner, uncertain `op` | `Unresolved`; `detail` names the entity and the intent | same |
| Bad name or relative home | `InvalidInput` | [`names.rs`](../../../../control/crates/layerfs-home/src/names.rs), [`run/call.rs`](../../../../api/crates/layerfs-api/src/dispatch/run/call.rs) |
| New machine name | at most 38 characters, else `InvalidInput` stating the limit: a VM name is at most 63 characters and `layerfs-<id16>-` takes 25. A machine made earlier with a longer name keeps its recorded VM name | [`create.rs`](../../../../control/crates/layerfs-machine/src/lifecycle/create.rs) `NEW_NAME_MAX`, [`spec.rs`](../../../../control/crates/layerfs-machine/src/setup/spec.rs) `plain_name` |
| New `lima` machine name | shorter where Lima's home path is long: Lima refuses an instance whose socket path `<Lima home>/<VM name>/ssh.sock.<16 digits>` is not shorter than 104 characters, so the VM name is at most 76 minus the length of the Lima home (`LIMA_HOME`, else `~/.lima`, links resolved) and the machine name 25 less; else `InvalidInput` stating the longest name that fits on this host | [`lima/name_limit.rs`](../../../../control/crates/layerfs-machine/src/platform/lima/name_limit.rs), [`create.rs`](../../../../control/crates/layerfs-machine/src/lifecycle/create.rs) `provider_room` |
| New machine whose VM name another machine has | `Exists`, before any effect: a VM name keeps no punctuation (`a.b` and `a_b` both give `…-a-b`), and the new name is compared with each machine's recorded `vm_name` (a record without one is skipped) | [`create.rs`](../../../../control/crates/layerfs-machine/src/lifecycle/create.rs) `new_name` |
| Sandbox name ending in `.root` | `InvalidInput`: `<name>.root` in the run root is another Sandbox's private root | [`create.rs`](../../../../control/crates/layerfs-sandbox/src/lifecycle/create.rs) |
| PostgreSQL Store whose password this home does not hold, or whose record names no `user` | `InvalidInput`; the first with the fix `layerfs store connect <store> <url> --password-stdin` | [`postgresql/login.rs`](../../../../control/crates/layerfs-store/src/backend/postgresql/login.rs) `dial`, `read` |
| A folder that is not a LayerFS 2.0 home (a `layerfs.json` of another layout, or anything but `layerfs.lock`, the integration folders and `.DS_Store` with no `layerfs.json`) | `Unsupported`, fix `mv <home> <home>.old && layerfs home init`; nothing written ([Opening a home](#opening-a-home)) | [`disk/layout.rs`](../../../../control/crates/layerfs-home/src/disk/layout.rs) `foreign` |
| A home that lost its `layerfs.json` (its data with no marker: `store/`, `machine/`, `sandbox/`, `backup/`, `secret/`, `trace/`, `log/`, `incoming/`, `generation`) | `Unsupported`, fix `layerfs home init --adopt`; without `--adopt` nothing is written; with it only `layerfs.json` is written (the whole `home_id` the machine records keep, else the longest prefix older records agree on plus a random tail, or a fresh id), the data is never moved or rewritten, and the read only audit's findings are `warnings`; `home get` is `broken` `missing` with the same fix and `home.layout` fails with it (layerfs-project#752, c6) | [`disk/layout.rs`](../../../../control/crates/layerfs-home/src/disk/layout.rs) `classify`, `DATA`, `data_without_marker`; [`init.rs`](../../../../control/crates/layerfs-inspect/src/home/init.rs) `init`, `adopted_id`, `audit` |
| A machine's worker root (its data disk: worker data, `incoming/init-*` or `log/worker.log`, no `trace/`, `backup/` or `layerfs.json`) | `Unsupported`, fix `unset LAYERFS_ROOT`; `home get` is `broken` `unsupported`; `home.layout` fails and no records are read; nothing is written and the disk is never moved or initialized | [`disk/layout.rs`](../../../../control/crates/layerfs-home/src/disk/layout.rs) `worker_root`, `worker_root_shape`, `worker_root_fix` |
| A `layerfs.json` id that disagrees with a record's provider name | `home.layout` fails (error, no fix): the record path and the recorded and expected names are in the message, and a whole home is never moved aside for it; eight-hex legacy names compare only their first 8 digits (32 bits) | [`doctor/probe/home/host_identity.rs`](../../../../control/crates/layerfs-inspect/src/doctor/probe/home/host_identity.rs) `mismatch`, [`names.rs`](../../../../control/crates/layerfs-home/src/names.rs) `matches_provider_name` |
| Call log size | rotates past 16 MiB to the one `calls.1.jsonl` under a non-blocking `flock` on `calls.lock`; `home.clear_log` waits for that lock, truncates in place and removes the rotated file | [`calls.rs`](../../../../control/crates/layerfs-home/src/log/calls.rs) |
| Other log sizes | One rule: past 16 MiB a log moves once to its `.1` name, replacing the one before. `log/*.jsonl` (`leases`, `repair`, and `exec` on the side that keeps the command records): a writer opens, appends one line and closes, and a log then past the size is renamed to `<name>.1.jsonl` under a non-blocking `flock` on `log/rotate.lock`; a writer that does not get the lock skips it. `log/uncertain.jsonl` never rotates: it is the only record of uncertain outcomes. A machine's `/layerfs/data/log/worker.log` is renamed to `worker.1.log` only when a worker starts, never while one runs ([workers](../machines/workers-and-reach.md#the-workers-log)). A Sandbox's `daemon.log` is new with its run folder and goes with it: it is never rotated and there is no `daemon.1.log` ([Backends](../sandboxes/backends.md#spawn-one-daemon-process-on-this-kernel)) | [`record/file.rs`](../../../../control/crates/layerfs-home/src/record/file.rs) `log_line`, [`rotate.rs`](../../../../control/crates/layerfs-home/src/log/rotate.rs), [`setup/worker.rs`](../../../../control/crates/layerfs-machine/src/setup/worker.rs) `log_start` |
| `home.log` page | default 200, at most 1000 lines, and at most 1 MiB of stored lines before it ends early with a cursor (64 KiB before version 28 of the call surface, which cut a page short whatever its limit); the filters (`--store`, `--writes`, `--not-by`, `--not-tag`, `--untagged` and the rest) are applied while the two files are read, so a page is never short for want of a scan; `--writes` asks the call table's write class, which the API layer passes to the reader; a cursor carries its call and filters (another call's, or one given with different filters, is `InvalidInput`); a cursor after a rotation or clear is stale (`InvalidInput`); a torn line is counted in `skipped` | same, and [`home/log.rs`](../../../../api/crates/layerfs-api/src/families/home/log.rs) |

## Demonstration

| Test or example | Command | Platform | Shows |
| --- | --- | --- | --- |
| `layerfs-inspect/tests/doctor/home_layout.rs` | `cargo +1.85.1 test --locked -p layerfs-inspect --test doctor home_layout` | macOS, Linux | an empty or missing home (a lone `layerfs.lock` and the temporary included) gets a layout and id; a stray file with no `layerfs.json`, and a `layerfs.json` of layout 1, 2 or 4, is `Foreign`, refused with the fix and left byte-identical; a broken `layerfs.json` is `Failed`; a home's data with no marker is `DataWithoutMarker` only with a record that decodes (folder names alone are `Foreign`), refused with `layerfs home init --adopt`, and `--adopt` writes a 32-hex marker while every data byte stays the same; a machine record's whole `home_id` is written exactly and different ones are refused; for older records the longest agreed prefix is kept, disagreeing or undecodable records are refused, and a current home is untouched (c6) |
| `layerfs-home/tests/records/op_intent.rs` | `cargo +1.85.1 test --locked -p layerfs-home --test records op_intent` | macOS, Linux | `Busy`, `Unresolved` and stale intents; the per-entity lock |
| `layerfs-home/tests/records/typed_names.rs` | `cargo +1.85.1 test --locked -p layerfs-home --test records typed_names` | macOS, Linux | each name kind's refusals and texts |
| `layerfs-sandbox/tests/users/typed_records.rs` | `cargo +1.85.1 test --locked -p layerfs-sandbox --test users typed_records` | macOS, Linux | typed records answer their stable shape and read past `"v"` |
| `layerfs-home/tests/json_codec.rs` | `cargo +1.85.1 test --locked -p layerfs-home --test call json_codec` | macOS, Linux | base64 and quoted strings round-trip exactly |
| `layerfs-api/tests/logs.rs` | `cargo +1.85.1 test --locked -p layerfs-api --test calls log` | macOS, Linux | the call log's lines, rotation and reset |
| `layerfs-home/tests/log/filters.rs` | `cargo +1.85.1 test --locked -p layerfs-home --test log filters` | macOS, Linux | `home.log`'s `--store` (by the line's words, removed projects included), `--not-by`, `--not-tag`, `--untagged` and `--writes`, their refusals and their cursor, and a page that holds 1000 lines up to 1 MiB |

