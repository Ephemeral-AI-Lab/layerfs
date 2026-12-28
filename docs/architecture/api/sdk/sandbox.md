# sandbox family

> **Status:** Current architecture guide for LayerFS 2.0.0; maintained with the source.

The `sandbox` calls: start, list, read, remove and check a named Sandbox (an environment on a machine, bound to no project, that runs one Workspace daemon per Store its mounts name), and read its files and its daemons' logs, within the [SDK](README.md). `sandbox.doctor` is one of [the doctors](../../control/doctor/README.md).

| | |
| --- | --- |
| Source | [`crates/layerfs-api/src/families/sandbox`](../../../../api/crates/layerfs-api/src/families/sandbox) (one file per call), [`layerfs-sandbox/src`](../../../../control/crates/layerfs-sandbox/src) (`family.rs`, `create.rs`, `list.rs`, `get.rs`, `remove.rs`, `state.rs`, `lifecycle.rs`, `force.rs`, `inspect/files.rs`, `inspect/roots.rs`, `inspect/root.rs`, `inspect/log.rs`) |
| Runs by default | `list`: the caller's process, home records only. `create`, `get`, `remove`: records and locks in the caller's process, then the Sandbox's machine: this process for a local machine, else the machine's worker. `files`, `log`: where the Sandbox's run folder is, on the [inspection route](../../control/sandboxes/inspect.md), with no lock, lease or daemon. `doctor`: [the doctors](../../control/doctor/README.md) |
| Design | [Sandboxes](../../control/sandboxes/README.md), [inspection](../../control/sandboxes/inspect.md), [daemon channel and exec](../../control/sandboxes/daemon-channel-and-exec.md), [backends](../../control/sandboxes/backends.md) |

## Calls

```text
 create <name> [--machine M] [--workspaces K]   (the environment; no daemon yet)
                     |
                     +--> workspace mount <project> <branch> --sandbox <name>
                     |        (the first mount from a Store starts that Store's daemon)
                     +--> list / get [--with stats]   (records; get asks each daemon)
                     +--> files [path] / log           (its roots, home, root; its log)
                     +--> doctor                       (record, runtime, daemon, Workspaces)
                     v
                  remove <sandbox> [--force]   (ends its daemons and its environment;
                                                clears any incomplete record)
```

