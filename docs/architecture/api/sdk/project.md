# project family

> **Status:** Current architecture guide for LayerFS 2.0.0; maintained with the source.

The `project` calls: import a folder on this computer into a Store as `<store>/<project>`, list and read projects with their state, count or export a committed tree, retire a project, hide one path from its whole history and check a project, within the [SDK](README.md).

| | |
| --- | --- |
| Source | [`crates/layerfs-api/src/families/project`](../../../../api/crates/layerfs-api/src/families/project) (one file per call), [`src/data/project`](../../../../control/crates/layerfs-store/src/data/project), [`src/data/project/hide_path.rs`](../../../../control/crates/layerfs-store/src/data/project/hide_path.rs), [`data/project/with_users.rs`](../../../../control/crates/layerfs-store/src/data/project/with_users.rs) |
| Runs by default | `list`, `get`: the home's records, then each ready Store's own list where its calls run. `init`, `stats`, `export`, `delete`, `hide_path`: where the Store's calls run (the caller's process for PostgreSQL and for a sqlite Store on a locally executing machine, else that machine's worker). `doctor`: [the doctors](../../control/doctor/README.md) |
| Design | [Stores and projects](../../control/stores-and-projects/README.md), [projects](../../control/stores-and-projects/projects.md), [Project Init](../../engine/project-init/README.md) |

## Calls

```text
 store create | store connect          (a Store must exist first)
        |
        v
 init <store>/<project> <folder> --> main's first publication (commit)
        |
        +--> list [--store S]   get <store>/<project>   (state, main's head)
        +--> stats [--branch B] [--at C]    export <destination>
        +--> branch.*, commit.*, file.*, sandbox create ...
        +--> doctor [--full]
        v
 delete <store>/<project>     hide-path <store>/<project> <path>
```

