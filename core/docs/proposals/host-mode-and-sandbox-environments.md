# Host mode and Sandbox environments

> **Status:** Proposal; target LayerFS 2.0.0; not a released contract.
> Written against `layerfs_v2_0_0` at `cdd3919aff` (2026-11-30); repository
> links resolve on that branch. Production LOC is from that commit's
> `tools/production_loc.py --files`.
> Implemented by the commits on `claude/host-mode-environments` that land
> with this file. Where the code differs from this text, the code and
> `docs/versioned/2.0.0` govern; this file keeps the design record.

Two changes to how Workspaces are placed:

- **Host mode.** A Workspace can be mounted straight on the host, with no
  `sandbox create` first.
- **Sandboxes become environments.** A Sandbox no longer belongs to a project
  or Branch. Its Workspaces say which project and Branch they hold, and a
  Sandbox can hold Workspaces of several projects and Stores.

Owner decisions are marked **decided** with their date. Everything else is a
proposal until the owner accepts it.

## 1. Decisions

| Id | Decision | Owner, date |
| --- | --- | --- |
| H-1 | **A Sandbox binds to no project or Branch.** Binding a project and Branch is its Workspaces' responsibility. | owner, 2026-11-30 |
| H-2 | **Two mount forms:** `workspace mount <project> <branch> --sandbox S` and `workspace mount <project> <branch> --host [--path P]`. Host mode needs no `sandbox create`. | owner, 2026-11-30 |
| H-3 | **The overlay stays as it is.** No read-only, no-commit or dry-run mode. A throwaway run is mount → exec → `workspace unmount --discard`. | owner, 2026-11-30 |
| H-4 | **`sandbox create` loses `--mount` and `--writeback`.** `--writeback` stays on `workspace mount`. | owner, 2026-11-30 |
| H-5 | **A host daemon ends itself after an idle grace period** (60 s with no bound Workspace), under the environment's guard (§4). This amends #535 D11 ("machine lifecycle is manual") for host-mode daemons only; machines, workers and Sandbox daemons stay manual. | owner, 2026-11-30 |

## 2. Model

```text
Environment        Sandbox "agent-1"  (isolated)        host  (built in, always there)
  │                made by sandbox create               never created or removed
  │
  ├─ Daemon         one per Store, started by the first mount from that Store
  │   │             the same layerfs-daemon binary in both kinds
  │   ├─ control connections   8 + 1 reserved      (internal)
  │   └─ Workspace slots       K                    (--workspaces K)
  │        └─ Workspace  project, Branch, its own overlay.sqlite
  │
  └─ Daemon for another Store ...
```

| Term | Meaning |
| --- | --- |
| Environment | Where commands run and Workspaces are mounted. A **Sandbox** (isolated, made by the user) or the **host** (no isolation, built in). It holds no project. |
| Daemon | One `layerfs-daemon` serving one Store inside one environment. Started when a mount needs that Store and no daemon of it is running there. |
| Workspace | One mounted Branch of one project, in one daemon. Unchanged: its own overlay file, Commit, opt-in writeback, `unmount --discard`. |

What does not change: the daemon binary, the overlay, Commit, writeback,
`workspace exec`/`cancel` and the Store's one-writer model.

A daemon opens exactly one Store (`DaemonStore` in its setup), and a Store can
hold several projects (`shop-pg/load` is project `load` in Store `shop-pg`).
The daemon already finds each mount's Branch by project name on its Store
reader ([`bind/run.rs`](../../../engine/crates/layerfs-store-service/src/workspace/bind/run.rs)),
so one daemon serving several projects of one Store needs no engine change
(not yet tested). One daemon serving several Stores would be a large engine
change and is not proposed (§11).

## 3. Calls

```text
CLI     layerfs sandbox create <name> [--machine M] [--image I] [--workspaces K]
Node    await layerfs.sandbox.create(name, { machine, image, workspaces })
Python  layerfs.sandbox.create(name, *, machine=None, image=None, workspaces=None)

CLI     layerfs workspace mount <project> <branch> (--sandbox S | --host [--path P]) [--name N] [--writeback]
Node    await layerfs.workspace.mount(project, branch, { sandbox, host, path, name, writeback })
Python  layerfs.workspace.mount(project, branch, *, sandbox=None, host=None, path=None, name=None, writeback=None)

CLI     layerfs machine update <machine> [...today's options] [--workspaces K]
Node    await layerfs.machine.update(machine, { ..., workspaces })
Python  layerfs.machine.update(machine, *, ..., workspaces=None)
```