| Call | Short answer | MCP |
| --- | --- | --- |
| [`sandbox.create`](#sandboxcreate) | `{ ok }` | `work` |
| [`sandbox.list`](#sandboxlist) | `{ items: [{ sandbox, stores }] }` | `admin` |
| [`sandbox.get`](#sandboxget) | `{ state }` + `workspaces` when any | `admin` |
| [`sandbox.remove`](#sandboxremove) | `{ ok }` | `admin` |
| [`sandbox.files`](#sandboxfiles) | `{ items }`, or a file window `{ text }` | `admin` |
| [`sandbox.log`](#sandboxlog) | `{ items: [{ text }] }` | `admin` |
| [`sandbox.doctor`](#sandboxdoctor) | the doctor report | `admin` |

Every call but `create` names the Sandbox by the positional `sandbox`. A
folder scope refuses every `sandbox` call (`out of scope: sandbox.<call>`).

**A Sandbox's state** ([`state.rs`](../../../../control/crates/layerfs-sandbox/src/status/state.rs))
is derived from its record and its machine's record, with no probe, in this
order: `busy` with `op { name, phase, started_at }` while a `create` or
`remove` runs (a dead `create` or `remove` `op`, even `uncertain: true`, is
ignored on reads and settles into `last_op` on the next write); `broken`
`missing` with no runtime id; `blocked` with
`blocked_by { machine, reason }` while its machine is not ready; `broken`
`unsupported` for the retired docker backend; `broken` `lost` or
`not_answering` when a `get` recorded it; else `ready`. Every broken
Sandbox's `fix` is `layerfs sandbox remove <sandbox>`; the long form's
`message` says why. `list` and `get` start no machine.

### sandbox.create

Start a named Sandbox on a machine; mounts start each project's Store daemon in it.

```text
CLI     layerfs sandbox create <name> [--machine M] [--image I] [--workspaces K] [--progress]
Node    await layerfs.sandbox.create(name, { machine, image, workspaces, on_progress })
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `name` | name | the new Sandbox's name |
| `machine` option | name | the machine to run on; default: this host's machine |
| `image` option | image | the image the Sandbox runs; default: the machine's own |
| `workspaces` option | int | the Workspaces each of its daemons holds at most (K), 1 to 256; default: its machine's (`machine update --workspaces`), else 16 |
| `on_progress` option | function |  |

| Answer | Keys |
| --- | --- |
| short | when set: `ok`, `unchanged` |
| long | `ok, unchanged, outcome, sandbox, machine, platform, image, backend, route, state, created_at, workspaces` |
| call | sends progress; writes one call-log line; MCP `work` |

**Records layout 5.** A Sandbox is an *environment*: a runtime on a machine
(a root of its own under the `namespaces` backend; folders only on macOS
`macos-host`) bound to no project. It runs no daemon when it is created.
[`workspace mount <project> <branch> --sandbox <name>`](workspace.md#workspacemount)
starts the daemon of the project's Store in it when none runs
([`route/place.rs`](../../../../control/crates/layerfs-sandbox/src/route/place.rs)),
and that one daemon serves every project of its Store mounted there: a
Sandbox runs at most one daemon per Store. Each daemon reads K when it
starts. The Sandbox record keeps `layout: 5`, its `environment` and one
`daemons` entry per Store (`store`, `workspaces`, `state` `starting` or
`started`, and for a PostgreSQL Store whose address or login changed since it
was connected `dials`, the Store's `dial_revision` of the last mount placed
on that daemon, a token and no secret); each daemon's own record and keys are in the Sandbox's folder
`daemon/<store>/` (`record.json`, `control.json`), and its run folder is
`daemon/<store>/` of the environment's folder. A Store is in use (`store
move`, `remove`, `disconnect`, `backup restore` refuse `InUse`) while a
Sandbox records a daemon of it, `starting` included: the entry is written
under the home lock before the mount that starts the daemon is sent.

The name is checked with its machine under one home lock, where it is
claimed with the `op` `create`; a started name taken anywhere in the home is
`Exists`. An incomplete or cooperatively stopped `sandbox.create` is taken over
on rerun (`unchanged: true`, `outcome: "unchanged"` when already committed with
matching arguments, or `Exists` with fix `layerfs sandbox remove <name>` if
arguments differ or an older worker refuses it). The machine starts the
environment, and the record is written once with the answer, dropping the `op`;
a fresh refused start removes the record, while a cooperative stop before
entering `start` (or during `--image` copy) writes `last_op` (`outcome: "stopped"`)
and returns `Stopped { phase, committed: false, where }`.
Nothing starts a stopped machine. A Sandbox recorded by an earlier build
(layout 3: one project, one daemon) is never migrated: any call that would
run it is refused `Unsupported` with a message to remove it and create it
again (`fix` `layerfs sandbox remove <name>`), and `sandbox remove` removes
only its records ([`record/reopen.rs`](../../../../control/crates/layerfs-sandbox/src/record/reopen.rs) `layout_3`).

`--image` is a `sha256:` digest, a Docker image Id or a Docker reference:
one the machine holds (unpacked, or in its archive) starts at once; any other
is copied from the host's Docker first, as
[`machine load-image`](machine.md#machineload_image) does, with its
refusals. `macos-host` runs no image (`Unsupported` `{reason: "host"}`).
Without it the root is the machine record's image (not on `docker`), else
the sealed bundle's archive
([`deploy.rs`](../../../../control/crates/layerfs-sandbox/src/deploy.rs),
[`load.rs`](../../../../control/crates/layerfs-sandbox/src/image/copy/load.rs)).
Progress: with `--image`, the copy's `inspect`, `lock`, `export`, `send`,
`unpack`; then `start` (`commit`, emits periodic `alive_ms` heartbeats while
blocking, and checks cooperative stop before entering).

A start that fails is `Failed` in words: "Sandbox `<name>` did not start:
it stopped `<where>`: `<cause>`". Its `detail` holds what was started and
what was removed
([`lifecycle/boot.rs`](../../../../control/crates/layerfs-sandbox/src/lifecycle/boot.rs) `abandon`).
Its `fix` is `layerfs machine doctor <machine>` unless the refusal names a
closer one. A daemon that a mount starts and that fails is the mount's
refusal, in the same words. A start whose cleanup failed is `Unknown` and
says what is left; a create whose outcome is not known is `Unknown`, and its
record keeps the `op` (`uncertain: true`, unowned) without blocking reads as
`unresolved`; rerunning `sandbox create` or `sandbox remove` clears or takes it
over, while `mount` and `workspace` writes refuse `Unavailable` with a fix
naming `sandbox create` or `sandbox remove`.

| Refusal | When |
| --- | --- |
| `Exists` | the name is taken in the home, a taken-over committed create differs in settings, or an older worker rejects takeover |
| `InvalidInput` | the host machine's name or `docker` as the name (they name the built-in machines), a name ending in `.root`, or `--workspaces` outside 1 to 256 |
| `Unsupported` | an `--image` on `macos-host`; an image for another architecture or OS; a Sandbox of an earlier build |
| `Capacity` | copying the image needs `2 × size × 1.05` bytes, less what a resumed copy staged, and the machine has fewer (`detail { needed_bytes, free_bytes, path }`, `fix: layerfs machine prune <machine> --unused`) |
| `Unavailable` | the machine is stopped (`detail { what: "machine" }`) or Docker cannot be read (`detail { what: "docker" }`) |
| `Failed` | the start failed: what stopped it in words, `fix` as above |
| `Unknown` | the start's answer was lost; the record keeps the `op` (unowned, settles on rerun or `sandbox remove`) |
| `Stopped` | cooperatively stopped before `start` or during `--image` copy; `last_op` written (`outcome: "stopped"`) |

```console
$ layerfs sandbox create tests --progress
{"phase":"start","done":0,"total":1}
{"phase":"start","done":1,"total":1}
{"ok":true}
```

### sandbox.list

Every Sandbox in the home, or one project's or one machine's. Records layout 5: a project's Sandboxes are those that run a daemon of its Store.

```text
CLI     layerfs sandbox list [--project P] [--machine M] [--limit 100] [--cursor C]
Node    await layerfs.sandbox.list({ project, machine, limit, cursor })
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `project` option | project | list only the Sandboxes running a daemon of this project's Store |
| `machine` option | name | list only the Sandboxes on this machine |
| `limit` option | int | the most rows in one page, 1 to 1000; default `100` |
| `cursor` option | text | the `next_cursor` of the page before; it carries the filters |

| Answer | Keys |
| --- | --- |
| short | `items`; when set: `next_cursor` |
| long | `items, next_cursor` |
| `items[]` short | `sandbox`, `stores`; when set: `workspaces`, `workspaces_not_listed`, `state`, `op`, `blocked_by`, `reason`, `fix` |
| `items[]` long | `sandbox, stores, workspaces, workspaces_not_listed, state, op, blocked_by, reason, fix, message, machine, platform, image, created_at` |
| `items[].workspaces[]` short | `workspace`, `branch` |
| `items[].workspaces[]` long | `workspace, branch` |
| call | pages by `limit` and `cursor`; writes one call-log line; MCP `admin` |

Reads records only and asks no machine or daemon. A row is the Sandbox's
name, the Stores its daemons serve, the Workspaces this home records (`[{workspace,
branch}]`) and its state when not ready; `workspaces_not_listed` is true for
a Sandbox whose Workspace records live in its machine. A page ends after
`limit` rows (1 to 1000) or early at 64 KiB, with a `next_cursor` that
carries the filters; a cursor of other filters is `InvalidInput`.

```console
$ layerfs sandbox list
{"items":[{"sandbox":"tests","stores":["shop"]}]}
```

### sandbox.get

One Sandbox: its state and its Workspaces.

```text
CLI     layerfs sandbox get <sandbox> [--with stats]
Node    await layerfs.sandbox.get(sandbox, { with })
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `sandbox` | name | a Sandbox name |

| Answer | Keys |
| --- | --- |
| short | `state`; when set: `workspaces`, `op`, `blocked_by`, `reason`, `fix`, `observed_at` |
| long | `state, workspaces, op, blocked_by, reason, fix, observed_at, message, sandbox, stores, machine, platform, image, backend, route, created_at, workspace_capacity, daemons, network` |
| `daemons[]` short | `store`, `workspaces`; when set: `mounted`, `ended`, `message` |
| `daemons[]` long | `store, workspaces, started, mounted, ended, message` |
| `workspaces[]` short | `workspace`, `branch`; when set: `running`, `state`, `op`, `reason`, `fix` |
| `workspaces[]` long | `workspace, branch, running, state, op, reason, fix, path, commit, base_layer, mounted_at, branch_moved, pending_merge, commands, id` |
| `workspaces[].running[]` short | each a `exec` |
| `workspaces[].commands[]` short | `exec` |
| `workspaces[].commands[]` long | `exec, started_at, program, tag, caller` |
| `--with stats` | adds `daemon`, `usage`, `usage_reason`, `daemon_capacity`, `workspaces` |
| call | writes one call-log line; MCP `admin` |

Starts from the records and, for a Sandbox they say is ready (or `lost`, or
`not_answering`), asks each of its daemons for its Workspaces once per
project its Workspace records name, on the route its other calls take (a
daemon list is per project). A daemon with no Workspace records here is
asked for its capacity model, which names no project, so every daemon is
asked; a host daemon that ended itself idle is not. Reads wait at most 2 s
for a daemon to admit them (`capacity::WAIT`), not the 60 s an operation
waits. A list is `ready` while one daemon answers, its other daemons'
refusals kept in their `daemons` rows; when none answers, the first
refusal decides: a machine that says the Sandbox does
not run is `broken` `lost`; a daemon that admits no control connection is
`broken` `not_answering`, its `message` naming the refusal code and resource
(`(Capacity on daemon_control_slot)`, no counts — `daemon_capacity` reports
only `{ open, limit }` on a ready read); a
daemon that closes the connection before admitting it or does not answer
in the bound, and a machine that does not answer, is `unknown`, with `observed_at`
(when its state was last known). The record is written only when that
changes its `reason` (which moves the home's `generation`); when it was
observed is kept in `observed.json` beside the record, which does not.
Reading never clears an `op`.

Each Workspace is named by its handle `workspace` (`<sandbox>:<name>`), its
`branch`, the exec ids `running` in it now and, when not ready, its `state`
(`busy` with `op.name` `mount`, `commit` or `unmount`; `broken` with
`fix: layerfs workspace unmount <workspace> --discard --force`: `reason: failed`
for a broken Workspace (a failed kernel request stopped its FUSE mount, or its
overlay failed; its uncommitted changes are lost) whatever its activity,
else `unresolved` for `uncertain` and `failed` otherwise, matching
`workspace status`, #1426, #469). The long
row adds `path`, `commit`, `base_layer`, `mounted_at`, `branch_moved`,
`pending_merge`, `commands` (`[{exec, started_at, program, tag, caller}]`; no
argument or environment value is shown) and `id`. The Sandbox's long form
adds `sandbox`, `stores` (the Stores its daemons serve), `machine, platform, image, backend, route,
created_at`, `workspace_capacity` (K: the create's `--workspaces`, else
its machine's, else 16; what its next daemon starts with), `daemons` and
`network`. `daemons` is one row per daemon its record names: its `store`,
its K as recorded when it started (`workspaces`), `started` (false while a
mount starts it), how many Workspaces it `mounted` when it answered,
`ended` for a host daemon that ended itself idle, and the `message` of one
that did not answer. `platform` is `docker`, `mac` or
`linux`; `backend` `process` (a macOS host process) or `namespaces`; `route`
`nfs` for a macOS host process, else `fuse`
([`select.rs`](../../../../control/crates/layerfs-sandbox/src/backend/select.rs)).
`network` is a `namespaces` Sandbox's own network as its record keeps it
from the create: its host end on the machine and its commands' address,
`lfs<id12> <address>/31` (null for a `process` Sandbox;
[Backends: own network](../../control/sandboxes/backends.md#every-namespaces-sandboxs-own-network)).

`--with stats` adds `stats`, null unless the Sandbox is ready: `daemon`
(`{pid, started_at}`), `usage` (`{cpu_ms, memory_bytes, memory_peak_bytes,
memory_file_bytes, pid_count, oom_kill_count}` of its cgroup, or null with
`usage_reason`: `host_process`, `not_supported`, `cgroup_v1`, `no_cgroup`,
`not_observed`, `no_controller`), `daemon_capacity` (`{open, limit}`, the daemon's control-connection count
and limit, one more bounded call) and `workspaces`
(`[{workspace, overlay_bytes, usage, usage_reason}]`). A Workspace's `usage` is
that of its `ws-<workspace>` group: the usage of its commands since the
Workspace's first command; a Workspace with no command running is omitted from
the list.

Run on macOS (`macos-host`) with a debug build (`daemon_capacity` updated for the `{open, limit}` shape):

```console
$ layerfs sandbox get tests
{"state":"ready"}
$ layerfs sandbox get tests --with stats
{"state":"ready","workspaces":[{"workspace":"tests:agent","branch":"agent"}],"stats":{"daemon":{"pid":75696,"started_at":"2026-11-18T22:05:16Z"},"usage_reason":"host_process","daemon_capacity":{"open":1,"limit":32},"workspaces":[{"workspace":"tests:agent","overlay_bytes":77824,"usage_reason":"host_process"}]}}
```

### sandbox.remove

Stop a Sandbox and remove it.

```text
CLI     layerfs sandbox remove <sandbox> [--force] [--progress]
Node    await layerfs.sandbox.remove(sandbox, { force, on_progress })
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `sandbox` | name | a Sandbox name |
| `force` option | bool | remove it even while Workspaces are mounted or commands run; uncommitted changes are lost |
| `on_progress` option | function |  |

| Answer | Keys |
| --- | --- |
| short | each when set: `ok`, `unmounted`, `left` |
| long | `ok, unmounted, left, outcome, sandbox` |
| call | sends progress; writes one call-log line; MCP `admin` |

Records its `op` (`remove`) before it stops the Sandbox and removes the
record at the end; progress is its phases `cancel` (with `--force`, one per
command this home records), `stop` and `delete`. With `--force`, each
running command is cancelled first (SIGTERM, then SIGKILL after 5 s), then
the Sandbox is stopped anyway: `unmounted` lists the Workspaces it ended,
whose uncommitted changes end with it. On the host machine a forced remove works
from the Sandbox's own records: it calls no daemon, checks the runtime's
identity and ends its mounts and processes
([`force_remove.rs`](../../../../control/crates/layerfs-sandbox/src/lifecycle/force_remove.rs)).
Once the runtime is confirmed stopped, either forced path ends the mount
intent each of its Workspaces held in the Store, once each (by the Branch
name and Workspace id their records keep on the host machine; by the bound ids its
worker holds on a machine, which hands them back to the caller to end with
the Store's own URL when it could not dial a PostgreSQL Store's), and each one it could not end is a `left`
sentence naming why and what ends it there
([`mount_intents.rs`](../../../../control/crates/layerfs-sandbox/src/lifecycle/mount_intents.rs)).
Outside a Workspace's own unmount and the close of a gone daemon (which ends
its Workspaces' the same way once its process is stopped or proven gone,
[sandboxes](../../control/sandboxes/README.md)), nothing else ends a mount
intent: `store compact` and the other GC calls settle only an intent the
Store's admission proves unowned.
`outcome` (long form) is `removed`, `already_gone` (its runtime was gone, or
it never recorded one; `left` says what may remain). A Sandbox of the
retired docker backend is also `already_gone`: its records go, and `left`
says its container of the retired docker backend was not touched, with
"`docker rm -f <container>` removes its container" when its daemon record
keeps the container's name, else "its record does not name its container
(`docker ps -a` lists them)". A Sandbox whose record names a run folder this
home does not give it (an earlier build's `lfs-` name) is also `already_gone`:
its records go, and `left` names that run folder and its daemon process,
neither touched, with the `rm -rf` that removes the folder (one shell word)
and a `kill` of the process only while the process its record identifies
(id, start time and boot) still runs; otherwise it says the process is gone
(RV3 FAIL 4). Two more cases go by their records alone, with no signal sent,
and answer `already_gone` with `left`: a local record this build does not
read (a field a 2.0 record always has missing or of another shape, or a
`process` record on Linux; every other call refuses it with the fix
`layerfs sandbox remove <sandbox>`; RV3 FAIL 2, 3), and a Sandbox on a
machine whose record has no 2.0 name, whose worker is not asked either
(RV3 FAIL 1). So does a Sandbox on a machine whose VM a live read found
`missing`, its worker not asked: no retired tombstone is written, since a VM
a provider did not list may come back with its daemon running, and `left`
names `layerfs store repair-mount-holders <project> <branch> list` for the
mount intents it held (#787 review). `stop` is marked `commit`, emits periodic
`alive_ms` heartbeats while blocking, and checks cooperative stop before
entering `stop` (writing `last_op`). A lost answer keeps the record with the
`op` uncertain (unowned) without blocking reads as `Unresolved`, and settles into
`last_op` on the next write; any other refusal leaves the
Sandbox as it was ([`remove.rs`](../../../../control/crates/layerfs-sandbox/src/lifecycle/remove.rs)).
It was `sandbox.close`, removed with no alias.

| Refusal | When |
| --- | --- |
| `Busy` | without `--force`, a command runs in one of its Workspaces (`running`, the exec ids); another live operation holds the Sandbox |
| `InUse` | without `--force`, a Workspace is mounted (`workspaces`, the handles) |
| `Failed` | the stop or delete failed; a failed stop is not followed by a delete |
| `Unknown` | the machine's answer was lost; or with `--force` a command's cancel was not confirmed (`running`) |

Run on macOS (`macos-host`) with a debug build:

```console
$ layerfs sandbox remove tests
{"error":"InUse","message":"Sandbox tests still holds 1 Workspace(s); commit or unmount them first","workspaces":["tests:agent"]}
$ layerfs workspace unmount tests:agent
{"ok":true}
$ layerfs sandbox remove tests --progress
{"phase":"stop","done":1,"total":3}
{"phase":"delete","done":2,"total":3}
{"phase":"delete","done":3,"total":3}
{"ok":true}
```

### sandbox.files

A Sandbox's files: its roots, one page of a folder, or one byte window of a file.

```text
CLI     layerfs sandbox files <sandbox> [path] [--depth 1] [--limit 100] [--cursor C] [--byte-offset 0] [--byte-length 262144]
Node    await layerfs.sandbox.files(sandbox, path?, { depth, limit, cursor, byte_offset, byte_length })
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `sandbox` | name | a Sandbox name |
| `path` | text | an absolute path as the Sandbox's commands see it; left off, the Sandbox's roots; optional |
| `depth` option | int | how many levels of a folder a page walks, 1 to 32; default `1` |
| `limit` option | int | the most rows in one page, 1 to 1000; default `100` |
| `cursor` option | text | the `next_cursor` of the page before |
| `byte_offset` option | int | where a file's window starts; default `0` |
| `byte_length` option | int | the window's length in bytes, at most 1048576; default `262144` |

| Answer | Keys |
| --- | --- |
| short | each when set: `items`, `next_cursor`, `text`, `binary`, `size`, `next_byte_offset` |
| long | `items, next_cursor, text, binary, size, next_byte_offset, type` |
| `items[]` short | `path`, `type`; when set: `size`, `not_read` |
| `items[]` long | `path, type, size, not_read, role, depth, mode, modified_at, target, fs, workspace` |
| call | pages by `limit` and `cursor`; writes no call-log line; MCP `admin` |

Reads what is in a Sandbox: its roots, one page of a folder, or one byte
window of a file, in its home and, for a Sandbox with a root of its own, in
that root. It is a read for a UI that shows a tree: no lock, no lease, no
daemon call, nothing written and no call-log line. An option that does not
apply to what `path` is (a `limit` for a file, a `byte_offset` for a folder)
is checked for its range and not used. `depth` is 1 to 32; `byte_length` is
1 to 1 MiB.

**The roots** (no `path`): a page that is never continued, each entry with a
`role` (long form), in this order.

| `role` | Entry | From |
| --- | --- | --- |
| `workspace` | one per mounted Workspace: `type: "dir"`, `not_read: "mount"`, `path` its mount (`/layerfs/workspaces/<name>` in a Sandbox with a root of its own; the home's `sandbox/<sandbox>/workspaces/<name>` on `macos-host`, #846), `workspace` its handle. Ordered by path, shorter first | the Workspace records on the side that keeps them. The mount is never `stat`ed or opened: a stopped daemon cannot hang the answer |
| `home` | `type: "dir"`, `path` `HOME` for the Sandbox's commands: `/layerfs/home` in a Sandbox with a root of its own, else `<run folder>/tmp`. It is the run folder's `tmp/` either way | the run folder |
| `log` | `type: "file"`, `path` `<run folder>/daemon.log` (the environment's own log, if it has one), then one per Store daemon, `<run folder>/daemon/<store>/daemon.log` with its `store` (records layout 5), ordered by Store; each with its `size`. It is read with [`sandbox log`](#sandboxlog) (`--store` for a daemon's), not with this call | the run folder |
| `root` | `type: "dir"`, `path` `/`: what the Sandbox's commands see as `/`. Only for a Sandbox with a root of its own (the `namespaces` backend: `linux-host`, docker, Lima, Apple Container) | the Sandbox's record: nothing of the root is opened for this answer, so a stopped Sandbox lists it too |

A host-process Sandbox (`macos-host`) has no `root` entry: its commands see
the owner's computer, and a path outside its home is `InvalidInput`.

**Output files.** A command's `stdout_file` or `stderr_file`
(`<run folder>/exec/...`, a path of its machine, not of the Sandbox's root)
is read from the run folder, as is its folder. The `log` root's path is
refused as a log there too.

**The root** (any other path outside the home, when the roots offer `/`) is read
through the root of the Sandbox's init process, on the machine that runs it
([`files/root_view.rs`](../../../../control/crates/layerfs-inspect/src/files/root_view.rs)):

| | In the root |
| --- | --- |
| Links | one on the way resolves inside the root (`/lib` of a merged-`/usr` image); the last name is never followed. Where the kernel's `fs.protected_symlinks` is on, a path right under a link a command made in a sticky shared folder (`/tmp`) is `InvalidInput` |
| `system` | `/proc`, `/sys`, `/dev`: listed with `not_read: "system"`, never `stat`ed or entered |
| Mounts | entered when the type is `ext4`, `xfs`, `btrfs`, `zfs`, `f2fs`, `overlay` or `tmpfs`; any other is `not_read: "mount"` with its `fs`. A Workspace mount is `not_read: "mount"` with `workspace`, and is never `stat`ed or entered |
| `restricted` | `/layerfs/daemon` and all of it (the daemon's directory, which commands see empty), `store.sqlite*`, locks and leases are never read. A path that a link leads to one of them is refused too |
| Hard links | read, but for a file in `/layerfs/home` that the command user does not own |

**A folder** answers `items` in tree order: names in byte order, and a
folder's own entries right after it, down `depth` levels; `next_cursor` is
the path of the last entry while more remain, and the same call with
`cursor` answers the entries after it, whatever was added or removed in
between. A page also ends at the read's 4 s deadline, holding what it had. An
entry is `{path, type, size, not_read}`: `type` is `file`, `dir`, `symlink`
or `other` (a FIFO, socket or device); `not_read` says why an entry is listed
and not read (`system`, `mount`, `unreadable`, `restricted`). The long entry
adds `role`, `depth` (1 for an entry of the folder asked for), `mode`
(octal text), `modified_at`, `target` (a symlink's target; never followed),
`fs` and `workspace`. A name that is not UTF-8 is not listed.

**A file** answers a window: `text` from `byte_offset`, with
`next_byte_offset` while more remains, or `binary: true` with its `size`
when the window holds a NUL byte. Bytes that are not UTF-8 are U+FFFD and
every control character but a line break and a tab is written as its escape
(`\r`, `\u{1b}`). A window that would end inside a character ends before it,
so windows read from each `next_byte_offset` join to the file's text. Only
the window is read.

| Refusal | When |
| --- | --- |
| `InvalidInput` | an option outside its range; a `cursor` with no `path`, or not an entry of the folder; a path that is not absolute or holds a `..`; for a Sandbox with no root of its own, a path outside its home; a link at the end, or, in the home, on the way; a `system`, `mount` or `restricted` entry or a path in one; a FIFO, socket or device; a file the system refuses to open; the log (read with `sandbox log`) |
| `NotFound` | nothing is at the path; no Sandbox of that name, or its machine holds no run folder for it |
| `Unavailable` | the Sandbox's machine is stopped, or its worker did not greet in 2 s or answer in 8 s; a path in the root of a Sandbox whose daemon is not running. Nothing starts a machine or a Sandbox |
| `Busy` | two inspection reads already run on that machine |
| `Unsupported` | a Linux kernel before 5.6 (no `openat2`), or before 5.8 for a path in the root; a path in the root read by a process that may not read the init's root |

A Sandbox whose daemon has ended keeps its home readable while its run
folder is there. Which reads open what is in
[inspection](../../control/sandboxes/inspect.md#files).

Run on macOS (`macos-host`) with a debug build:

```console
$ layerfs sandbox files tests
{"items":[{"path":"/tmp/demo/home/sandbox/tests/workspaces/agent","type":"dir","not_read":"mount"},{"path":"/tmp/demo/home/machine/macos-host/run/layerfs-8a7387b2-tests/tmp","type":"dir"},{"path":"/tmp/demo/home/machine/macos-host/run/layerfs-8a7387b2-tests/daemon.log","type":"file","size":38}]}
```

### sandbox.log

A Sandbox's daemon log: its last lines, or the lines before a cursor.

```text
CLI     layerfs sandbox log <sandbox> [--store S] [--limit 200] [--cursor C]
Node    await layerfs.sandbox.log(sandbox, { store, limit, cursor })
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `sandbox` | name | a Sandbox name |
| `store` option | name | which daemon's log: its Store; needed when the Sandbox runs daemons of several Stores |
| `limit` option | int | the most lines in one page, 1 to 1000; default `200` |
| `cursor` option | text | the `next_cursor` of the page before: the lines before it |

| Answer | Keys |
| --- | --- |
| short | `items`; when set: `next_cursor` |
| long | `items, next_cursor` |
| `items[]` short | `text`; when set: `continued` |
| `items[]` long | `text, continued` |
| call | pages by `limit` and `cursor`; writes no call-log line; MCP `admin` |

One page of the log of a Sandbox's daemon: `daemon.log` in that daemon's
folder `daemon/<store>/` of the run folder (records layout 5: one daemon
per Store, each with its own log). `--store` names the daemon; without it
a Sandbox with one daemon answers that daemon's log, one with several is
refused `InvalidInput` naming them (with a `fix` naming the first), and one
with none answers its environment's own `daemon.log` if any (an empty
page otherwise); a Store with no daemon folder there is `NoSuchSandbox`.
The backend makes the file when the daemon starts, never rotates and removes
with the folder when the Sandbox is removed. `items` are the last `limit`
lines (200 by default), oldest first, or with `cursor` the lines before it,
at most 64 KiB a call; `next_cursor` continues with older lines and is left
out at the start of the log. A line longer than one read is answered in
pieces, each but the last with `continued: true`. Control characters in
`text` are escaped (`\t`, `\r`, `\u{1b}`), bytes that are not UTF-8 are
U+FFFD.

The file is read where the run folder is: in the caller's process for a
Sandbox on the host machine, in the machine's worker for every other
([`files/log.rs`](../../../../control/crates/layerfs-inspect/src/files/log.rs)).
The daemon is not asked, so the log of a daemon that has ended stays
readable while its run folder is there. It takes no lock or lease and writes
nothing; refusals are `sandbox files`'s (`NotFound`, `Unavailable`, `Busy`),
`InvalidInput` for a stale or foreign cursor, and `Unsupported` for a
retired docker Sandbox record. It was `logs.sandbox`, removed with no alias
(its `--before` is `--cursor`).

```console
$ layerfs sandbox log tests --limit 2
{"items":[{"text":"LAYERFS_DAEMON_LISTEN 127.0.0.1:62804"}]}
```

### sandbox.tree

```text
layerfs sandbox tree <sandbox> [--full]
layerfs.sandbox.tree("sandbox")
```

List the Sandbox and its recorded children. `--full` descends every level.
See the [tree answer](../../control/doctor/README.md#tree-and-doctor) and the
[`sandbox.tree` call](../../../../api/crates/layerfs-api/src/families/sandbox/tree.rs).

### sandbox.doctor

```text
layerfs sandbox doctor <sandbox> [--full] [--progress]
layerfs.sandbox.doctor("sandbox")
```

Check the Sandbox and its daemons. A full walk includes their Workspaces.
The default checks one level of children. `--full` checks all descendants.

The [finding contract](../../control/doctor/findings.md) defines status, rollup, evidence and
remedies. `--detail` includes all checked nodes. In the CLI, `--fail-on`
sets which finding status exits 1.

Source: [`sandbox.doctor`](../../../../api/crates/layerfs-api/src/families/sandbox/doctor.rs).

## Family errors

`InvalidInput` (a bad name, a folder scope), `NotFound` (no Store, project
or Sandbox of that name;
[`family.rs`](../../../../control/crates/layerfs-sandbox/src/family.rs)),
`Busy` (an operation holds the Sandbox or its Store; dead `sandbox.remove` ops
settle into `last_op` on the next write, and unstarted/dead `sandbox.create`
refuses `Unavailable` naming `sandbox create` or `sandbox remove`),
`Unavailable` (the worker is not recorded or does not answer, a PostgreSQL
server is not reached;
[`send.rs`](../../../../control/crates/layerfs-sandbox/src/route/machine/send.rs)), each
with the `fix` that clears it where there is one. New work on a removed
platform is `Unsupported` before the home is touched
([`guard/platform_policy.rs`](../../../../api/crates/layerfs-api/src/dispatch/guard/platform_policy.rs)).
After `Unknown` from `create` or `remove`, a line goes to
`log/uncertain.jsonl` and `op` stays `uncertain: true` with no owner without
blocking reads as `Unresolved`: `sandbox.create` takes over `create`,
`sandbox.remove` and `workspace` writes settle dead `remove` into `last_op`, and
`mount`/`workspace` calls refuse incomplete creates `Unavailable` with a fix
naming `layerfs sandbox create <sandbox>` or `layerfs sandbox remove <sandbox>`.

## Related

- [workspace family](workspace.md), [machine family](machine.md).
- [Sandboxes](../../control/sandboxes/README.md) and [backends](../../control/sandboxes/backends.md).
- [Doctors](../../control/doctor/README.md).
- [Errors and events](../calls/errors-and-events.md).