| Call | Short answer | MCP |
| --- | --- | --- |
| [`project.init`](#projectinit) | `{ commit }` | `admin` |
| [`project.list`](#projectlist) | `{ items: [{ project }] }` | `admin` |
| [`project.get`](#projectget) | `{ store, state, commit }` | `admin` |
| [`project.stats`](#projectstats) | `{ file_count, dir_count, symlink_count, size }` | `admin` |
| [`project.export`](#projectexport) | `{ file_count, size }` | `admin` |
| [`project.delete`](#projectdelete) | `{ ok }`, or `{ home_entry_kept }` | `admin` |
| [`project.hide_path`](#projecthide_path) | `{ ok }`, or `{ unchanged }` | `admin` |
| [`project.doctor`](#projectdoctor) | the doctor report | `admin` |
| [`project.verify`](#projectverify) | the data audit report | `admin` |

A `project` argument is `<store>/<project>`: both parts 1 to 63 characters
of `a-z 0-9 _ . -`, starting and ending with a letter or digit, not a
Windows device name, checked before dispatch
([`guard/arguments.rs`](../../../../api/crates/layerfs-api/src/dispatch/guard/arguments.rs),
[`names.rs`](../../../../control/crates/layerfs-home/src/names.rs)); a bare
`api` is `InvalidInput`. A folder scope refuses every `project` call
(`out of scope: project.<call>`,
[`guard/scope.rs`](../../../../api/crates/layerfs-api/src/dispatch/guard/scope.rs)).

**A project's state** comes from [the project record and the Store's list](../../../../control/crates/layerfs-store/src/data/project/status/state.rs).
A running Init or delete takes precedence and reports `busy` with
`op { name, phase, started_at }` (`name` is `init` or `delete`). An interrupted
Init or an uncertain delete reports `broken` with `reason: unresolved`.
Otherwise, a Store that is unavailable or cannot be read blocks its
projects (`blocked_by { store | machine, reason }`). An unusable local
manifest gives `broken` with `reason: failed`. A project is never
`stopped` or `unknown`.

An interrupted Init or an unusable manifest carries no delete suggestion.
An Init can advance between reading its record and listing the Store.
A worker can still publish after the caller exits. While an operation is
pending, another Stack under the same name cannot supply its Commit or
size. An unresolved delete still names the command to finish it.

Without a pending operation, a project missing from the Store's list
is hidden from `list` and `NotFound` to `get` (`project doctor` reports it
as a notice). A usable project with no pending operation is `ready`.
An export is a read and records no `op`.

### project.init

Import a folder on this computer as a new project into an existing Store.

```text
CLI     layerfs project init <project> <folder> [--timeout 3600000] [--progress]
Node    await layerfs.project.init(project, folder, { timeout, on_progress })
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `project` | project | `<store>/<project>`, new in an existing Store |
| `folder` | text | an absolute path of a folder on this computer |
| `timeout` option | int | the time limit in milliseconds; default `3600000` |
| `on_progress` option | function |  |

| Answer | Keys |
| --- | --- |
| short | `commit`; when set: `unchanged` |
| long | `commit, unchanged, outcome, project, store, engine, machine, root, created_at` |
| call | sends progress; writes one call-log line; MCP `admin` |

`init` never creates a Store; a missing one is `NotFound`. `folder` is read
whole, with no Git-ignore filtering. On a clean entry whose recorded source
`folder` matches an existing live project in the Store, re-running `init`
converges idempotently (`{"commit": …, "unchanged": true}`, long
`outcome: "unchanged"`); a different `folder` or a project no longer active in
the Store still refuses `Exists`. Before Store commit on a worker route, the
worker does not pre-create the `<root>/store/<store>/project/<name>/`
directory. Otherwise the home's project entry is claimed first
(a name the home already holds with another folder is `Exists`), so the
project is listed `busy` while Init runs; a refusal before Store commit removes
the entry (recording `init_staged` in Store `leftovers` on a `send` `Unknown`
or an `install` `Unavailable` after staging), and an outcome not settled by the
owner (`Unknown` or `Stopped` in `install`, or process crash) keeps it
`broken` `unresolved` until a subsequent write or maintenance call forward-settles
or removes it against Store truth (without changing any behavior on reads)
([`init/run.rs`](../../../../control/crates/layerfs-store/src/data/project/init/run.rs),
[`init/sqlite.rs`](../../../../control/crates/layerfs-store/src/data/project/init/sqlite.rs),
[`settle.rs`](../../../../control/crates/layerfs-store/src/data/project/record/settle.rs)).
`commit` is main's first publication; the long form adds `unchanged`,
`outcome` (`created` or `unchanged`), `project`, `store`, `engine`, `machine`,
`root` and `created_at`. Progress events are `{phase, done, total}`: `check`,
`send` (bytes, to a worker only), `install`, `record`.

| Store | Runs in |
| --- | --- |
| PostgreSQL | the caller's process |
| sqlite on a locally executing machine (the host machine, `linux-host` or `macos-host`) | the caller's process; the kernel guard admits the Store's directory only when it is owned by this user and private (`0700`) on Linux ext4, xfs or btrfs, or macOS apfs or hfs |
| sqlite on any other machine (which must be running), and the `host` platform on Windows | that machine's worker, on a staged copy of the folder sent from the caller, deleted when its Init ends ([`init/send.rs`](../../../../control/crates/layerfs-store/src/data/project/init/send.rs)) |

| Refusal | When | Source |
| --- | --- | --- |
| `InvalidInput` | a relative `folder`, a `timeout` that is not positive, a source entry Init refuses, named by its path (device, FIFO, socket, a name over 255 bytes in UTF-8, with a backslash or not UTF-8, set-user-ID or sticky bits), a missing folder | [`init/worker.rs`](../../../../control/crates/layerfs-store/src/data/project/init/worker.rs), [`init/send.rs`](../../../../control/crates/layerfs-store/src/data/project/init/send.rs) |
| `NotFound` | no Store of that name, or no Store file at its path | [`init/sqlite.rs`](../../../../control/crates/layerfs-store/src/data/project/init/sqlite.rs) |
| `Exists` | the project's entry or its name in the Store exists (raised `NameTaken`) | same |
| `Busy` | an operation on the whole Store, such as a compaction, is running | same |
| `Capacity` | worker route: the machine's free disk is below the copy plus headroom | [`init/send.rs`](../../../../control/crates/layerfs-store/src/data/project/init/send.rs) |
| `Unsupported` | the kernel guard refuses the Store's directory | [`kernel_guard.rs`](../../../../engine/crates/layerfs-store-service/src/store/kernel_guard.rs) |
| `Failed` | a file or folder of the source could not be read: the message is its path and the reason, and no project is left; the folder has too many files (about nine million) for the memory an import may take; or the deadline passed, or another engine failure | [`init/sqlite.rs`](../../../../control/crates/layerfs-store/src/data/project/init/sqlite.rs) |
| `Stopped` | stopped by the caller before `install` commits (`detail { phase, committed: false, where }`, where `where` is the Store's machine for sqlite, `null` for PostgreSQL) | |
| `Unknown` | worker route with a lost reply during `send` or `install`. A lost `send` leaves a staged copy for cleanup. A lost `install` leaves the Init `broken` `unresolved` until a write or maintenance call settles it against the Store | [`guest/client.rs`](../../../../control/crates/layerfs-machine/src/route/guest/client.rs) |

Run on macOS (`macos-host`) with a debug build:

```console
$ layerfs project init shop/api /tmp/demo/src --progress
{"phase":"check","done":null,"total":null}
{"phase":"install","done":null,"total":null}
{"phase":"record","done":null,"total":null}
{"commit":"32919f5590656a0ee8daeae5a82fe8a3ecd320349b661147c5bc3b7f912997ae6c"}
```

### project.list

Every project in the home, or one Store's.

```text
CLI     layerfs project list [--store S] [--limit 100] [--cursor C] [--with stats]
Node    await layerfs.project.list({ store, limit, cursor, with })
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `store` option | name | list only this Store's projects |
| `limit` option | int | the most rows in one page, 1 to 1000; default `100` |
| `cursor` option | text | the `next_cursor` of the page before; it carries the filters only |

| Answer | Keys |
| --- | --- |
| short | `items`; when set: `next_cursor` |
| long | `items, next_cursor` |
| `items[]` short | `project`; when set: `state`, `op`, `blocked_by`, `reason`, `fix` |
| `items[]` long | `project, state, op, blocked_by, reason, fix, store, engine, machine, commit, created_at` |
| `--with stats` | adds `size` |
| call | pages by `limit` and `cursor`; writes one call-log line; MCP `admin` |

Pages by Store, then name; the `next_cursor` carries the `--store` filter
only, and one given with another filter, or to another call, is
`InvalidInput`. A row's short form is `{ project }` with its `state` and
companion when not `ready`; its long form adds `store`, `engine`, `machine`,
`commit` (main's head, null without a matching head) and `created_at`.
A Store whose records say it is not ready is not asked. Its projects
are `blocked` unless their own operation takes precedence.
`--with stats` adds `size` to each
row: the length main's head publication records, one record per project and
no tree walk; it is left out for a blocked project
([`status/listing.rs`](../../../../control/crates/layerfs-store/src/data/project/status/listing.rs)).

```console
$ layerfs project list
{"items":[{"project":"shop/api"}]}
$ layerfs project list --with stats --detail
{"items":[{"project":"shop/api","state":"ready","op":null,"blocked_by":null,"reason":null,"fix":null,"store":"shop","engine":"sqlite","machine":"macos-host","commit":"32919f5590656a0ee8daeae5a82fe8a3ecd320349b661147c5bc3b7f912997ae6c","created_at":"2026-11-18T22:04:02Z","size":19}],"next_cursor":null}
```

### project.get

One project: its Store, state and main's head.

```text
CLI     layerfs project get <project>
Node    await layerfs.project.get(project)
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `project` | project | `<store>/<project>` |

| Answer | Keys |
| --- | --- |
| short | `store`, `state`; when set: `commit`, `op`, `blocked_by`, `reason`, `fix` |
| long | `store, state, commit, op, blocked_by, reason, fix, project, engine, machine, created_at` |
| call | writes one call-log line; MCP `admin` |

One project's record and state, with main's head as `commit` when available.
If the Store cannot be opened, a project's own operation still takes
precedence. Other projects answer `blocked`. The call takes no `--with`.

```console
$ layerfs project get shop/api
{"store":"shop","state":"ready","commit":"32919f5590656a0ee8daeae5a82fe8a3ecd320349b661147c5bc3b7f912997ae6c"}
```

### project.stats

Entry counts and size of the tree at a Branch's head or a Commit.

```text
CLI     layerfs project stats <project> [--branch B] [--at C] [--path P]
Node    await layerfs.project.stats(project, { branch, at, path })
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `project` | project | `<store>/<project>` |
| `branch` option | name | the Branch counted; default `main` |
| `at` option | name | read as of this Commit: a full id, or a prefix of 8 or more characters |
| `path` option | text | count only what is below this folder, or this one file or symlink: an absolute path in the project |

| Answer | Keys |
| --- | --- |
| short | `file_count`, `dir_count`, `symlink_count`, `size`; when set: `partial` |
| long | `file_count, dir_count, symlink_count, size, partial, commit, root` |
| call | writes one call-log line; MCP `admin` |

Counts files, folders and symlinks by a bounded walk of the tree at the
Branch's head (`main` by default) or, with `--at`, at one Commit of its
history. A Commit pin on a named Branch must be on the current head's
first-parent chain, and a Commit outside that chain returns `NotFound`.
The counts describe the saved tree and exclude uncommitted Workspace changes.
The root folder is excluded and symlinks are not followed. Each hard
link counts separately in both `file_count` and `size`. For the whole
tree, `size` starts at the recorded total and subtracts the length of
each file path hidden by `project hide-path` that the walk reaches.
The walk is breadth first and
takes the folders of its frontier up to 256 at a time, so a level of N
folders takes N / 256 such chunks, rounded up. A chunk reads its
folders' root pages in one Store read, lists up to 256 names (or 8 KiB
of names) of each folder, then reads the inodes of the names it listed,
one read per level of the inode tree for each 1,024 names. A folder
whose names fill more than one 8 KiB tree page (a few hundred names,
fewer when they are long) has pages below its root, and each of those
is one more read for that folder: a level of large folders still costs
reads per folder. A tree of small folders costs a few reads per chunk,
not two per folder. The walk holds about 38 MiB at the most, whatever the
paths' length: its own state for the 10,001 names it may list (about
10 MiB), one chunk's root pages, one read of 1,024 inode pages with
their decoded rows, and two page memos
([`tree/level.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/tree/level.rs)).
It shares the saved-read work bound and lists at most one name past it,
the entry that shows the count stopped; past the bound the counts are
partial and `partial: true`, never a silent cap. A chunk takes 256
folders even when fewer names are left, and the last chunk may read the
root pages of folders it then does not list. A partial count holds
what the walk reached first: folder by folder in queue order, level by
level, except that a folder of more than 256 names (or 8 KiB of names)
is listed 256 names at a time, each later window queued behind the
folders queued meanwhile. An object read error is a refusal, not a
partial answer
([`tree/stats.rs`](../../../../engine/crates/layerfs-store-service/src/filesystem/tree/stats.rs)).

With `--path`, only what is below that folder is counted (the folder
itself left out), or that one file or symlink. `size` is then the summed
length of the visible files it reached, a hard link once per path: the
bytes `project export --path` writes, so a client can show an export's
progress against it. A missing path is refused `NotFound`, and a path
`project hide-path` hides is refused like a read of it.

```console
$ layerfs project stats shop/api
{"file_count":2,"dir_count":1,"symlink_count":0,"size":19}
```

### project.export

Export a Branch's committed tree to a folder on this computer.

```text
CLI     layerfs project export <project> <destination> [--branch B] [--at C] [--path P] [--build-against C] [--progress]
Node    await layerfs.project.export(project, destination, { branch, at, path, build_against, on_progress })
MCP     project_export { "project": "...", "destination": "...", "build_against": "..." }
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `project` | project | `<store>/<project>` |
| `destination` | text | an absolute path on this computer: absent, or an empty folder |
| `branch` option | name | the Branch exported; default `main` |
| `at` option | name | export this Commit instead of the Branch's head: a full id, or a prefix of 8 or more characters |
| `path` option | text | export only this folder, file or symlink: an absolute path in the project (`/` is the whole tree) |
| `build_against` option | name | compare against the Commit or Layer that fed the existing build, by id or unambiguous prefix of 8 or more characters in this project |
| `on_progress` option | function |  |

| Answer | Keys |
| --- | --- |
| short | `file_count`, `size` |
| long | `file_count, size, dir_count, symlink_count, commit, root` |
| call | sends progress; writes one call-log line; MCP `admin` |

Exports one committed tree to an ordinary folder on this computer, even for
a worker Store. It takes a Branch (`main` by default) and pins its head, or
with `--at` one Commit of its history; the node and root are pinned once, so
later writes and Workspace overlays are not in it. Short: `{ file_count,
size }` (`size` the bytes written); the long form adds `dir_count`,
`symlink_count`, `commit` (the exported node, its full id) and `root`.

With `path`, only that entry of the pinned tree is exported, with the same
fidelity: a folder becomes the destination folder (its contents, its own mode
and time); a file or symlink becomes the destination itself, which must then
be absent (an existing empty folder is refused `Exists`). A missing path, or
one under a file, is refused `NotFound`, and a path hidden by
`project.hide_path` is refused `NotFound` (raised `Removed`) like a read of
it, before anything is written. The answer counts only the exported entries; `commit` and `root`
still name the pinned snapshot.

```console
$ layerfs project export shop/api /tmp/app --path /src/app
{"file_count":12,"size":48211}
$ layerfs project export shop/api /tmp/README.md --path /README.md --at 5c77a1d0
{"file_count":1,"size":905}
```

`destination` must be absent or an empty real folder, outside the home, with
an existing parent. Everything is written into a private `0700` staging
folder beside it, tracked under `store/<store>/export-staging/<id>.json` with
an exclusive `flock`, owner identity and `(dev, ino)` (created and locked under
the `export-staging` folder's own lock, which a sweep takes first; that folder
is never removed, so concurrent exports never lose it), then renamed onto it once
complete; any cooperative failure removes this call's staging folder, and the
verified staging folder of a killed export, or of one that could not remove
it, is swept on the next `project.export` or Store maintenance call without
touching concurrent or unrelated folders
([`project/export/`](../../../../control/crates/layerfs-store/src/data/project/export/mod.rs)).
A project with a path that is too long for the system below the destination
is refused `Failed`, naming that path, and nothing is put in place.
Progress events are `{phase, done, total}`: `prepare`, `export` and
`finalize`, `done` the bytes written so far and `total` the pinned node's
recorded logical bytes (one record read, no prescan; a worker sends it in
its `prepare` event, and from a worker that sends none, an older build,
`total` is null until `finalize`). With `path`, `total` is the file's
length for a file, 0 for a symlink, and null until `finalize` for a folder
(no record counts a folder; `project.stats` counts it). The recorded
total and the export both count a hard link's bytes once per path.
Hidden paths are skipped, so the export can end below the estimate.
When known, `total` stays at least as large as `done`. At `finalize`
both equal the bytes written. `finalize`
comes only once the folder is in place, and `export` events come at most
every 200 ms ([`export/writer.rs`](../../../../control/crates/layerfs-store/src/data/project/export/writer.rs)).

| Fidelity | Contract |
| --- | --- |
| Entries | every folder (empty ones too), `.git`, ignored files, dependencies and caches; exact file bytes through bounded buffers |
| Symlinks | the original target (relative, absolute or dangling); never followed |
| Metadata | permission bits (folder modes after their children) and stored modification times with nanoseconds by default, where the host supports them |
| Not kept | hard-link identity, ownership, ACLs, extended attributes, sparse allocation, creation time |

With `build_against`, export compares the selected snapshot with the pinned
comparison at matching paths. New regular files and symlinks, and those with
different bytes or targets, receive the caller's export clock. Equal files
keep the comparison snapshot's recorded time, and folders keep the selected
snapshot's time. The answer still identifies the selected stored snapshot.
Both snapshots and their metadata stay immutable
([`export/walk.rs`](../../../../control/crates/layerfs-store/src/data/project/export/walk.rs)).

| Store | Reader | Writer |
| --- | --- | --- |
| sqlite on a locally executing machine | the caller's process | this computer |
| sqlite on a worker machine | that worker, streaming bounded entry and byte frames over one request | this computer |
| PostgreSQL | the caller's process | this computer |

| Refusal | When |
| --- | --- |
| `InvalidInput` | a bad path or Branch; a destination that is not empty (raised `NotEmpty`) or whose parent is not a folder (raised `NotDirectory`); an ambiguous prefix (`matches`) |
| `NotFound` | the Branch, the `--at` Commit, the comparison snapshot, the `path` or the destination's parent is missing |
| `Unsupported` | the worker did not confirm it applied build timestamps or the `path` |
| `Exists` | the destination is a file or symlink (not followed); with a `path` that names a file or symlink, the destination exists at all |
| `Conflict` | host names collide (a case-insensitive filesystem); nothing is overwritten |
| `Unavailable` | a required worker is stopped or not reached; nothing starts it |
| `Stopped` | stopped by the caller before `finalize` (`detail { phase, committed: false, where: null }`) |
| `Capacity`, `Failed` | a local write or metadata failure; a Store format this build does not open |

Export only reads history: a lost reply changes nothing in the Store.

```console
$ layerfs project export shop/api /tmp/demo/export --branch agent --progress
{"phase":"prepare","done":null,"total":14}
{"phase":"export","done":0,"total":14}
{"phase":"export","done":14,"total":14}
{"phase":"finalize","done":14,"total":14}
{"file_count":2,"size":14}
```

### project.delete

Retire one project in its Store and remove its home entry.

```text
CLI     layerfs project delete <project>
Node    await layerfs.project.delete(project)
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `project` | project | `<store>/<project>` |

| Answer | Keys |
| --- | --- |
| short | each when set: `ok`, `home_entry_kept` |
| long | `ok, home_entry_kept, outcome, deleted_at` |
| call | writes one call-log line; MCP `admin` |

Retires one project in its Store and removes its home entry. The project's
publications, Branches, Commits and objects stay until a later
[`store.compact`](store.md#storecompact): the project is hidden from
listings and name resolution. The Store marker is the commit point: when the
home entry cannot be removed, the call still succeeds with
`home_entry_kept: true` and keeps its intent
(`store/<store>/delete/<project>.json`), so running it again finishes the
entry. For an Init that never reached the Store, deletion clears just
the leftover entry. If the Store holds the project, deletion can retire
it even when its home entry says `broken`
([`delete/run.rs`](../../../../control/crates/layerfs-store/src/data/project/delete/run.rs)).
The long form is `ok, home_entry_kept, outcome ("deleted"), deleted_at`.
A real folder under `store/<store>/project/` with no record, when the Store
has no such project, is removed alone under the home lock: `outcome` is
`"entry_removed"` (the leftover `project init`'s `NameTaken` and the home
doctor point at).

| Refusal | When | Source |
| --- | --- | --- |
| `NotFound` | the Store or project is missing (or already retired) | [`delete/run.rs`](../../../../control/crates/layerfs-store/src/data/project/delete/run.rs) |
| `Busy` | a Sandbox of the project is recorded (`detail.related` lists each), or another call's `op` holds the project. The host environment holds it only through a daemon of the project's Store that is not gone (a busy one holds): a gone one holds nothing, its Workspaces closed (one-root §3.4a, [sandboxes](../../control/sandboxes/README.md)) | same |
| `InUse` | a Workspace of the project is mounted (raised `MountsActive`) | [`history/gc_admission.rs`](../../../../engine/crates/layerfs-store-service/src/history/gc_admission.rs) |
| `Unknown` | worker route: the answer was lost; the intent stays | [`guest/client.rs`](../../../../control/crates/layerfs-machine/src/route/guest/client.rs) |

### project.hide_path

Hide one absolute path from the project's whole history; frees no bytes.

```text
CLI     layerfs project hide-path <project> <path>
Node    await layerfs.project.hide_path(project, path)
```

| Argument | Kind | Rule |
| --- | --- | --- |
| `project` | project | `<store>/<project>` |
| `path` | text | an absolute path in the project |

| Answer | Keys |
| --- | --- |
| short | each when set: `ok`, `unchanged` |
| long | `ok, unchanged, outcome, path, frontier_serial, hidden_at` |
| call | writes one call-log line; MCP `admin` |

Hides one absolute path from the project's whole history. It writes one
marker, not a Commit, so it takes no `-m` and frees no bytes; reads of the
path afterwards are `NotFound`, and the marker's frontier governs later
re-creations. A path already hidden answers `{"unchanged":true}`. The long
form is `ok, unchanged, outcome ("hidden" or "unchanged"), path,
frontier_serial, hidden_at`. The path must be a normalized absolute POSIX
path of at most 4096 bytes and 256 components
([`path.rs`](../../../../core/crates/layerfs-history/src/catalog/path.rs)).
It was `project.remove_file`, removed with no alias.

The call checks the path against every tree a read of the project sees (main's
head and every Branch head) and names those heads to its marker: the marker
is written only while every head of the project is one of them. A head that
moves, or a Branch that appears at an unchecked node, between the check and
the write refuses the call `Conflict` with nothing written; the caller's next
call checks the new trees. A Branch removed meanwhile, or forked at a checked
head, adds no unchecked tree and does not refuse it.

```console
$ layerfs project hide-path shop/api /x.txt
{"ok":true}
```

### project.doctor

```text
layerfs project doctor <store>/<project> [--progress]
layerfs.project.doctor("<store>/<project>")
```

Check its record, Store listing and manifest.

The [finding contract](../../control/doctor/findings.md) defines status, rollup, evidence and
remedies. `--detail` includes all checked nodes. In the CLI, `--fail-on`
sets which finding status exits 1.

Source: [`project.doctor`](../../../../api/crates/layerfs-api/src/families/project/doctor.rs).

## Family errors

Every `project` call except `list`, `get` and `doctor` can also meet the
Store refusals: `NotFound` for the Store or project; `Busy` or `Unresolved`
while the Store's record holds another operation
([`intent.rs`](../../../../control/crates/layerfs-home/src/record/intent.rs)); `Unavailable`
when the Store's worker is not recorded or not reached, with `fix: layerfs
machine start <machine>`; nothing starts a machine
([`executor.rs`](../../../../control/crates/layerfs-store/src/admin/route/executor.rs)). The
catalog is in [errors and events](../calls/errors-and-events.md).

### project.verify

Audits the project’s history and the content of main and each live Branch. The physical layer reports `not_checked` with `reason: project_scope`.

```js
const report = await layerfs.project.verify("shop/web", {
  on_progress: console.log,
  signal: controller.signal,
});
```

The result and cancellation rules are in [data verification](../../../versioned/2.0.0/calls.md#data-verification).
Source: [`project.verify`](../../../../api/crates/layerfs-api/src/families/project/verify.rs).

## Related

- [SDK index](README.md), [calls](../calls/README.md).
- [Stores and projects](../../control/stores-and-projects/README.md): records, placement, leases.
- [Project Init](../../engine/project-init/README.md) and the [Init flow](../../flows/init.md).
- [branch family](branch.md), [commit family](commit.md): a project's history.
- [Doctors](../../control/doctor/README.md).