**Handles.** A Workspace handle stays `<environment>:<name>`. `host` becomes a
reserved environment name, so host Workspaces are `host:<name>` and no
Sandbox may be called `host`. Workspace names are unique per environment, not
per daemon: every daemon of a Sandbox mounts under the same
`/layerfs/workspaces/`.

**Mount paths.**

| Kind | Path |
| --- | --- |
| Sandbox | `/layerfs/workspaces/<name>`, inside the Sandbox's own root (unchanged) |
| host, `--path P` | `P`: an existing empty directory the user owns |
| host, no `--path` | `<home>/sandbox/host/workspaces/<name>` |

`--path` reuses the existing `path` option kind with `.redact_path()`, so the
call log hides the folder as it already does for `file grep`.

**Refusals added or moved.** Every one is decided before any effect.

| Refusal | When |
| --- | --- |
| `InvalidInput` | both `--sandbox` and `--host`, or neither; `--path` without `--host`; `--path` not an empty directory the caller owns; `sandbox create host` |
| `Unsupported` | `--writeback` on a route that serves NFS (§7); `--host` on Windows, which builds no host machine |
| `Capacity` | every daemon of that Store in the environment holds K Workspaces (§5) |
| `Exists` | a Workspace of that name is mounted in the environment (unchanged) |

## 4. Daemons

**Placement.** A mount resolves its project to a Store, then takes the first
daemon of that Store in the environment with a free Workspace slot. If none is
running, it starts one. If the daemon is full, the mount is refused
`Capacity`. Filling one daemon before starting another keeps fewer processes
and shares the daemon's 64 MiB object cache among the Workspaces that read the
same committed files.

**Daemons per Store stay at one, internally.** A second daemon for the same
Store would only shrink what one crash loses. It is not a user setting; revisit
it if a crash's reach becomes a real problem (O-5).

**Starting a daemon.**

| | Sandbox | host |
| --- | --- | --- |
| Backend | `namespaces` (every Linux machine) | `process`: macOS today; Linux new, with FUSE |
| How | the helper enters the running Sandbox's namespaces and starts one daemon (new subcommand; today `init` starts the only daemon) | the [`spawn/`](../../../control/crates/layerfs-sandbox/src/spawn) launcher, in its own session so closing a terminal does not end it |
| Runs as | root in the Sandbox; commands as uid 501 | the user; commands as the same user |
| Kernel mount | FUSE inside the Sandbox's mount namespace | Linux: FUSE through `fusermount3`, without `allow_other`; macOS: NFS (unchanged) |
| glibc settings | `GLIBC_TUNABLES` arena and mmap threshold (today) | the same on Linux, on the daemon only; macOS uses no glibc |

**Ending a host daemon (decided, owner 2026-11-30).** A host daemon ends
itself after 60 s with no bound Workspace. That also gives back memory glibc
keeps after a peak, which `malloc_trim` would otherwise need an audited
`unsafe` module for.

- **Setup.** Control passes an optional `idle_exit { after_ms, guard }` in the
  daemon's setup, for the host environment only. `guard` is the environment's
  guard file (`sandbox/<name>/lock`, an exclusive `flock`), which placement and
  mount hold for their whole run.
- **When the timer fires,** the daemon tries that lock without waiting.
  - Lock busy: it waits another period.
  - Lock taken and still idle: it closes the Store, logs
    `LAYERFS_DAEMON_IDLE_EXIT`, and exits 0 holding the lock.
- **No race with a mount.** A mount never reaches a daemon on its way out,
  which would otherwise fail the call under the one-attempt rule.
- **Control's side.** A recorded host daemon whose process is gone and whose
  log has the marker has ended, not been lost. Control drops its entry, and
  Store in-use checks probe whether host daemons are alive.

Sandbox daemons have no idle exit for now. They end with `sandbox remove` or a
crash (O-2).

