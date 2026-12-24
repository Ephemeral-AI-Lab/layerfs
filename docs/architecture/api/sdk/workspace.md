# workspace family

> **Status:** Current architecture guide for LayerFS 2.0.0; maintained with the source.

The `workspace` calls: list mounted Workspaces, mount a Branch as a writable tree in a running Sandbox, run and cancel commands in it, commit it, read its status and unmount it, within the [SDK](README.md).

| | |
| --- | --- |
| Source | [`crates/layerfs-api/src/families/workspace`](../../../../api/crates/layerfs-api/src/families/workspace) (one file per call), [`crates/layerfs-workspace/src`](../../../../control/crates/layerfs-workspace/src) (`calls.rs`, `answers.rs`, `exec.rs`, `list.rs`, `serve.rs`), [`layerfs-sandbox/src/exec`](../../../../control/crates/layerfs-sandbox/src/exec), [`daemon/refusal.rs`](../../../../control/crates/layerfs-sandbox/src/route/daemon/refusal.rs) |
| Runs by default | records in the caller's process; `mount`, `commit`, `unmount`, `status` reach the Sandbox's daemon (directly when its port is forwarded, else through the machine: this process or its worker); `exec` and `cancel` run in the Sandbox's runtime on its machine, never in the daemon. `list` reads Workspace records and asks no daemon |
| Design | [Sandboxes: daemon channel and exec](../../control/sandboxes/daemon-channel-and-exec.md), [Engine: daemon](../../engine/daemon/README.md), [Commit](../../engine/commit/README.md), [Workspace flow](../../flows/workspace.md), [Commit flow](../../flows/commit.md) |

## Calls

```text
 sandbox create (running Sandbox)      branch fork (a Branch, not main)
            \                              /
   mount <project> <branch> --sandbox S --> workspace = <S>:<name>
                (starts the project's Store daemon in S when none runs)
   mount <project> <branch> --host [--path P] --> workspace = host:<name>
                (host mode: no sandbox create; the daemon ends once idle)
                |
   +---> exec <workspace> <command>   (bash -c in the Sandbox runtime)
   |        |   cancel <workspace> [--exec E]  (from any process)
   |     status <workspace>           (changes, Branch moved?, state)
   +---- commit <workspace>           (one Commit; merges a moved head)
            v
         unmount <workspace>          (Dirty unless committed or --discard)

 list [--sandbox S]                   (the handles, from records)
```