**A crash.** A daemon that dies loses every Workspace it holds, as today. Per
daemon, that is one Store's Workspaces in one environment, which is less than
today's whole Sandbox. Host Workspaces tend to live longer and hold people's
work. Reattaching a surviving overlay file after a crash is not proposed.

**Host-mode exposure.** Host mode isolates nothing, as the macOS `process`
backend does not today. Commands run as the user who owns the Store file and
`config/daemon.setup`. A stalled or dead daemon makes processes that touch its
folder hang or get `ENOTCONN`; a later daemon start clears each recorded mount
path with a lazy `fusermount3 -uz`. Indexers and `updatedb` walk host mounts
unless they skip them.

## 5. Workspace capacity and memory

`--workspaces K` is the only public setting. The daemon already takes K from
its setup (`DaemonLimits.namespaces`) and uses it for mount admission, overlay
slots and Store readers. Today the Sandbox launcher passes a fixed
[`WORKSPACES = 16`](../../../control/crates/layerfs-sandbox/src/lifecycle/serve.rs).

| | Sandbox | host |
| --- | --- | --- |
| Default K | 16 (unchanged) | higher, set from the measurement below |
| Set by | `sandbox create --workspaces K`, else the machine's default | `machine update <host machine> --workspaces K` |
| When full | `Capacity`; fix: mount in another Sandbox | `Capacity`; fix: raise K |

K is read when a daemon starts, and each daemon's record keeps the K it was
started with. A change applies to the next daemon that starts. The value comes
from the machine record, not an environment variable, so every caller starts
daemons the same way.

**Control connections stay internal.** A daemon admits 8 control connections
plus 1 reserved for its installer and for recovery (`count = connections + 1`
in [`startup/lifecycle.rs`](../../../engine/crates/layerfs-daemon/src/application/startup/lifecycle.rs)).
These are the squares on the dsh-layerfs Daemon card. Each mount, Commit,
unmount, status or `sandbox get` holds one while it runs. If a much larger K
makes calls queue for connections, LayerFS raises the count itself, for
example in step with K. Users never set it.

**What one Workspace costs in a daemon.**

| Part | Bound today | Grows with |
| --- | --- | --- |
| Shared object cache | 64 MiB fixed | nothing |
| Store reader per mounted Workspace (both kinds of Store) | 2 MiB page cache on SQLite | mounted Workspaces |
| Overlay connection per Workspace | 4 MiB pager | mounted Workspaces |
| FUSE receive loops | 2 per mount × (`max_write` + 4 KiB) | mounted Workspaces |
| Open files and kernel references | none (the one resident exception in AGENTS.md) | open files, inodes the kernel holds |
| Commit encoding | codec pool | concurrent Commits |
| Dirty pages, writeback mounts only | about 12 MB per mount, kernel memory | writeback mounts |

The numbers so far are busy ones: 8 Workspaces doing 800 Commits measured
287 MB RSS with the glibc settings and 373 MB without (branch
`claude/daemon-idle-memory`, unpushed; diagnostic). The idle cost of a mounted
Workspace has not been measured.

**Before host mode raises K far:**

1. **Measure idle memory** of a daemon at 16, 64 and 128 mounted Workspaces.
   That sets the host default for K.