| Call | Short answer | MCP |
| --- | --- | --- |
| [`workspace.list`](#workspacelist) | `{ items: [{ workspace, branch }] }` | `work` |
| [`workspace.mount`](#workspacemount) | `{ workspace, path }` | `admin` |
| [`workspace.exec`](#workspaceexec) | `{ exit_code, stdout, stderr }` (+ `output_held` when set) | `work` |
| [`workspace.cancel`](#workspacecancel) | `{ signal }`, `{ already_ended }` or `{ unknown }` | `work` |
| [`workspace.commit`](#workspacecommit) | `{ commit }` | `work` |
| [`workspace.unmount`](#workspaceunmount) | `{ ok }` | `admin` |
| [`workspace.status`](#workspacestatus) | `{ changes }` | `work` |

A Workspace is named by its handle `<sandbox>:<name>`, the `workspace`
`mount` answers; every other `workspace` call takes it. The path form of the
handle (`<sandbox>:/path`) is refused `InvalidInput`
([`names.rs`](../../../../control/crates/layerfs-home/src/names.rs)). A
record with no name is named by its id, 64 lowercase hex digits
(`<sandbox>:<id>`; no name is that long), which `workspace list` shows and
`workspace unmount` takes. A
Sandbox holds at most 16 Workspaces
([`serve.rs`](../../../../control/crates/layerfs-sandbox/src/lifecycle/serve.rs)).
Under a folder scope, `mount` takes only `main`, mounted as the Branch
`<namespace>.main`; `exec` starts the command in the scope's folder (a
prefix, not confinement); and the Sandbox must belong to the scope's project
([`guard/scope.rs`](../../../../api/crates/layerfs-api/src/dispatch/guard/scope.rs)).

On `lima`, `mount`, `commit`, `unmount` and `status` go from the caller
straight to the Sandbox's daemon; `exec` and `cancel` go through the
machine's worker. On `docker` every call goes through its worker. A call
routed to a machine that is not ready is refused `Unavailable` with
`fix: layerfs machine start <machine>` (a worker of another build too:
that start replaces it and keeps its Sandboxes); no other call starts a
machine.

### workspace.list

Every mounted Workspace, or one Sandbox's.

```text
CLI     layerfs workspace list [--sandbox S] [--project P] [--by callers] [--limit 100] [--cursor C]
Node    await layerfs.workspace.list({ sandbox, project, by, limit, cursor })
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `sandbox` option | name | list only this Sandbox's Workspaces |
| `project` option | project | list only this project's Workspaces |
| `by` option | text | list only Workspaces mounted by these callers: a whole caller, a prefix ending in `_` that also matches the bare name, or a comma list |
| `limit` option | int | the most rows in one page, 1 to 1000; default `100` |
| `cursor` option | text | the `next_cursor` of the page before; it carries the filters |

| Answer | Keys |
| --- | --- |
| short | `items`; when set: `next_cursor`, `not_listed` |
| long | `items, next_cursor, not_listed` |
| `items[]` short | `workspace`, `branch`; when set: `caller`, `running` |
| `items[]` long | `workspace, branch, sandbox, project, path, mounted_at, caller, running, commands, id` |
| `not_listed[]` short | `sandbox`, `message`; when set: `blocked_by`, `reason` |
| `not_listed[]` long | `sandbox, blocked_by, reason, message` |
| call | pages by `limit` and `cursor`; writes one call-log line; MCP `work` |

The handle of every mounted Workspace, to find one again. For a Sandbox on
the host machine or one reached directly, the list reads the home's
Workspace records; for every other ready machine it asks that machine's
worker once for the records it keeps ([`src/list.rs`](../../../../control/crates/layerfs-workspace/src/list.rs)).

The long form adds the Workspace instance `id`, the one `workspace mount`
and `sandbox get` answer. Mounting again under the same name gives a new
`id`; a row from a worker of an earlier build, which sends none, shows
`id: null`. A page ends early, with a cursor, once its rows pass 64 KiB as
the long form counts them, `id` included, whichever form the call answers
in.

A Sandbox whose machine, or which itself, is not ready is named in
`not_listed` with `blocked_by`; one whose worker did not answer with
`reason` (`timeout`, `busy`, `lost`, or `refused` with its refusal in
`message`). With `--project` or `--by`, a Sandbox that is not ready is
named only when it may hold a Workspace they select: one whose records the
home keeps (on the host machine, or reached directly) and none of which
match is left out, so another caller's lost Sandbox does not appear; one
whose records a worker keeps is still named, as its records were not read.
`workspace list` with no filter and `sandbox list` name every one. Rows carry no state: `workspace status` and `sandbox get` ask
the daemon. A record with no name (mounted before every Workspace had one)
is listed as `<sandbox>:<id>`, its record's id, the handle `workspace
unmount` takes for it (by its path when a worker of an earlier build sends
no id), and ordered by its path. Rows are ordered by Sandbox, then name;
the cursor carries `--sandbox`, `--project` and `--by`. `caller` is the mount record's caller; `running` is the running commands' exec ids, and `commands` uses the `sandbox get` command row form. When the Sandbox's exec records cannot be read, `running` and `commands` are null (unknown), as in `sandbox get`, never an empty list.

The caller passes the cursor and page budget to each record owner. Each
returns its ordered prefix and whether it found another row. The caller
merges those prefixes, since Sandbox names on different machines can
interleave. A failure is reported on the page that reaches its Sandbox,
including when the Sandbox that supplied the cursor becomes unavailable.

The owner seeks the name (the path for a legacy unnamed Workspace) in
a private, rebuildable ordered index beside the Sandbox's `workspace/`
folder. The ID-named mount records remain authoritative. Atomic record
replacement and removal change the directory's identity or timestamps.
On Linux and macOS the disposable index is an offset table followed by
ordered filename/name pairs. A page binary-searches this file. Its builder
sorts up to 256 keys and 32 KiB of name/filename bytes in memory, spilling
larger inventories to a private temporary SQLite sorter with a 256 KiB
pager cache target. A rename publishes the complete file; a seal names the
source directory and the exact index file. Only a matching index written
on a strictly later filesystem tick is reused. Mounts and unmounts continue
while a stable inventory is indexed; an ambiguous start tick requires the
Sandbox lock to build that index. A read-only or busy home can answer from
the records, keeping only enough keys for the remaining page and lookahead.
The same scan serves platforms without these directory identity and time
facts. A matching index needs payload reads only for the page and lookahead.

```console
$ layerfs workspace list
{"items":[{"workspace":"tests:agent","branch":"agent","caller":"claude_code_agent"}]}
```

### workspace.mount

Mount a project's Branch in a Sandbox, or on this host.

```text
CLI     layerfs workspace mount <project> <branch> (--sandbox S | --host [--path P] [--allow-other]) [--name N] [--writeback] [--force]
Node    await layerfs.workspace.mount(project, branch, { sandbox, host, path, name, writeback, allow_other, force })
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `project` | project | `<store>/<project>` |
| `branch` | name | a Branch other than `main` |
| `sandbox` option | name | the Sandbox it mounts in; exactly one of `sandbox` and `host` |
| `host` option | bool | mount on this host, in the built-in host environment (host mode, below) |
| `path` option | text | with `host` only: an existing empty directory the caller owns, where it mounts; the call log keeps only its length |
| `name` option | name | the Workspace's name within its Sandbox (1 to 63 lowercase letters, digits, `_`, `.` or `-`, starting and ending with a letter or digit); default: the Branch's name made valid: lowercased, each character outside the Workspace name alphabet (lowercase letters, digits, `_`, `.`, `-`) replaced by `-` |
| `writeback` option | bool | mount with the kernel's writeback cache; default off (below) |
| `allow_other` option | bool | with `host` on Linux only: mount with FUSE `allow_other`, so other identities (WSL's `\\wsl.localhost` server among them) enter it under the files' permissions; default off (below) |
| `force` option | bool | end the Store's daemon in that Sandbox, closing its Workspaces, when it is busy or, with `host`, runs another build and serves Workspaces (below), or was started with another address or login of its PostgreSQL Store; default off |

| Answer | Keys |
| --- | --- |
| short | `workspace`, `path` |
| long | `workspace, path, outcome, branch, commit, base_layer, root, id, namespace` |
| call | writes one call-log line; MCP `admin` |

Mounts a Branch as a new Workspace, a complete writable view of its head,
and answers its handle and the directory the daemon mounted it at: its
name's folder (#846), `/layerfs/workspaces/<name>` inside a Sandbox with a
root of its own (the `namespaces` backend: `linux-host`, docker, Lima, Apple
Container), and `<home>/sandbox/<sandbox>/workspaces/<name>` on macOS
`macos-host`, beside the Sandbox's records. A name mounted again lands on
the same path, so absolute paths a build recorded there stay valid. Without `--name` the name is the Branch's made valid: lowercased,
each character outside `a-z 0-9 _ . -` replaced by `-`, cut to 63 and
`_ . -` trimmed from the ends (`Feature/Login` mounts as `feature-login`).
The long form adds `outcome` (`mounted`), `branch`, `commit` (the Commit it
stands on; on a fresh fork, the publication it was forked at), `base_layer`,
`root`, `id` (the 64-hex Workspace id) and `namespace`.

**Records layout 4.** A Sandbox is bound to no project: the mount names
it. When the Sandbox runs no daemon of the project's Store, the mount starts
one there first ([`route/place.rs`](../../../../control/crates/layerfs-sandbox/src/route/place.rs)):
under the home lock it records the daemon's entry `starting` (so the Store
is in use from then on), starts the daemon with the Sandbox's K (its
`--workspaces`, else its machine's, else 16), and records it `started` once
the daemon answers. A recorded daemon is looked at once by the rule of
[daemon liveness](../../control/sandboxes/README.md) (one-root §3.4a). A gone one is closed first, with its Workspaces,
whatever their overlays hold (nothing refuses because an overlay holds
changes: Workspaces are ephemeral): its recorded process is ended if that
exact process still runs, its Workspace records and folder go (every
overlay in it), and on macOS the mount points its Workspace records name
are forced off and removed before the replacement starts (they share one
mount home there). A busy one (no answer in time, or a connection closed
before a Hello answered) is never closed for that: the mount is refused
`Busy`, naming the daemon and its Workspaces (`detail.next.workspaces`),
with the same mount as its `fix` and `--force` named as what ends the
daemon and closes them. One daemon serves every project
of its Store mounted in the Sandbox; Workspaces of another Store start
another daemon. The Workspace's record keeps its project and Store.

**Host mode** (`--host`, H-2). The Workspace mounts straight on this host,
with no `sandbox create`, in the built-in environment `host`: handles
`host:<name>`, its record `sandbox/host/` made by the first host mount
([`lifecycle::ensure_host`](../../../../control/crates/layerfs-sandbox/src/lifecycle/create.rs))
and never removed (`sandbox remove host` is refused `InvalidInput`;
`sandbox create host` too). Its daemons are this user's processes (the
`process` backend), commands running as the caller: loopback NFS on macOS;
on Linux FUSE as this user through the setuid `fusermount3` (the daemon's
`fuse-user` route; `--writeback` allowed), the daemon in a session of its
own (`--new-session`) with the namespaces daemon's allocator limits
(`GLIBC_TUNABLES`) on its process alone, and a dead daemon's mounts taken
off with `fusermount3 -uz`. A host mount always runs in the caller's process
(`Executor::Local`) on this host's machine, whose `--workspaces` (`machine
update <host machine> --workspaces K`) sets the daemons' K. It mounts at
`<home>/sandbox/host/workspaces/<name>`, or at `--path P`, which must be an
existing empty directory the caller owns: checked (and resolved to its real
path) before any effect and sent as `Request::AttachWith`'s `target`; the
daemon neither makes nor removes it, and the Workspace's record keeps the
path. A host daemon is started with `DaemonSetup::idle_exit` (60 s, the
guard `sandbox/host/serve.lock` held only during placement startup/reclaim
and the short metadata turns of a mount): with
no bound Workspace for that long it ends itself, writing
`LAYERFS_DAEMON_IDLE_EXIT` to its log. Like any daemon, a gone host daemon
(it ended itself idle, crashed or was killed) holds neither its Store nor its machine, whatever Workspace
records it left, so Store calls see its Store free and close it with its
Workspaces once it is
([`record/built_ins.rs`](../../../../control/crates/layerfs-sandbox/src/record/built_ins.rs)
`forget_gone`), and the next host mount from its Store closes it the same
way and starts another.

**`--allow-other`** (#1207; opt-in, default off, host mode on Linux only).
A default host mount admits only processes of the caller's own uid (the
FUSE rule for a mount without `allow_other`), so nothing else enters it,
root included. On WSL2 that shuts out every Windows program: they reach WSL
files through `\\wsl.localhost\<distribution>\…`, served by WSL's plan9
server, which runs as root and only switches its filesystem uid to the
distribution's default user per request. `--allow-other` adds `allow_other`
to the `fusermount3` options (`default_permissions` stays), so any process
enters and the kernel checks each access against the files' owner, group
and mode with the caller's filesystem identity: the plan9 server, acting as
the default user, then reads and writes as that user would. Who else
enters: root always, and every other local user wherever the files' modes
allow; most project files are `644`, so the protection is a parent folder
they cannot enter (`chmod 700` on it: `mkdir -p -m 700` leaves an existing
folder as it was). `fusermount3` grants `allow_other` to an ordinary user
only when `/etc/fuse.conf` holds the line `user_allow_other`, read as
`fusermount3` reads it (a line ending in its newline and under 256 bytes;
`layerfs_os::share`): the daemon reads it before any kernel effect and otherwise refuses the attach
`Unsupported` (detail `phase: attach:allow-other`, the bind released as for
writeback), naming the line and the commands that add it (`layerfs_os::share::ADD_USER_ALLOW_OTHER`, #1227: end the last line with a newline, then append the line only when missing, so a file ending without a newline is not joined into one line); LayerFS never edits that file.
`machine doctor` notes the missing line on WSL (`machine.allow_other`, a
notice). It is refused `InvalidInput` without `--host` and `Unsupported`
on macOS, each before any effect; a daemon that does not serve the
`fuse-user` route refuses it `Unsupported` too. The worker frame carries
`allow_other` only when true, and the daemon client then sends
`Request::AttachWith { allow_other: true }` (record kind 24, or 25 with a
target); a default mount sends exactly what it sent before. A daemon of an
earlier build cannot read kinds 24 and 25: it closes the connection and
mounts nothing. This CLI never sends them to one: a host mount uses a daemon
of this build (below), and a Sandbox mount refuses `--allow-other` first.
Nothing records it: the mount's options (`/proc/self/mountinfo`) show it.

**This CLI's build** (one-root §3.4). A daemon's Hello names its build:
its commit stamp (`<40hex>:clean`, `:dirty`, or `unknown`, for words only)
and the sha256 of the executable it runs, read once at its start. A host
mount compares it with the sha256 of the daemon this call starts, the
executable beside this CLI or in `LAYERFS_BUILD` (`deploy.daemon`), read
once per process: the same bytes are this build wherever they sit (a
byte-identical copy of a build folder is this build; one byte changed is
another); a daemon that names no build (an earlier one) or whose answer
this build cannot read is another build.

- a daemon of this build is used;
- one of another build that serves Workspaces refuses the mount `Busy`,
  naming them (`host:<name>`, `host:<id>` for a record with no name) in the
  message and the next field `workspaces`, with no `fix`: unmount them, or
  mount with `--force`, which ends that daemon and closes them;
- one of another build that serves none is ended, and this build's starts;
- a gone one is closed with its Workspaces, and this build's starts; a busy
  one refuses the mount `Busy`, as above.

A Sandbox's daemons are not compared (they come from its machine's
bundle); there `--force` ends only a busy daemon, or one started with another
address or login of its PostgreSQL Store ([a changed
login](../../control/stores-and-projects/sqlite-and-postgresql.md#a-running-daemon-and-a-changed-address-or-login)).
Leftovers of earlier layouts (folders in the run root, Sandbox folders with
no record, Sandbox or Workspace records this build cannot read) are
skipped: never refused for, never deleted.

The caller reads no Store: it sends the project and Branch names and the
daemon finds the Branch as it binds. During daemon bind and kernel mount no
`serve.lock` turn is held; a short placeholder `workspace/<id>.mounting`
reserves the name and slot until the finalized `workspace/<id>.json` replaces
it under the short end-of-mount turn. Before writing `workspace/<id>.json`,
that turn verifies the recorded daemon instance for the Store still matches
the daemon placed for the mount; if a concurrent reclaim or replacement
removed or changed it, no orphan record is written, the bound Workspace is
released best-effort on the superseded daemon, the placeholder is dropped,
and the mount refuses `Unavailable` (`daemon: true`, `placed: true`). Once a
valid `workspace/<id>.json` (or
its post-mount `workspace/<id>.unmount`) exists, that record is authoritative
and any leftover `workspace/<id>.mounting` is removed without touching the
daemon; a corrupted or unreadable final record fails closed without unmounting
or dropping the placeholder. Before finalization, a dead owner's placeholder
that passed admission is claimed under a short guard and its Workspace id is
located and released in its Store's daemon outside the guard, removing the
placeholder only on positive proof that no daemon entry remains (a confirmed
absent daemon, a correlated `Missing` refusal, or a completed discard unmount)
and restoring the dead-owner placeholder on any unknown exchange or refusal so
the Workspace id is never lost; a dead placeholder that never passed admission
has no daemon entry and is removed outright
([`machine/mount.rs`](../../../../control/crates/layerfs-workspace/src/machine/mount.rs),
[`machine/serve.rs`](../../../../control/crates/layerfs-workspace/src/machine/serve.rs)).
After an uncertain mount, `workspace list` or `sandbox get` shows what is
mounted.

`--writeback` (opt-in, default off) mounts the Workspace with the kernel's
FUSE writeback cache: a `write()` returns once the kernel's page cache holds
it, and the kernel writes it out to the Workspace later. `close`, `fsync`,
a Commit, `workspace status` and a normal unmount write it out first; a
discard unmount drops what is not yet written out. A write the Workspace
refused at write-out is reported at the writer's `close` or `fsync` and
refuses the next Commit `Failed`. When a Commit, status or normal unmount
meets a failed write-out while writing out, it fails closed: nothing is
published or unmounted, and once the failing write-outs are over the next
Commit proceeds (a file still being written out when one Commit refused can
refuse one more; [FUSE](../../engine/kernel-routes/fuse.md#writeback-mounts)).
While such a failure has not refused a Commit, a normal unmount refuses
`Failed` and leaves the Workspace mounted: `workspace commit` reports it
once and publishes nothing, after which the unmount can follow.
`unmount --discard` and `--force` do not write out and still end the
Workspace. A merged Commit that changes a file the
kernel still references is refused `Busy`. The worker frame carries
`writeback` only when true; the daemon client then sends
`Request::AttachWith { token, writeback: true }` instead of
`Request::Attach`. Later calls read `writeback` from the daemon's Ready or
Status receipt (`selected` bit `1 << 16`); the Workspace's record does not
store it. The daemon refuses it `Unsupported` where it serves Workspaces
over NFS (macOS `macos-host`) or the kernel does not offer the capability,
with no fallback, and releases the bind first; a bind it cannot release
(the Workspace has changes) is `released: false`, and the refusal then names
the Workspace (`next.workspace`) and a `fix` that ends it with a forced
`sandbox remove` (none in the host environment, which `sandbox remove` never
removes), since no Workspace handle names an unmounted, unrecorded
Workspace.

**A refused attach.** The daemon's definite refusal of the attach (any
control code but `Unknown`: the kernel mount failed, as when `fusermount3`
cannot determine the caller's username; the name's mount point is still
there; its mount lane is full) leaves the Workspace the call just bound
never mounted: no kernel mount exists, nothing was written to it and no
`workspace/<id>.json` records it. The call sends one discarding `Unmount`
for it on the same connection, which releases the bind and its overlay, and
answers `Failed` with the daemon's own message and `detail.phase`
([`machine/mount_failure.rs`](../../../../control/crates/layerfs-workspace/src/machine/mount_failure.rs)):
a control code is not a call's, so the daemon's `Busy` for a mount point in
use stays `Failed`. An unmount refused `Missing` at its admission found
nothing bound (the daemon holds no such Workspace) and answers the same.
When that unmount is refused otherwise or fails, it is not sent
again: the Workspace stays bound, and the refusal says so, names it
(`next.workspace`), reports the release failure (preserving `attempted:
true` if the unmount's outcome was not settled) and says how the binding
ends: `layerfs sandbox remove <sandbox> --force` (also as `fix`) in a
Sandbox; in the host environment, which is never removed, only its daemon's
exit (it does not end itself while it holds a binding). When the attach's
outcome is not known (an `Unknown` refusal, a lost reply, custody the
daemon kept), no unmount is sent: the Workspace stays bound, and the
refusal says so and names it (`next.workspace`).

| Refusal | When | Next |
| --- | --- | --- |
| `Exists` | a Workspace of that name is mounted in the Sandbox | `fix` names `--name` |
| `InvalidInput` | the Branch is `main`, or its default name is empty or reserved; both or neither of `--sandbox` and `--host`; `--path` or `--allow-other` without `--host`, or a `--path` that is not an existing empty directory the caller owns (each before any effect) | `fix`: `layerfs branch fork <project> <name> main` for `main` |
| `Capacity` | the Store's daemon in the Sandbox already holds K Workspaces (16 unless `--workspaces` or the machine's setting says otherwise) | a host mount's `fix` raises the host machine's `--workspaces` |
| `Failed` | the daemon refused the attach and the new Workspace, never mounted, was released by one discarding `Unmount` (above), in the daemon's own words: as when the name's mount point is still there (a forced unmount's leftover; refused before any kernel effect, [`kernel.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/kernel.rs)); or the Workspace stays bound instead, when that release was refused or failed or the attach's outcome is not known, which the message says | for a mount point still there, mount under another `--name` (a daemon start clears leftover empty points); when a Workspace stays bound, `next.workspace` names it, and a refused or failed release adds `fix: layerfs sandbox remove <sandbox> --force` in a Sandbox |
| `Unsupported` | `--host` on Windows or as root, and `--host --writeback` or `--allow-other` on macOS (NFS), each before any effect; `--allow-other` when `/etc/fuse.conf` lacks `user_allow_other` (the daemon's refusal at `attach:allow-other`, before any kernel effect: add the line, then mount again); `--writeback` on a Sandbox that serves its Workspaces over NFS (refused by the caller from the Sandbox's record, before any daemon starts or anything is bound, [`route/send.rs`](../../../../control/crates/layerfs-workspace/src/route/send.rs)), or where the kernel does not offer the writeback cache (the daemon's refusal); a Sandbox of an earlier build (layout 3) | mount without `--writeback`; remove and create an earlier build's Sandbox |
| `NotFound` | no such Sandbox, project or Branch (the daemon's lookup, [`bind/run.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/bind/run.rs)) | |
| `Busy` | `--host`, and this host's daemon of the Store runs another build than the daemon beside this CLI and serves Workspaces; nothing is ended ([`route/place.rs`](../../../../control/crates/layerfs-sandbox/src/route/place.rs) `busy`) | next `workspaces` names them; no `fix`: unmount them, or mount with `--force` to close them |
| `Busy` | the Store's daemon in that Sandbox is busy ([daemon liveness](../../control/sandboxes/README.md): no answer in time, or its connection closed before a Hello answered); nothing is ended ([`route/place.rs`](../../../../control/crates/layerfs-sandbox/src/route/place.rs) `no_answer`, `detail.unanswered`) | next `workspaces` names the Workspaces it serves; `fix`: the same mount again; the message names `--force`, which ends it and closes them |
| `Unavailable` | the PostgreSQL Store's daemon in that Sandbox was started with another address or login than this mount's, and holds Workspaces; nothing is ended ([`route/place.rs`](../../../../control/crates/layerfs-sandbox/src/route/place.rs) `other_login`, `detail.other_login`) | next `workspaces` names them; `fix`: `layerfs workspace list --sandbox <sandbox>`; the message names `--force`, which ends it with them |
| `Unavailable` | that daemon was to be replaced (it holds none, or `--force`), but the side that runs the Sandbox cannot reach the server this mount names; nothing is ended ([`route/place.rs`](../../../../control/crates/layerfs-sandbox/src/route/place.rs) `reaches`) | the message names the host; correct it with `layerfs store connect` |
| `Unavailable` | the Store's daemon could make no session to its PostgreSQL server; nothing was mounted ([`mount_failure.rs`](../../../../control/crates/layerfs-workspace/src/machine/mount_failure.rs)) | `fix`: `layerfs store get <store> --with live` |

Run on macOS (`macos-host`) with a debug build (before records layout 4,
which adds the project positional and `--sandbox`):

```console
$ layerfs workspace mount tests main
{"error":"InvalidInput","message":"main is the project's published line, not a Branch, and is not mounted: fork a Branch from it and mount that","fix":"layerfs branch fork shop/api <name> main"}
$ layerfs workspace mount tests agent
{"workspace":"tests:agent","path":"/tmp/demo/home/sandbox/tests/workspaces/agent"}
```

### workspace.exec

Run one bash command in a Workspace.

```text
CLI     layerfs workspace exec <workspace> <command> [--cwd D] [--env K=V]... [--stdin] [--progress]
Node    await layerfs.workspace.exec(workspace, command, { cwd, env, stdin, on_progress })
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `workspace` | text | the handle `<sandbox>:<name>` that `workspace mount` answers |
| `command` | text | one bash command line |
| `cwd` option | text | the folder the command starts in, as a path from the Workspace's root; default: the root |
| `env` option | json | one environment variable for the command, `K=V`; repeat the option for more (Node: one object of names to text) |
| `stdin` option | content | the command's stdin: in the shell, this process's stdin read whole; in Node, text or bytes |
| `on_progress` option | function |  |

| Answer | Keys |
| --- | --- |
| short | `exit_code`, `stdout`, `stderr` (empty streams are `""`). When set: `stdout_file`, `stderr_file`, `cancelled`, `output_held` |
| long | `exit_code, stdout, stderr, stdout_file, stderr_file, cancelled, output_held, exec, stop, stdout_bytes, stderr_bytes, duration_ms` |
| call | sends progress; writes one call-log line; MCP `work` |

Runs one `bash -c` command in the Workspace's directory, as the Sandbox's
command identity with `HOME` the Sandbox's one scratch folder
(`/layerfs/home` in a `namespaces` Sandbox, the run folder's `tmp/` on
`macos-host`), and answers when the command's root process exits; it does
not commit ([`exec/run.rs`](../../../../control/crates/layerfs-workspace/src/exec/run.rs)).
A non-zero exit is not an error. After the root exits, remaining stdout and
stderr are drained for up to 200 ms (`POST_EXIT_DRAIN`); if a background
descendant still holds either open when that limit ends, the pipes are closed,
the answer sets `output_held: true`, and output written after the limit is not
returned. Background descendants are not signalled when `workspace.exec`
answers: they keep running in the Sandbox and can be ended with
`workspace.cancel`, `workspace.unmount --force` or `sandbox.remove` (on
`macos-host`, a descendant that calls `setsid` escapes the command's process
group). Because the stdout and stderr pipes close when `output_held` triggers,
an unredirected background command that writes to either stream later receives
`SIGPIPE`/`EPIPE`; redirect background output to a file (for example
`> app.log 2>&1 &`) when the child keeps writing. The long form adds `stdout_file`,
`stderr_file`, `cancelled`, `output_held`, `exec`, `stop` (`cgroup` on Linux
kernels, `group` on `macos-host`), `stdout_bytes`, `stderr_bytes` and
`duration_ms`. A stream of at most 1 MiB is answered whole; a longer one
answers its last 1 MiB and names the file that holds all of it,
`<run folder>/exec/<workspace id>/<exec id>.stdout` (a path of the Sandbox's
machine, not of a `namespaces` Sandbox's root), which `sandbox files`
reads and `unmount` deletes. No total is capped.

LayerFS makes every exec id (`exec-` and 16 hex digits); `--progress` sends
`{"phase":"start","done":0,"total":1,"exec":"exec-…"}` before the command
starts: the id `workspace cancel --exec` takes. While the command runs, its
record `sandbox/<name>/workspace/<id>/exec/<exec id>.json` lets any process
cancel it, makes `unmount` and `sandbox remove` refuse `Busy` unless
`--force`, and is what `sandbox get` lists under the Workspace's `running`,
with the call's log tag and the command's program; a non-detached record whose
owner process is gone is ended and removed by the next call that finds it, while
a `detached` record stays active while its descendants run (or on a
`machine:<name>` route until `workspace.cancel`, `unmount --force` or
`sandbox.remove` settles it on the worker)
([`record/exec.rs`](../../../../control/crates/layerfs-sandbox/src/record/exec.rs)).
There is no timeout, no implicit Commit and no automatic unmount.

`--cwd` is a folder of the Workspace as a path from its root; `--env K=V`
repeats (Node passes one object of names to text). In a Linux (namespaces)
Sandbox the command starts from its image's configured environment
(`Config.Env`, as `docker run` gives it), with `HOME` the Sandbox's
`/layerfs/home` and `/layerfs/tools/bin` at the end of `PATH`; `--env`
replaces any of them
([Backends](../../control/sandboxes/backends.md#backendnamespaces-linux-namespaces-and-the-helper)).
`--stdin` gives
the command this process's stdin, read whole before it starts (Node:
text or bytes) and fed until EOF or the root process's exit (so stdin over
64 KiB never blocks the answer on a lingering descendant); without it the command reads `/dev/null`.
The output is in the answer only; no output events are sent (#1274). The
shell exits with the command's own code (0 when it has none, 1 for a code
outside 0 to 255); its text form writes the command's stdout and stderr,
`--json` prints the result JSON on stdout; a refusal exits 125 with nothing
on stdout.

| Refusal | When | Next |
| --- | --- | --- |
| `Unknown` | the reply was lost: the command may have started and may still run; it is never run again | `exec` names it; `fix`: `layerfs workspace cancel <workspace> --exec <exec>` |
| `Failed` | the runtime could not run the command, or spooling failed | |

Run on macOS (`macos-host`) with a debug build:

```console
$ layerfs workspace exec tests:agent 'echo hello > out.txt && uname -s'
{"exit_code":0,"stdout":"Darwin\n","stderr":""}
$ layerfs workspace exec tests:agent 'exit 3'
{"exit_code":3,"stdout":"","stderr":""}
```

The second exits 3.

### workspace.cancel

End the commands running in a Workspace, or one of them.

```text
CLI     layerfs workspace cancel <workspace> [--exec E]
Node    await layerfs.workspace.cancel(workspace, { exec })
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `workspace` | text | the handle `<sandbox>:<name>` that `workspace mount` answers |
| `exec` option | text | end only this command: the exec id from its progress event, `sandbox get` or the long form; default: every running command |

| Answer | Keys |
| --- | --- |
| short | each when set: `signal`, `already_ended`, `unknown` |
| long | `signal, already_ended, unknown, outcome, commands` |
| `commands[]` short | `{}` |
| `commands[]` long | `exec, outcome, signal` |
| call | writes one call-log line; MCP `work` |

Ends every command running in the Workspace, or the one `--exec` names:
SIGTERM to everything it started, then SIGKILL after 5 s
([`exec/settle.rs`](../../../../control/crates/layerfs-sandbox/src/exec/settle.rs)).
Three short forms, all exit 0: `{"signal":"SIGTERM"}` (a command was
signalled and has ended; `signal` is the last one sent),
`{"already_ended":true}` (nothing was running: the named command had
finished, or has no record) and `{"unknown":true}` (the machine's worker was
not reached or did not answer, so nothing is known to have changed; cancel
again once it answers). With several commands `signal` and `unknown` can
stand together; the long form's `outcome` is the worst of
`commands[].outcome` (`unknown`, `cancelled`, `already_ended`) and
`commands` is `[{exec, outcome, signal}]`. A cancelled command's `exec`
answers `cancelled: true` and exit code 128 plus the signal.

On `namespaces` each command runs in its own cgroup
`<sandbox cgroup>/ws-<workspace id>/exec-<exec id>`, so children that left
its process group end too; on `macos-host` it is the command's process
group, which a child calling `setsid` escapes. With no record, a pending
mark is kept for 30 s and cancels a command registered with that id in that
time ([`exec/pending.rs`](../../../../control/crates/layerfs-sandbox/src/exec/pending.rs)).
It was `workspace.exec_cancel`, removed with no alias; its grace is fixed at
5 s.

```console
$ layerfs workspace cancel tests:agent
{"already_ended":true}
```

### workspace.commit

Commit a Workspace's changes to its Branch.

```text
CLI     layerfs workspace commit <workspace> [-m msg] [--expected C] [--force]
Node    await layerfs.workspace.commit(workspace, { message, expected, force })
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `workspace` | text | the handle `<sandbox>:<name>` that `workspace mount` answers |
| `message` option | text | the Commit message; `-m` in the shell |
| `expected` option | name | refuse `Conflict` unless the Branch's head is this Commit |
| `force` option | bool | commit over a head that moved since the mount instead of merging with it |

| Answer | Keys |
| --- | --- |
| short | `commit`; when set: `unchanged`, `merged`, `overwritten`, `overwritten_count` |
| long | `commit, unchanged, merged, overwritten, overwritten_count, outcome, branch, parent, root, message, created_at, merged_from, displaced, timings` |
| `overwritten[]` short | each a `path` |
| call | writes one call-log line; MCP `work` |

Commits everything changed in the Workspace since its base, whichever
process changed it, as one Commit on its Branch; `commit` is the Branch's
new head. The daemon captures the Workspace's published frontier (not
filtered by exec), saves, merges a moved head and publishes; only the
publish step holds the Store's lane, and later writes stay in the Workspace
([`daemon/refusal.rs`](../../../../control/crates/layerfs-sandbox/src/route/daemon/refusal.rs)).
The Workspace stays mounted.

When the Branch moved since the mount the changes are merged first
(`merged: true`; `overwritten` lists the paths a newer-write-wins rule
decided, the first 20, then `overwritten_count`); `--force` commits over the
moved head instead, and the long form's `displaced` is the head it
replaced. A file whose content that merge changed in this Workspace gets the
time of the merge, in the mount and in the Commit, so a build tool that
compares times builds it again; every other file keeps its time. Do not
commit a Workspace while it is building: a build that runs during the Commit
can still read the old source and look newer than the new one
([merge times](../../core/compare-and-merge/merge.md#workspace-commit-merge-times)).
Those times are a change: a Workspace with no edit of its own that takes in
changed files makes one Commit of them, and none when it already shows the
head's content. `--unchanged-since` counts them too.
Nothing to commit answers the head with `unchanged: true`.
A change to a modification time alone (`touch`, `utimes`, or a tool that rewrites a file with the same bytes) is a change: the Commit saves the new time, so a fresh mount shows what the mount showed and build tools that compare times see no change after a remount (layerfs-project#387; until then such a change was dropped, STORAGE_BATCH_SPEC §4.8, layerfs-project#280). A Workspace whose only changes are times therefore commits them, folders included; `commit diff` lists each such path as `mtime`, not `modified`, and a file a tool saved through a rename (a new inode with the same bytes) as `identity` (#1233). `branch publish` and `branch merge` give a file with unchanged bytes and a folder with an unchanged listing the destination's time, so those times stay on the Branch ([Branch merge timestamps](../../core/compare-and-merge/merge.md#branch-merge-timestamps)). The
long form adds `outcome`, `branch`, `parent` (the Commit before it, or for a
Branch's first Commit the publication it was forked at; null when
unchanged), `root`, `message`, `created_at` and `merged_from`. `--expected
C` refuses `Conflict` unless the Branch's head is `C`, an id or a prefix of
8 or more characters resolved as `commit get` resolves it. It is checked
before the Commit and again inside the publication's own transaction: a head
that moves after the first check is refused the same way, with nothing
committed, and is never merged with. `--force --expected C` replaces only
`C`.

The long form's `timings` says where the Commit's time went
(layerfs-project#343), in whole microseconds, measured by the daemon that
made it:

| Key | Holds |
| --- | --- |
| `total_us` | the daemon's Commit, without the call's way there and back |
| `phases` | its steps one after another, each `<step>_us`, such as `capture_us`, `construct_us` and `publish_us`; only the steps that ran, in order. A last `wait_<what>_us` is time waited outside them. `drain_us`, writing back what a `--writeback` mount holds, is the first |
| `producer` | the thread that reads and chunks changed files: `read_us`, `chunk_us` (chunking, hashing and handing over files built whole; an existing file changed in place is not counted), `queue_wait_us` (the hand-off queue was full) and `answer_wait_us` (waiting for a read the Save thread answers) |
| `save` | the Save thread: `producer_wait_us` (nothing to save yet), `accept_us`, and inside it and the Save's end `locate_us` (Store lookups), `compress_us` with its part `compress_wait_us` (waiting for an encode worker), `delta_us`, `pack_us` (building groups), `flush_us` (sealing the packs that held-back objects wait for), `publish_us` (sending packs to the Store; where a publication peer sends the last ones, the wait for them is only in the phase that ran it, such as `finish_us`) and `close_us` (sealing the last packs) |
| `background` | other threads, summed over them: `compress_us` (encode workers), `publish_us` and `publications` (batches sent to the Store behind the Save, `0` where the Store has no publication peer) |

`producer`, `save` and `background` run at the same time and their times
nest, so they add up to neither each other nor `total_us`; compare the waits
to see which side held the Commit up. The phase `producer_us` only
gets the storage handle the Save uses; it is not the `producer` thread. When the Branch's head moved
again while the Commit waited to publish, `background` and `save` are those
of the last small merge step, except `producer_wait_us` and `accept_us`. The three are null when nothing was saved,
and `timings` is null when the daemon's timing did not fit beside its
answer, or when a worker of an earlier build ran the call. A refused Commit has no `timings`.

Asking for the long form traces the Commit. What is committed is the same,
but it takes longer, about 9 ms more on a one-file Commit and a tenth more on
1,500 new files, and the daemon also writes the observation, about 22 KB, to
its log, which is never rotated
([Observed calls](../../engine/daemon/README.md)). Ask for it to see where a
Commit's time goes, not on every Commit. The short form is not traced.

| Refusal | When |
| --- | --- |
| `Conflict` | a path conflicts, or the head is not `--expected`; nothing is committed. It carries `commit` (the head), `conflicts` (the first 20 paths) and `conflicts_count`. A conflicted merge is installed in the Workspace, which then follows the new head: the message says so and names both ways on, for example "the head moved and 2 file(s) conflict with this Workspace; nothing was committed. The Workspace now holds the merge with the new head (commit): the head's changes, and conflict markers in 2 of them. Fix those files and commit again, or unmount with --discard and mount again at the head to redo the change there". `detail.merged` is true then and `detail.markersWritten` counts the files given marker blocks (a binary, too-large, type or mode conflict keeps one side's version unmarked); `detail.markers` is true only for a Commit refused because marker blocks an earlier merge left remain ("1 file(s) still contain conflict markers from an earlier merge; nothing was committed. Remove every marker block and commit again, or unmount with --discard and mount again at the head to redo the change there"), when no merge ran |
| `InvalidInput` | an `--expected` prefix several Commits start with (`matches`) |
| `Busy` | another control operation runs on the Workspace ([`workspace/registry.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/registry.rs)); or, `--writeback`, a file open for writing was renamed or linked while the Commit wrote out cached data: nothing was published, commit again; or the head moved again during the Commit and changed a file this Commit changed too, one of whose versions is past the 1 MiB the publication lane merges and within the 8 MiB the merge before it merges, and whose first 8,000 bytes are text (`LaneText`, #1265): nothing was published, commit again and the merge before the lane decides it |
| `Unknown` | an earlier Commit's outcome was unknown or its install failed, and the one resolution this Commit ran first did not settle it (`detail.phase: "admission"`, the reason in `detail`): the daemon keeps that custody and refuses new Commits; or the reply was lost |

After an uncertain Commit read `commit list` (a new head?) and
`workspace status`. A lost reply does not remove a published Commit.

```console
$ layerfs workspace commit tests:agent -m 'test output'
{"commit":"12bb5eaecf807d89c86f1bc55f01e1a3e6ebb17d2fb2de1de6a3ccba3cf2573e67"}
```

### workspace.unmount

End a Workspace.

```text
CLI     layerfs workspace unmount <workspace> [--discard] [--force]
Node    await layerfs.workspace.unmount(workspace, { discard, force })
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `workspace` | text | the handle `<sandbox>:<name>` that `workspace mount` answers |
| `discard` option | bool | drop its uncommitted changes |
| `force` option | bool | cancel its running commands and abort its connection; drops uncommitted changes, with or without `discard` |

| Answer | Keys |
| --- | --- |
| short | `ok` |
| long | `ok, outcome, abort, detach, cleanup` |
| call | writes one call-log line; MCP `admin` |

Ends a Workspace: the daemon drains its requests, detaches the mount,
closes its overlay connection and deletes its overlay file; the Branch's
history stays. `--discard` drops uncommitted changes instead of refusing
`Dirty`. `--force` cancels each running command first, then one abort write
ends the connection (also after a normal unmount stalled); on the `macos-host` NFS
route one forced client unmount takes its place. A forced unmount drops
uncommitted changes as `--discard` does, with no `Dirty` refusal, whether
or not `--discard` is given
([`serve.rs`](../../../../control/crates/layerfs-workspace/src/machine/serve.rs)
`unmount`). The long form's `outcome`
is `unmounted` or `force_unmounted`, with a forced unmount's `abort`,
`detach` and `cleanup`.

The machine writes `workspace/<id>.unmount` before it calls the daemon and
records the outcome after, so a repeated unmount answers what the first one
established without dialling again. The one exception is a record the daemon
answered `Retained` at stage `Detach`: its export is still held and one
forced client unmount finishes it, so `--force` may replace that record with
a forced attempt. A forced attempt whose detach did not happen, refused
`busy` (#538) or failed otherwise (#1230), is sent to the daemon again by
the next call, which asks for that detach once more only when it can: a
FUSE detach refused `busy`, on a later unmount or force; an NFS client
unmount, on a later `--force`, when its helper answered with its own exit
status rather than being killed at its deadline. Every `Retained` refusal's message ends with the
custody's own words: for an NFS client unmount, what `umount` printed, and
after a macOS kernel refusal (`Operation not permitted`) where its cause is
logged ([NFS](../../engine/kernel-routes/nfs.md), #1243).
These refusals, made before anything was torn down, are
not recorded, so the next call is sent to the daemon again: `Busy`, `Dirty`,
`unmount:drain`, `unmount:writeback`, and a refusal for retained Commit
custody (`Unknown`, `detail.phase` `admission`, or `force:custody` with
`--force`), which `workspace commit` can resolve. Other refusals are still
recorded and answered again, some made before any teardown among them. A
Workspace the daemon no longer knows answers `ok`
([`unmount_guard.rs`](../../../../control/crates/layerfs-sandbox/src/record/unmount_guard.rs)).
A Workspace whose daemon no longer runs is not unmounted by any daemon,
but its Workspace record stays on the machine. Unmounting it by its path
or name, or by its id (`<sandbox>:<id>`, the handle `workspace list`
shows for a record with no name), closes it instead, when the Sandbox's environment runs and no
daemon of that Store runs there: none is recorded (the daemon ended and
its record went), or the recorded daemon is gone ([daemon
liveness](../../control/sandboxes/README.md); a busy one runs, and the
unmount goes to it). A Sandbox whose environment is gone
keeps its `NoSuchSandbox` refusal (`sandbox remove` reclaims it). The
forgetting is settled as an unmount is, under the Sandbox folder's guard:
an unmount of it still in flight answers as its record says; its commands
refuse it `Busy` (`running`), or with `--force` are cancelled first
(`Unknown` when a cancel is not confirmed). The overlay the gone daemon
left of it (`<daemon folder>/overlay/<namespace>.sqlite`) goes with it,
with its journal files, whatever it holds: no daemon can commit its changes
any more, and no `Dirty` and no `--discard` is asked for. On a
process Sandbox (every macOS one, and the host environment on Linux, the
rule the next placement uses) its mount point, if this kernel's mount
table still holds it (matched by its path, or its folder's real path and
its name; the point itself is never resolved), refuses it `Busy`, naming
the point (`mounted`), with the `fix` `layerfs workspace unmount
<sandbox>:<name> --force`, and with `--force` is taken off as the next
placement would take it off (`umount -f` on macOS, `fusermount3 -uz` on
Linux); on a namespaces Sandbox, whose mounts this process cannot see, the
point is detached inside the environment, as that placement does. Then,
under the Sandbox lock, its commands' output files, its overlay, the unmount record and lease beside its record
(`workspace/<id>.unmount`, `.unmount-lock`), its folder `workspace/<id>/`
with any command record, and last its record go, and it answers
`unmounted`. When a gone daemon is reclaimed on unmount (`reclaim_if_gone`), or
when an orphan unmount runs with `--force`, `workspace/<id>.unmount` keeps the
terminal `Unmounted` record (and its `name`, cleared if a new Workspace later
mounts at the same path or name) so a repeated unmount by path, name, or id
replays that terminal outcome while unknown handles still refuse `NotMounted`.
The mount folder itself stays (a host `--path` folder is the
caller's), and so does the gone daemon's own record: the next placement of
its Store closes it with its other Workspaces, and in the host environment
a Store call that finds the Store free does ([sandboxes](../../control/sandboxes/README.md)).
An unreadable daemon record, or a missing daemon record while an active SQLite
Store mount holder remains (`has_active_mount_intent`), refuses the cleanup and
keeps the Workspace record and mount holder untouched.
On a PostgreSQL Store the mount rows the dead daemon held stay until
`layerfs store repair-mount-holders` clears them. It never removes a
record of another Store, and nothing while the Store's daemon runs
([`discovery.rs`](../../../../control/crates/layerfs-sandbox/src/record/discovery.rs)
`forget_orphan`). An unmount needs no open Store: a sqlite Store of an
older format, which this build refuses to open, does not refuse it on
either side (`store upgrade` is not needed first;
[`send.rs`](../../../../control/crates/layerfs-sandbox/src/route/machine/send.rs)
`opened_for`).

| Refusal | When |
| --- | --- |
| `Dirty` | uncommitted changes and no `--discard`: `changes` (the first 20 entries, as `status` lists them), `changes_count`, `pending_merge`, and a `fix` naming `workspace commit`; never for a Workspace whose daemon is gone (it is closed with its overlay) |
| `Busy` | without `--force`, commands run (foreground or detached background descendants; `running`, the exec ids; for a named Workspace a `fix` of `layerfs workspace cancel <sandbox>:<name>`); another unmount is in progress; a process holds the mount (`detail.phase` `unmount:kernel`; the message keeps what the operating system said, without the advice macOS `umount` adds to use `diskutil`): [`serve.rs`](../../../../control/crates/layerfs-workspace/src/machine/serve.rs) `unmount` attaches `path` (and on macOS, when cheaply available from bounded `lsof +f -- <path>`, `holders`) via `next`, and [`send.rs`](../../../../control/crates/layerfs-workspace/src/route/send.rs) `held_fix` builds the message and `fix`. Both routes first tell the user a process holds the mount directory (naming any detected holders), how to inspect with `lsof +D <path>`, and to exit or close it before retrying. Over NFS (`macos-host`) the `fix` retries `layerfs workspace unmount <workspace>` (`--discard` when the call had `--discard`) and mentions `layerfs workspace commit <workspace>` (when `--discard` was not set) plus `layerfs workspace unmount <workspace> --discard --force` only as a last resort, explicitly stating that a forced unmount ends the Workspace immediately, leaves the holding process running, and drops all uncommitted changes, including any written after the refusal. Over FUSE the kernel refuses a forced detach while the holder lives (`Failed`, the Workspace stays mounted), and one forced attempt on a connection with no abort control (fusectl not mounted, `force:capability`) leaves the Workspace `Retained`, refusing every later unmount; so the message says to stop the holder and unmount again, and the `fix` names no `--force`: `layerfs workspace commit <workspace> # keeps the changes; once processes holding <path> have stopped (check: lsof +D <path>): layerfs workspace unmount <workspace>` (`layerfs workspace unmount <workspace> --discard # once processes holding <path> have stopped (check: lsof +D <path>)` when the call had `--discard`) |
| `Failed` | a `--writeback` Workspace without `--discard`: writing out failed (`phase: unmount:drain`), or a write refused at write-out has not yet refused a Commit (`phase: unmount:writeback`; its `fix` names `workspace commit`, which reports it once so that the unmount can follow, and `unmount --discard`, which drops it). The Workspace stays mounted and the next call is sent again |
| `Unknown` | the worker's answer was lost, or with `--force` a command's cancel was not confirmed (`running`): call `unmount` again, a recorded outcome is answered as it was. Or an earlier Commit's custody is unresolved (`detail.phase` `admission` or `force:custody`): nothing was unmounted; `workspace commit` runs its resolution |

```console
$ layerfs workspace unmount tests:agent
{"ok":true}
```

### workspace.status

A Workspace's uncommitted changes, and whether its Branch moved.

```text
CLI     layerfs workspace status <workspace> [--path P]
Node    await layerfs.workspace.status(workspace, { path })
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `workspace` | text | the handle `<sandbox>:<name>` that `workspace mount` answers |
| `path` option | text | list only changes under this folder of the Workspace; it filters within the same bounded read |

| Answer | Keys |
| --- | --- |
| short | `changes`; when set: `changes_count`, `partial`, `branch_moved`, `state`, `op`, `reason`, `fix` |
| long | `changes, changes_count, partial, branch_moved, state, op, reason, fix, branch, commit, base_layer, branch_head, activity, overlay, pending_merge, writeback, drain` |
| `changes[]` short | `path`, `change`; when set: `type` |
| `changes[]` long | `path, change, type` |
| `overlay[]` short | `{}` |
| `overlay[]` long | `inode_count, entry_count` |
| call | writes one call-log line; MCP `work` |

What a Commit would capture now, from one bounded read of the overlay (256
rows). `changes` is the first 20 entries read, each `{path, change}`
(`added`, `modified`, `removed`) with `type: "dir"` for a folder; an entry is
not a file count: a renamed or removed folder is one entry.
`changes_count` is given when more than the 20 shown were read, and
`partial: true` when the bound was hit. `branch_moved: true` when the Branch
gained Commits since the mount (a Commit will merge). `state` is left out
when `ready`: `busy` with its `op` (`{name, phase, started_at}`: `mount` in
`attach`, `commit` in `flush`, `publish` or `invalidate`, `unmount` in
`close`) and `broken` with a `fix` after a failure, from the daemon's
`activity`. The long form adds `branch`, `commit`, `base_layer`,
`branch_head`, `activity`, `overlay` (`{inode_count, entry_count}`),
`pending_merge` and `writeback` (whether the mount's negotiated kernel
profile has the writeback cache). For a writeback Workspace the call first
sends the daemon `Request::Drain`, which writes out the kernel's cached
writes, so `changes` is what a Commit would take; whether the Workspace is
one is read from the Ready receipt (`selected` bit `1 << 16`) the Sandbox
state holds. A Drain the daemon refuses (phase `drain`: `Busy` for an open
file renamed or removed, `Failed` for a failed write-out) does not fail the
status: the Status is still read,
and the long form's `drain` carries the refusal's message (null otherwise)
([`observe`](../../../../control/crates/layerfs-sandbox/src/route/daemon/workspace/status.rs)). `--path` narrows the answer within the same read. An inode change uses one
visible name within the selection. Binding additions, removals and replacements
are reported by the changed name. `partial` also marks incomplete path searches. It changes nothing, is answered while a `sandbox create` or `remove`
holds the Sandbox, and is the read after an uncertain `exec` or `commit`.

Run on macOS (`macos-host`) with a debug build:

```console
$ layerfs workspace status tests:agent
{"changes":[{"path":"/out.txt","change":"added"},{"path":"/x.txt","change":"removed"}]}
```

### workspace.changes

Every uncommitted change of a Workspace, one page at a time.

```text
CLI     layerfs workspace changes <workspace> [--path P] [--limit 100] [--cursor C]
Node    await layerfs.workspace.changes(workspace, { path, limit, cursor })
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `workspace` | text | the handle `<sandbox>:<name>` that `workspace mount` answers |
| `path` option | text | list only changes under this folder of the Workspace; it filters within each page and reads on past empty ones |
| `limit` option | whole number | the most overlay rows one page reads, 1 to 1000 (default 100); fewer when the page would pass one control record |
| `cursor` option | text | the `next_cursor` of the page before; it carries the Workspace and `--path` |

| Answer | Keys |
| --- | --- |
| short | `items`; when set: `next_cursor`, `partial` |
| long | `items, next_cursor, partial` |
| `items[]` short | `path`, `change`; when set: `type` |
| `items[]` long | `path, change, type` |
| call | pages by `limit` and `cursor`; writes one call-log line; MCP `admin` |

The entries `workspace status` lists, read page by page instead of in one
bounded read: the call sends the status request with the daemon position
the cursor carries (`after`) and `limit`, and answers the page's entries
and the daemon's `next` as `next_cursor`
([`changes.rs`](../../../../api/crates/layerfs-api/src/families/workspace/changes.rs)).
The daemon
([`changed.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/status/changed.rs))
reads at most `limit` overlay rows from the position: changed name bindings
first, then changed inodes, in the overlay's index order rather than path
order. So a page can hold fewer entries than rows while `next_cursor`
still leads on; read until it is null. Under `--path`, a page that holds
nothing reads on from its `next`, up to 16 pages in one call, so an empty
page with a cursor comes only from a long run of changes outside the path
(the CLI then prints `(none on this page)`). An answer is never larger than
one control record (`u16::MAX - 16` bytes): a page whose entries would pass
it is read again from the same position with half the rows, so `--limit` is
a ceiling and long paths give shorter pages; when even one row's entries do
not fit, the call is refused `InvalidInput` (raised `TooLarge`: list a
narrower `--path`); `workspace status`'s bounded read keeps the first
entries that fit and says `partial`
([`list_changed.rs`](../../../../engine/crates/layerfs-daemon/src/operator/list_changed.rs)). A page that
holds only some bindings streams the rest of them (at most 262,144),
keeping only which inode each binds, so a name whose folder was made or
renamed on another page still has its path, and a changed inode a binding
names is listed once, by that binding when it is in scope. A changed inode
without an in-scope binding row is reported by one visible name under `--path`,
including when another hard link to that inode lies outside the selected path.
A completed search with no visible name yields no row. `partial: true` reports
an incomplete path search or unread bindings. A base file changed and then removed can be listed twice,
`removed` on its whiteout's page and `modified` on a later one; the first
listed is the change. Like `status`, it is answered while a `sandbox
create` or `remove` holds the Sandbox and starts no machine; a worker of an
older build answers one status read with no `next_cursor`.

### workspace.doctor

```text
layerfs workspace doctor <sandbox>:<name>
layerfs.workspace.doctor("sandbox>:<name")
```

Check whether the daemon lists the Workspace, whether its root is mounted and whether it retains an uncertain outcome or custody.

The [finding contract](../../control/doctor/findings.md) defines status, rollup, evidence and
remedies. `--detail` includes all checked nodes. In the CLI, `--fail-on`
sets which finding status exits 1.

Source: [`workspace.doctor`](../../../../api/crates/layerfs-api/src/families/workspace/doctor.rs).

## Family errors

| Error | When | Source |
| --- | --- | --- |
| `InvalidInput` | a bad handle (a path handle included) or option; `main` as the Branch; out of scope | [`machine/serve.rs`](../../../../control/crates/layerfs-workspace/src/machine/serve.rs) |
| `NotFound` | no such Sandbox (or its daemon ended itself when idle); the handle is not mounted (raised `NoSuchSandbox`, `NotMounted`) | same |
| `Busy`, `Unresolved` | a `sandbox create` or `remove` holds the Sandbox (not for `status`); no daemon connection lent in time | [`record/sandbox.rs`](../../../../control/crates/layerfs-sandbox/src/record/sandbox.rs), [`channel/pool.rs`](../../../../control/crates/layerfs-sandbox/src/route/daemon/channel/pool.rs) |
| `Unavailable` | the machine's worker is not recorded or does not answer; a saved daemon that is not ready (raised `StaleSandbox`) | [`send.rs`](../../../../control/crates/layerfs-sandbox/src/route/machine/send.rs), `daemon/pool.rs` |
| `InvalidInput` | a request over one control record (raised `TooLarge`); a `changes` page whose one overlay row's entries do not fit one record (raised `TooLarge`, after the request was answered) | [`daemon/call.rs`](../../../../control/crates/layerfs-sandbox/src/route/daemon/call.rs) |
| daemon codes | a daemon control refusal keeps its own code with `detail.phase`, folded to its public code | `daemon/values.rs` |
| `Failed` | a daemon exchange failed, in words. When the request was sent and no answer settled it, the message ends "the request was sent; its outcome is not known" and the refusal carries `attempted: true` (beside `error`, and in the long form's `detail`): read the Workspace's state before acting again | [`daemon/refusal.rs`](../../../../control/crates/layerfs-sandbox/src/route/daemon/refusal.rs) `failure`, [`daemon/failure.rs`](../../../../control/crates/layerfs-sandbox/src/route/daemon/failure.rs) |
| `Unknown` | the worker's answer was lost after the request was sent | [`guest/client.rs`](../../../../control/crates/layerfs-machine/src/route/guest/client.rs) |

## Related

- [sandbox family](sandbox.md), [commit family](commit.md), [branch family](branch.md).
- [Daemon channel and exec](../../control/sandboxes/daemon-channel-and-exec.md), [bridge](../../engine/bridge/README.md).
- [Errors and events](../calls/errors-and-events.md).