2. **Decide whether idle mounts may give up their Store reader.** Every
   mounted Workspace holds its own reader connection, on both kinds of Store.
   On SQLite it opens at mount and closes at unmount. PostgreSQL's shared
   readers (`Store::with_shared_readers`, #64) only reuse a reader across
   mounts and keep up to `IDLE_READERS` (4) idle; a mounted Workspace still
   holds one ([`readers.rs`](../../../engine/crates/layerfs-store-service/src/workspace/bind/readers.rs)).
   Lending readers per request instead of per mount would make idle mounts
   hold no connection. That is a new design: first check what state a
   Workspace's read session keeps between requests. Until then, the reader
   cost grows with mounted Workspaces and the measurement in step 1 includes
   it.
3. **Paging for Workspace lists.** The `sandbox` call notes rely on "at most
   16 Workspaces" to have none.

A per-daemon memory budget may later sit beside K or replace it (O-4).
Cgroup memory limits are not proposed: the owner declined them for Sandboxes,
and a hard limit's OOM kill would lose every Workspace of the daemon.

## 6. Where overlay files live

Unchanged layout: `<run folder>/overlay/template.sqlite` and
`<namespace>.sqlite`, in a 0700 directory, made at mount and deleted at
terminal unmount. The overlay holds the Workspace's file data, so for host
mode the run root's place matters:

| Location | Use | Why |
| --- | --- | --- |
| `<home>/machine/<host machine>/run/` on local disk | **yes** | disk-backed and the user's own, as on macOS today; the existing run-root sweep cleans up after a crash |
| `/tmp` | no | often tmpfs, so a large write takes RAM; `systemd-tmpfiles` deletes old files there, which would remove a long-lived overlay |
| `$XDG_RUNTIME_DIR` (`/run/user/<uid>`) | no | tmpfs, removed when the user's last session ends |
| inside `--path` or any LayerFS mount | no | the overlay would sit in the filesystem it backs |
| NFS or another network filesystem | no | SQLite locking and speed |

By default overlays share the disk that holds the home's sqlite Stores, and
nothing reserves space, so a runaway write can fill the Stores' disk. A
setting that moves the run root (O-3) would have to refuse tmpfs and network
filesystems. Durability is unchanged: no `fsync`, nothing reserved ahead of
use, journal in memory.

## 7. Writeback by route

| Route | `--writeback` |
| --- | --- |
| Sandbox on any Linux machine (FUSE) | opt-in, as today |
| host on Linux (FUSE through `fusermount3`) | opt-in. Untested on unprivileged mounts; expected to work, since the writeback cache needs no privilege. Test before release. |
| host on macOS, and any Sandbox on `macos-host` (NFS) | refused `Unsupported` |

Today the daemon refuses writeback on NFS only after binding the Workspace,
then releases the bind. If the release fails, the answer names a Workspace
that has no handle, and the only fix is a forced `sandbox remove`. Host mode
has no Sandbox to remove. So `workspace mount` refuses `--writeback` itself,
before any effect, whenever the machine's profile names the `nfs` route. The
daemon's late refusal remains only for a FUSE kernel that does not offer the
writeback cache.

## 8. Records and Store use

| Record or check | Today | Proposed |
| --- | --- | --- |
| `sandbox/<name>/record.json` | names one project, one daemon | names its machine, image and K, and a list of daemons (Store, process identity, keys, K); no project |
| `workspace/<id>.json` | in its Sandbox's folder | also names its project, Store, daemon and, in host mode, its mount path |
| The host environment | does not exist | a built-in record `sandbox/host/`, made on first use and never removed, like the built-in machines |
| `store move`, `remove`, `disconnect` | refuse `InUse` while one of the Store's projects has a Sandbox | refuse `InUse` while any daemon has the Store open |
| Store lease | per Sandbox | per daemon |
| Folder scope | the Sandbox must belong to the scope's project | the Workspace's project must be the scope's project; `sandbox create` needs no scope check |
| `sandbox list`, `sandbox get` | project column | no project; each Workspace in `get` shows its project and Branch; `get` lists the daemons |

No backward compatibility is planned for 2.0 Sandbox records made before this
change: they are refused with a recreate message, as retired docker records
are today.

## 9. Source layout

Changed and new files only, so a bracketed folder total covers just the files
shown. Counted at `cdd3919aff` with `tools/production_loc.py --files`.

```diff
  layerfs-sandbox/src/                    [6728]  (partial: changed files only)
    users.rs                                 164   (a Store is in use while a daemon holds it)
    backend/                              [1287]
      dispatch.rs                            278   (start_daemon, matched over both backends)
      namespaces/                          [636]
        instance/                          [636]
          create.rs                          366   (makes the environment only: root, network, cgroup)
+         daemon.rs                            —   new: start one Store's daemon in a running Sandbox
          spec.rs                            270   (daemon spec split from the environment's)
      process/                             [373]
        instance/                          [133]
          create.rs                          133   (makes the run folder only)
+         daemon.rs                            —   new: spawn one Store's daemon (FUSE on Linux, NFS on macOS)
+       linux/                                 —   new: Linux host mode, same layout as macos/
+         confined.rs                          —   new
+         mount_table.rs                       —   new: mountinfo (cond.: reuse namespaces/linux if it fits)
+         mounts.rs                            —   new: fusermount3 -u, and -uz for a dead daemon
        macos/                             [240]  (unchanged; shown for the matching layout)
          confined.rs                         65
          mount_table.rs                     136
          mounts.rs                           39
    bin/                                   [200]
      layerfs-sandbox-helper/              [200]
        main.rs                               48   (adds the `daemon` subcommand)
+       daemon.rs                              —   new: enter the Sandbox's namespaces, start a daemon
        init.rs                              152   (no longer starts a daemon)
    lifecycle/                            [1533]
      create.rs                              262   (no project; makes the environment only)
      launch.rs                              363   (launches one Store's daemon into an environment)
      remove.rs                              461   (stops every daemon of the environment)
      serve.rs                               447   (K from the record; 16 stays the default)
    record/                               [1958]
+     built_ins.rs                             —   new: the `host` environment, never created or removed
      daemon.rs                              389   (one record per Store daemon)
      discovery.rs                           336   (Workspaces found per daemon)
      reopen.rs                              333   (reopens each daemon by its record)
      sandbox.rs                             435   (no project; K; its daemons)
      sweep.rs                               343   (also clears recorded host mount paths)
      workspace.rs                           122   (names its daemon and mount path)
    route/                                 [935]
+     place.rs                                 —   new: pick the Store's daemon with room, else start one
      daemon/                              [352]
        channel/                           [352]
          pool.rs                            352   (one connection pool per daemon)
      machine/                             [583]
        send.rs                              583   (adds the host operation that starts a daemon)
    spawn/                                 [121]
      daemon.rs                              121   (own session; glibc settings on Linux)
    status/                                [530]
      capacity.rs                             92   (capacity per daemon, from K)
      get.rs                                 211   (lists the environment's daemons)
      stats.rs                               227   (group bound from K instead of a fixed 256)
```

```diff
  layerfs-workspace/src/                  [1124]  (partial)
    answers.rs                               189   (host handles `host:<name>` and their path)
    list.rs                                  282   (paging; lists per daemon)
    machine/                               [566]
      serve.rs                               566   (mount <project> <branch> --sandbox S | --host [--path P])
    route/                                  [87]
      dispatch.rs                             87   (sends a handle to its daemon)
```

```diff
  layerfs-home/src/                        [158]  (partial)
    names.rs                                 158   (reserves `host`; parses `host:<name>`)
```

```diff
  layerfs-machine/src/                     [318]  (partial)
    update.rs                                116   (adds --workspaces)
    record/                                [202]
      machine.rs                             202   (keeps the machine's default K)
```

```diff
  layerfs-inspect/src/                     [482]  (partial)
    sandbox/                               [482]
      doctor.rs                              482   (checks each daemon)
```

The CLI is generated from each call's declaration in `layerfs-api`, so the
command-line changes are mostly there:

```diff
  layerfs-api/src/                        [1485]  (partial: dispatch/ and families/)
    dispatch/                             [1090]
      guide.rs                               759   (help words for --host, --path, --workspaces; drops --mount, --writeback on create)
      guard/                               [331]
        platform_policy.rs                    93   (a mount with no Sandbox takes its policy from the host machine)
        scope.rs                             238   (folder scope checks the Workspace's project)
    families/                              [395]
      machine/                              [58]
        update.rs                             58   (opt("workspaces"))
      sandbox/                             [237]
        create.rs                            116   (no project positional; opt("workspaces"); drops mount and writeback)
        list.rs                              121   (no project column)
      workspace/                           [100]
        list.rs                               55   (paging)
        mount.rs                              45   (a("project"), a("branch"); opt sandbox, host, path; refusals of §3 and §7)
```

```diff
  layerfs-cli/src/                          [89]  (partial)
    usage_words.rs                            89   (adds `workspaces` → K)
```

Engine changes are small and each is a step of its own. The reader change
depends on the study in §5 step 2; if it goes ahead, it lands here:

```diff
  layerfs-store-service/src/               [822]  (partial)
    store/                                 [411]
      open.rs                                411   (only if §5 step 2 goes ahead: SQLite opens shared readers)
    workspace/                             [411]
      bind/                                [411]
        readers.rs                           411   (only if §5 step 2 goes ahead: lend readers per request)
```

```diff
  layerfs-daemon/src/                      [183]  (partial)
    application/                           [183]
      startup/                             [183]
        serving.rs                           183   (starts the idle timer when idle_exit is set)
+       idle.rs                                —   new: idle_exit timer, guard lock, clean exit (H-5)
```

Not counted as production code but changed: the SDK typings
`api/node/src/index.d.ts`, `api/python/src/layerfs/_client.pyi` and `aio.pyi`.
Folder sizes stay within the layout rules: `record/` grows to 10 files,
`route/` to 3 loose files, the helper to 6 files and each `instance/` to
5–7 files.

## 10. Checks

New tests, each in its crate's `tests/<area>/`:

- Two Stores' daemons in one Sandbox; a mount from each; commands in one
  Workspace see the other's mount; a crash of one daemon leaves the other's
  Workspaces mounted.
- Several projects of one Store in one daemon.
- Placement: fill one daemon, `Capacity` at K, a K set at `sandbox create`
  and one from the machine.
- Linux host mode as an unprivileged user: mount at `--path`, exec, Commit,
  unmount; a killed daemon's mount cleared by the next start; writeback on and
  off.
- macOS host: `--host --writeback` refused before any effect.
- `store remove` refused while a daemon holds the Store, in both kinds.
- Idle ending racing a mount: the mount is served or the daemon has ended,
  never a failed call.

Every test command has a wall timeout of at most 120 s. Measurements follow
the measurement workflow: the idle-memory run (§5) is diagnostic until its
cache and setup state are declared.

## 11. Rejected alternatives

| Alternative | Why not |
| --- | --- |
| A writable mount with no overlay ("FUSE only") | The overlay is the writable filesystem: names, deletions, hard links, renames and open-but-deleted files live there, and every lookup goes through it. Without it, writes need another engine (1,000–3,000 lines by an earlier estimate) for no speed gain over writeback. |
| A read-only or no-commit mount | A read-only view still uses an empty overlay, so it saves little and breaks most commands. A no-commit flag only adds a guarantee to `unmount --discard`. Dropped by H-3. |
| One daemon per Workspace | Each mount would pay a daemon start, a Store open and a template build. The object cache would not be shared, and concurrent Commits would contend across processes instead of in the one admission queue. |
| One daemon serving several Stores | The daemon's Store service, readers, writer and install manifest all assume one Store. |
| Public `--daemons-per-store` and `--connections` | Tuning a user should not need to reason about; LayerFS keeps them internal. |
| One microVM per Sandbox | All processes opening a SQLite Store must share one Linux kernel, so a Store's Workspaces must share a machine. A microVM fits as a machine platform, not per Sandbox. |

## 12. Open questions

| Id | Question | Recommendation |
| --- | --- | --- |
| O-1 | ~~Who ends an idle host daemon?~~ | **Decided (owner, 2026-11-30):** the daemon itself, after 60 s idle, under the environment's guard (§4). |
| O-2 | Do idle daemons in a Sandbox end too, or stay until `sandbox remove`? | Stay for now; the same `idle_exit` can be turned on for Sandboxes later. |
| O-3 | A setting to move host run folders, for example `LAYERFS_RUN_DIR`? | Only if overlays and Stores must be on different disks; refuse tmpfs and network filesystems. |
| O-4 | Should a per-daemon memory budget replace K or sit beside it? | Decide after the idle-memory measurement. |
| O-5 | More than one daemon per Store? | Not now; revisit if one crash's reach becomes a problem. |
| O-6 | Keep `sandbox create --machine macos-host`, now that host mode exists there? | Keep: a named host environment gives separate daemons and `HOME`. |
| O-7 | Default host `--path` folder: `<home>/sandbox/host/workspaces/<name>`, or one per project? | The single folder; `--path` covers the rest. |

The dsh-layerfs UI follows separately: the Daemon card and the "n mounted /
slots" line become per daemon, and Sandbox pages lose their project.
