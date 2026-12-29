# Daemon

> **Status:** Current architecture guide for LayerFS 2.0.0; maintained with the source.

The Workspace daemon process: it opens the global Store, owns every mounted Workspace's overlay and kernel serving, and answers control calls over the bridge.

| | |
| --- | --- |
| Layer | [Engine](../README.md) |
| Crates | `layerfs-daemon`, `layerfs-service` |
| Source | [Windows entry](../../../../engine/crates/layerfs-service/src/main.rs), [`application/`](../../../../engine/crates/layerfs-daemon/src/application), [Unix entry](../../../../engine/crates/layerfs-daemon/src/bin), [`workspace/`](../../../../engine/crates/layerfs-daemon/src/workspace), [`operator/`](../../../../engine/crates/layerfs-daemon/src/operator), [`src/`](../../../../engine/crates/layerfs-daemon/src), [`receive.rs`](../../../../engine/crates/layerfs-daemon/src/install/receive.rs), [`telemetry.rs`](../../../../engine/crates/layerfs-daemon/src/telemetry.rs) |
| Uses | [Bridge](../bridge/README.md), [Store](../store/README.md), [Store calls](../store-calls/README.md), [Overlay](../overlay/README.md), [Workspace](../workspace/README.md), [Commit](../commit/README.md), [Kernel routes](../kernel-routes/README.md), [Core: Telemetry](../../core/telemetry/README.md) |
| Used by | [Control: Sandboxes](../../control/sandboxes/README.md) (launches it, holds the controller key), [Control: Doctor](../../control/doctor/README.md) |
| Flows | [A Workspace session](../../flows/workspace.md), [A Commit](../../flows/commit.md), [Project Init](../../flows/init.md) |

## Picture

```text
 controller (control_peer key)                commands in the Sandbox
   | TCP + Noise KK (Bridge)                    | ordinary file calls
   v                                            v
 +--------------------------- layerfs-daemon ----------------------------+
 | listener -> slots[connections] + 1 reserved -> one worker thread each |
 |   full? AdmissionNotice | idle reap | request deadline | recovery     |
 |   accept fails (EMFILE ...): one line, 50 ms, then accept again       |
 |   first record: Install(StoreManifest) | Control(Call)               |
 |                                                                       |
 | Application: DaemonPhase, Store open or one-time install,             |
 |              retained connection failures (ring of 64, 1 h)           |
 |      |                                                                |
 |      v                                                                |
 | Service: registry WorkspaceId -> Entry             (Control calls)    |
 |   Mount, Attach, Commit, Status, Unmount, ForceUnmount, backend.*     |
 |      |                 |                       |                      |
 |      v                 v                       v                      |
 |  Store (global,    Owner: overlay           FUSE KernelServing (Linux)|
 |  opened direct)    template + one           or NFS ExportServing      |
 |                    file per Workspace       -> FilesystemPort         |
 +-----------------------------------------------------------------------+
```

## What it does

### Startup

Linux and macOS run the existing `layerfs-daemon` entry below. Windows uses
the [foreground entry](#windows-foreground-startup) and the same runtime.

```text
layerfs-daemon --config <file> [--new-session]
layerfs-daemon --flush-volume <dir>     flush one volume and end (below)
  0 setsid              only with --new-session
  1 secure_process      umask 077; Linux: not dumpable; macOS: RLIMIT_CORE 0
  2 config::read        protected file -> DaemonSetup (Bridge)
  3 bind listen address
  4 Application::start  overlay template, instance key, Store, serving
  5 stdout: LAYERFS_DAEMON_LISTEN <addr>
    idle::watch         only with idle_exit (host mode)
    heap::watch         only where TRIMS (Linux, glibc)
  6 Application::serve  accept loop; a passing accept failure: log, 50 ms
```

| Behaviour | Detail | Source |
| --- | --- | --- |
| Takes one argument and one flag | `--config <protected-file>`, then optionally `--new-session` (`layerfs_daemon::application::NEW_SESSION`): one `setsid()` before anything else, so a daemon started from a terminal (host mode) outlives it; a process-group leader is refused `EPERM` and the daemon does not start. Without the flag it stays in its launcher's session. argv and env carry no key and no command ("no launcher or shell command mode"). `--flush-volume <dir>` instead starts no daemon: it flushes the volume mounted at `<dir>` and ends. On macOS the daemon runs itself so for the write-back before a status and a normal unmount, since a child can be ended at a deadline ([control calls](control-calls.md)) | [`startup/cli.rs`](../../../../engine/crates/layerfs-daemon/src/application/startup/cli.rs) |
| Checks the config | Opened `O_NOFOLLOW`; regular file owned by the daemon user, no group/other bits, private directory; at most 8 192 bytes; one `DaemonSetup` record | [`startup/config.rs`](../../../../engine/crates/layerfs-daemon/src/application/startup/config.rs) |
| Separates identities and paths | `command_uid` differs from the daemon uid (except on NFS; on `fuse-user` `command_uid`/`command_gid` must equal the daemon's, `fuse-user route: commands must run as the daemon's own identity`); Store, overlay and config sit outside the mount home in private `0700` directories (failing with `private directory ownership/mode/type at <path>: …` and a `chmod 700` hint on mode errors); the Store is not the overlay file; `serial_low_water` below `SERIAL_REFILL` | [`startup/config.rs`](../../../../engine/crates/layerfs-daemon/src/application/startup/config.rs) |
| Chooses the route | `fuse`, `fuse-user` (an ordinary user's FUSE mounts through `fusermount3`, host mode) or `nfs`; macOS accepts only `nfs` | [`startup/serving.rs`](../../../../engine/crates/layerfs-daemon/src/application/startup/serving.rs) |
| Starts the overlay owner | Creates and closes the overlay template (`pager_kib`, `namespaces`); every later start failure is `AfterOverlay`, keeping the owner | [`startup/lifecycle.rs`](../../../../engine/crates/layerfs-daemon/src/application/startup/lifecycle.rs), [Overlay](../overlay/README.md) |
| Takes a fresh incarnation | `generate_keypair()`; the public half is `DaemonStatus.instance` | [`startup/lifecycle.rs`](../../../../engine/crates/layerfs-daemon/src/application/startup/lifecycle.rs) |
| Opens the Store | An installed SQLite file with the `Normal` profile, or PostgreSQL; `Sqlite { install: None }` waits for an install | [`startup/lifecycle.rs`](../../../../engine/crates/layerfs-daemon/src/application/startup/lifecycle.rs), [`Cargo.toml`](../../../../engine/crates/layerfs-daemon/Cargo.toml) |
| Starts FUSE serving (Linux) | `/dev/fuse` to `0600` (not on `fuse-user`, which never opens it), checks the mount home (traversable by others only when commands run as another identity), mounts a private `fusectl` tree for abort controls at `fusectl/` beside the overlay's folder (a Sandbox's `/layerfs/daemon/fusectl`); if that fails, writes `LAYERFS_DAEMON_ABORT_UNBOUND` and starts without forced unmount | [`startup/serving.rs`](../../../../engine/crates/layerfs-daemon/src/application/startup/serving.rs) |
| Starts NFS serving | `ExportServing`; deletes its own leftover `appledouble` folder in the daemon's directory (beside `overlay/`), the AppleDouble companions' disposable scratch area (directories `0700`, files `0600`, no fsync, no space reserved ahead), in one `LAYERFS_NFS_RECLAIM` line. It touches nothing under the mount home, which several daemons may share (D5): client mounts and folders of a daemon that ended are cleared by its launcher, which recorded them; helper overrides `LAYERFS_NFS_MOUNT` (it must mount `127.0.0.1:{export}`, [the export's own path](../kernel-routes/nfs.md#who-can-reach-an-export)), `_UNMOUNT`, `_FORCE`, `_FLUSH` | [`startup/serving.rs`](../../../../engine/crates/layerfs-daemon/src/application/startup/serving.rs), [`export.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/export.rs) |

### Idle ending

Opt-in, for host mode only: `DaemonSetup::idle_exit = Some(IdleExit {
after_ms, guard })`. Without it the daemon never ends by itself.

```text
ControlReady, a Workspace held
  -> the watcher sleeps on the registry's change counter, no timer
ControlReady, registry empty (no bound Workspace, no bind in flight)
  -> quiet period after_ms; any admission or departure restarts it
  -> flock(guard, LOCK_EX | LOCK_NB), guard opened read-only, never created
       not taken   -> the period starts again (first refusal logged once:
                      LAYERFS_DAEMON_IDLE_GUARD <cause>)
       taken       -> under the startup state's lock: still ControlReady,
                      and Service::close_if_idle(seen): under the registry's
                      lock, empty and unchanged since the period began?
                        no  -> unlock, the period starts again
                        yes -> the Service is marked ending (every later
                               bind refused Busy mount:ending before any
                               Store effect), leaves the state, close_bound()
                               (as a normal stop), stderr
                               LAYERFS_DAEMON_IDLE_EXIT, exit 0 holding the
                               guard (released with the process)
```

| Behaviour | Detail | Source |
| --- | --- | --- |
| What counts as idle | `Service::workspaces() == 0`: the registry holds no `Binding` or `Bound` entry; a daemon that is not ControlReady never ends by itself | [`startup/idle.rs`](../../../../engine/crates/layerfs-daemon/src/application/startup/idle.rs), [`registry.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/registry.rs) |
| What restarts the period | `Changes`, a counter moved after each registry admission (`Mount`, `MountNamed`, placed forms), withdrawn bind and departure (Close, `close_bound`) | [`registry.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/registry.rs), [`route/dispatch.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/route/dispatch.rs), [`teardown/normal.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/teardown/normal.rs) |
| A bind racing the ending | The decision and every bind admission take the registry's entries lock: a bind admitted first keeps the Service open; a bind after the decision, even through a `Service` a connection cloned earlier, is refused `Busy` at `mount:ending` ("start another") before any overlay file or Store effect | [`registry.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/registry.rs), [`route/dispatch.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/route/dispatch.rs) |
| The guard | The launcher's environment guard, which it holds exclusively across placement and mount; the daemon reads and writes no launcher record | [`startup/idle.rs`](../../../../engine/crates/layerfs-daemon/src/application/startup/idle.rs) |
| The marker | `LAYERFS_DAEMON_IDLE_EXIT` (`layerfs_protocol::provision::daemon_setup::IDLE_EXIT_MARKER`, re-exported as `layerfs_daemon::application::IDLE_EXIT`, so a launcher reads it without depending on the daemon), one stderr line, then exit status 0; a crash writes neither | [`startup/idle.rs`](../../../../engine/crates/layerfs-daemon/src/application/startup/idle.rs) |

### Giving memory back

glibc keeps freed memory in the arena that held it, and the daemon's
connection and Commit threads spread a large Commit's buffers over every
arena ([allocator limits](../../control/sandboxes/backends.md): one per
processor), so an idle daemon stayed at the peak of its largest Commit
(layerfs-project#352: 780 MiB idle against 30 MiB fresh). The daemon
process gives it back once quiet:

```text
Commit answered (or its answer failed), Unmount, ForceUnmount,
a pause of 1 s in the fetches behind the reads
  -> Quiet::note(): a counter moved, the answer is not delayed
layerfs-trim (one thread, started by the daemon process where TRIMS)
  -> sleeps on the counter, no timer
  -> it moved: wait until it stays still for QUIET (2 s),
     or LONGEST (10 s) passed since it first moved
  -> layerfs_os::process::trim(): malloc_trim(0), every arena's whole
     free pages back to the kernel; then sleep on the counter again
```

| Behaviour | Detail | Source |
| --- | --- | --- |
| What is noted | A `Commit`, `Unmount` or `ForceUnmount` call (also inside `Observed`), after its answer, whether or not the answer was written. A pause of the reads (layerfs-project#413): each thread that fetches behind the reads says once that it had nothing to fetch for 1 s (`Store::on_read_pause`, set by the one constructor of every daemon path). Random reads and files the first 2 MiB cover start no such fetch, so they are never noted | [`connection/workers.rs`](../../../../engine/crates/layerfs-daemon/src/application/connection/workers.rs) (`frees_memory`), [`startup/serving.rs`](../../../../engine/crates/layerfs-daemon/src/application/startup/serving.rs) |
| When it trims | Once per burst: after `QUIET` with no note, or `LONGEST` after the burst's first note. Notes less than `QUIET` apart trim at most once per 10 s; notes further apart trim after each one | [`process/heap.rs`](../../../../engine/crates/layerfs-os/src/process/heap.rs) |
| Where | Only in the daemon process (`cli::run`) and a machine's worker ([Workers](../../control/machines/workers-and-reach.md#giving-memory-back)), and only where `layerfs_os::process::TRIMS` (Linux with glibc); an in-process `Application` notes but never trims. Elsewhere `trim()` does nothing. A watcher thread the OS refuses to start is one stderr line (`layerfs-daemon: heap trim watcher not started: <error>`); the daemon serves on and keeps what it freed | [`startup/cli.rs`](../../../../engine/crates/layerfs-daemon/src/application/startup/cli.rs), [`process/trim.rs`](../../../../engine/crates/layerfs-os/src/process/trim.rs) |
| Cost | The trim takes each arena's lock in turn for that arena's walk alone, so a thread allocating meanwhile waits at most for one arena's walk; the whole trim took 11 to 21 ms in ten trims after eight 24 MiB Commits each, as `tests/standalone/idle_memory.rs`, which makes four now, printed on 14 processors with the daemon's allocator settings (#1269). A page given back is a page fault when used again. `malloc_trim` is in every glibc since 2.8; nothing newer is linked | [`process/trim.rs`](../../../../engine/crates/layerfs-os/src/process/trim.rs) |

### Phases and Hello

```text
   start with Store                        start without Store
          |                                        |
          v                                        v
    ControlReady <-- Installed reply ------- InstallPending
          ^                                        | Install record
          +-- failure after final ack -------- Installing
                                                   | other failure
                                                   v
                                                Retained
```

| `DaemonPhase` | Ordinary control | Source |
| --- | --- | --- |
| `InstallPending`, `Installing` | `Busy` "Store control Service not ready"; a second installer is `Refused(Request, Exists)` | [`connection/workers.rs`](../../../../engine/crates/layerfs-daemon/src/application/connection/workers.rs), [`startup/install.rs`](../../../../engine/crates/layerfs-daemon/src/application/startup/install.rs) |
| `Retained` | `Unknown` "original Store startup custody retained" | [`connection/workers.rs`](../../../../engine/crates/layerfs-daemon/src/application/connection/workers.rs) |
| `ControlReady` | `Service::execute_control` | same |
| `Recovery` | Not a phase of the daemon but `ControlReady` as a `Hello` on the reserved slot answers it: the connection serves one recovery request and is then closed ([Connections](#connections)) | [`startup/lifecycle.rs`](../../../../engine/crates/layerfs-daemon/src/application/startup/lifecycle.rs) (`hello`) |

`Hello` returns `DaemonStatus`; `expected_instance` refuses another
incarnation; `wait_for_store` blocks on a condition variable until the phase
leaves `InstallPending`/`Installing` (a readiness wait, not a retry). Hello
never claims a kernel mount; that is `Attach`
([`startup/lifecycle.rs`](../../../../engine/crates/layerfs-daemon/src/application/startup/lifecycle.rs)).

`DaemonStatus.store_session` (layerfs-project#227 D11) says whether the daemon
can use its Store, from facts it already holds: Hello sends no Store call and
settles nothing
([`startup/session.rs`](../../../../engine/crates/layerfs-daemon/src/application/startup/session.rs)).
The startup rows are read under the Application state lock; the service's
reader and custody rows are read after it is released, because a reader lock
can wait on a Workspace close that waits on a Store read, and the state lock
(which every control operation takes) must never wait on Store I/O.
The first row that holds decides:

| `StoreSession` (wire byte) | When | Read from |
| --- | --- | --- |
| `NotOpen` (1) | `InstallPending` or `Installing`; `Retained` after a definite install failure | the phase |
| `Uncertain` (4) | `Retained` after an install whose outcome is unknown (`RefusalKind::Unknown`) | `InstallFailure::refusal` |
| `Stale` (5) | `ControlReady`, and a control operation of this daemon met `StaleStore` (including nested Workspace and owner errors, a failed observation retained with a successful reply, or an SDK refusal coded `StaleStore`). Kept until the daemon ends: its session never moves to the Store's new generation | `SessionFacts::note` in `control_operation` |
| `Quarantined` (3) | `ControlReady`, and a Store read session holds the cause of an outcome it could not settle, or the read set is poisoned (`Store::read_work`: `quarantined`, `poisoned`) | [`bind/readers.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/bind/readers.rs) |
| `Uncertain` (4) | `ControlReady`, and a bound Workspace is `Uncertain` while its kernel is not `Attaching` or `Retained` (a Commit or close whose Store outcome is unknown keeps custody), or the registry is poisoned | `Service::store_custody_uncertain` ([`status/doctor.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/status/doctor.rs)) |
| `Open` (2) | `ControlReady` otherwise | |
| `Unknown` (0) | never sent by this daemon; what a host reads from an older daemon | [`hello.rs`](../../../../engine/crates/layerfs-protocol/src/daemon/hello.rs) |

Not observed: the PostgreSQL writer session's own quarantine. It reopens at
its next call (`enable_reopen`); a reopen that fails answers that call, and
a moved generation then shows as `Stale`.

Compatibility: the value is one byte after the Store version, the last
field of the answer. A host reads an answer that ends before it (an older
daemon) as `Unknown`. The decoder also accepts an explicit zero as
`Unknown`, and refuses a byte above 5. An older host reads a
newer daemon's answer as one trailing byte too many and refuses the whole
Hello (`trailing control bytes`), as every control record refuses trailing
bytes. In a shared Sandbox, any authorized caller reusing a daemon is part
of that daemon's deployment. Upgrade the callers and the shared daemon as
one group. Quiesce the Sandbox and move all participating older callers off
it before replacing the daemon. A caller upgrade alone can still read a
running older daemon, with `Unknown` for this field. The wire magic is
unchanged, so older callers diagnose the incompatible direction only when
decoding Hello. Mixed-version sharing across this boundary requires a wire
compatibility decision.

### Connections

| Behaviour | Detail | Source |
| --- | --- | --- |
| Slots | `connections` pool slots plus `RESERVED_SLOTS` = 1; each admitted socket gets thread `layerfs-control-<slot>` | [`startup/lifecycle.rs`](../../../../engine/crates/layerfs-daemon/src/application/startup/lifecycle.rs), [`connection/workers.rs`](../../../../engine/crates/layerfs-daemon/src/application/connection/workers.rs) |
| Reserved slot | Before `ControlReady`: the one installer. After: a recovery connection, used only when the pool is full; it serves one `Status`, `Unmount`, `backend.daemon.connection_failures` or `backend.daemon.reclaim`, then closes; anything else is `Capacity`. Its `Hello` answers `Recovery` instead of `ControlReady`, so a caller knows before it sends a request that this connection ends after one | [`startup/lifecycle.rs`](../../../../engine/crates/layerfs-daemon/src/application/startup/lifecycle.rs) (`recovery_request`) |
| Pool full | Reap idle slots, try the reserved slot; still none: write one `AdmissionNotice` (`Starting` before ready, else `NoPoolSlot`) and close | [`connection/workers.rs`](../../../../engine/crates/layerfs-daemon/src/application/connection/workers.rs), [Bridge](../bridge/README.md) |
| Accept failure | `EMFILE`, `ENFILE`, `ENOBUFS`, `ENOMEM`, `ECONNABORTED` and `EINTR` say nothing about the listener: one stderr line `layerfs-daemon: accept failed (<kind>: <error>); still serving`, a 50 ms pause, the next `accept`. At most one line of a kind in 10 s, and the next line of it says how many went unlogged. Nothing was received, so nothing is retried. Any other error (`EBADF`, `EINVAL`, `ENOTSOCK`: the listener is not one) is logged as `layerfs-daemon: accept failed (<error>); the listener is unusable, the daemon stops` and ends `serve`, so the daemon exits | [`connection/accept.rs`](../../../../engine/crates/layerfs-daemon/src/application/connection/accept.rs), [`connection/workers.rs`](../../../../engine/crates/layerfs-daemon/src/application/connection/workers.rs) |
| Idle reap | A pool slot parked in `receive()` for `idle_ttl_ms` is freed, its worker detached and its socket fenced, only under admission pressure. After decoding, the worker must still own its slot generation to enter InFlight. A stale worker exits before dispatch and cannot start another call | [`connection/slots.rs`](../../../../engine/crates/layerfs-daemon/src/application/connection/slots.rs) (`reap_idle`), [`startup/lifecycle.rs`](../../../../engine/crates/layerfs-daemon/src/application/startup/lifecycle.rs) (`State::detach`) |
| Request deadline | A pool request gets `request_deadline_ms` from its decode and is expired only when a later successful `accept` finds it still running: the sweep comes before that accept's own admission, pool full or not, and no timer runs while no connection arrives, so a request answered first keeps its answer. Expired: slot freed, worker detached, socket closed, record `Expired`; the caller's receive fails and it sees an unknown outcome (`Unavailable`, [Control: Sandboxes](../../control/sandboxes/README.md#limits-and-failures)). The detached worker still runs its request to the end, a [Commit](../commit/README.md#custody-and-settle) included, outside the pool bound. Reserved slots are never reaped or expired | [`connection/workers.rs`](../../../../engine/crates/layerfs-daemon/src/application/connection/workers.rs) (`serve`, `connection`), [`connection/slots.rs`](../../../../engine/crates/layerfs-daemon/src/application/connection/slots.rs) (`reap_expired`), [`startup/lifecycle.rs`](../../../../engine/crates/layerfs-daemon/src/application/startup/lifecycle.rs) (`State::detach`) |
| First record | The handshake wait covers the first record. Before dispatch, the daemon clears the receive and send waits on the two active streams. A separate close handle can only fence the connection | [`connection/workers.rs`](../../../../engine/crates/layerfs-daemon/src/application/connection/workers.rs) |
| Observed calls | The product sends one: the traced Commit of `workspace commit --detail`. Run once; numeric records (at most 64 of 4 096 bytes) go to stderr; a traced call also returns `Reply::Observed` with timing, SQL, delta, FUSE opcode and Commit telemetry. A Commit's records are section 15 (`commit_namespace`, ending in the whole-file chunk wall `file_chunk_ns`), section 16 (`commit_storage`) and section 40 (`commit_save`: the nine Save stages' calls and walls, the four hand-off walls, the selection profile and the Store calls the Save thread waited on), named by `tools/decode_observations.py`; its traced reply carries the same as `construction`, `storage` and `save`. Off-thread and producer walls overlap the Save thread's stages and never add to them | [`observed/records.rs`](../../../../engine/crates/layerfs-daemon/src/application/observed/records.rs), [`observed/schema.rs`](../../../../engine/crates/layerfs-daemon/src/application/observed/schema.rs), [`telemetry.rs`](../../../../engine/crates/layerfs-daemon/src/telemetry.rs), [`decode_observations.py`](../../../../tools/decode_observations.py) |
| Failure custody | A failed connection frees its slot at once. A channel or I/O failure before any decoded request is logged only; any other (decode error, uncertain refusal, failed reply, expiry, reclaim) is kept as a `RetainedFailure`: at most 64, each visible for 1 h, cause at most 512 bytes | [`connection/retained.rs`](../../../../engine/crates/layerfs-daemon/src/application/connection/retained.rs), [`startup/lifecycle.rs`](../../../../engine/crates/layerfs-daemon/src/application/startup/lifecycle.rs) (`disposition`) |
| Reclaim | `backend.daemon.reclaim { slot, generation }` detaches one worker, closes its socket and records `Reclaimed`; a vacant slot or a newer generation is `Invalid`. Reclaim leaves the Workspace alone. A worker installs a socket fence only while it holds that generation. Reclaim takes the matching fence before the slot is available for reuse and closes it outside both table locks | [`connection/workers.rs`](../../../../engine/crates/layerfs-daemon/src/application/connection/workers.rs) |
| Worker thread | The accept loop joins a worker only when its slot is admitted again after that worker released the slot itself. A slot taken from its worker (expired, reclaimed, idle-reaped) detaches the thread, so the loop never waits for one that a request or a Store/fence wait still holds. A thread that then ends by a panic is one line (`layerfs-daemon: control worker of slot <n> ended by a panic; its slot is free, serving continues`); a panic inside a connection is retained as its `Worker` failure. A thread the OS refuses to start closes its connection before any byte of a hello, frees its slot at once and is recorded as its `Worker` failure (`dropped before completion`); the daemon serves on, the same process. `CustodyGuard` settles any admitted Workspace out of `Committing`/`Attaching`/`Closing` (and `Leaving`/`ExportLeaving`) when a connection panics | [`connection/workers.rs`](../../../../engine/crates/layerfs-daemon/src/application/connection/workers.rs) (`serve`), [`startup/lifecycle.rs`](../../../../engine/crates/layerfs-daemon/src/application/startup/lifecycle.rs) (`State::detach`), [`registry.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/registry.rs) (`CustodyGuard`) |
| State lock | The slots, the retained failures, the startup phase and the socket fences sit behind `Table` locks. Every holder leaves its table whole wherever it can panic (a slot is taken or freed in one step, a record is pushed whole, a value is replaced before the old one is dropped), so a panic in one holder costs that holder alone: the next holder, the accept loop's or a control call's, takes the table as it is. No control call is refused and `serve` does not return for one; a failure reaches `Slots::finish` already classified, which leaves no `unreachable!` under the lock | [`table.rs`](../../../../engine/crates/layerfs-daemon/src/application/table.rs), [`connection/slots.rs`](../../../../engine/crates/layerfs-daemon/src/application/connection/slots.rs) |

### Operator methods

`Request::Sdk` reaches the daemon only for its own method table; every
other SDK name is `SdkRefused("UnknownMethod")`, because Store calls run in
the caller's process ([Store calls](../store-calls/README.md)).

| Method | Answer | Source |
| --- | --- | --- |
| `backend.daemon.connection_failures` | `CapacityModel`: slot counts by class and the retained-failure ring | [`connection/workers.rs`](../../../../engine/crates/layerfs-daemon/src/application/connection/workers.rs), [`capacity.rs`](../../../../engine/crates/layerfs-protocol/src/daemon/capacity.rs) |
| `backend.daemon.reclaim` | `{ outcome: "reclaimed" }` (see Connections) | [`connection/workers.rs`](../../../../engine/crates/layerfs-daemon/src/application/connection/workers.rs) |
| `backend.daemon.workspace.get_storage` | Overlay row counts from `Overlay::resources()`: `inodes`, `entries`, `payload`, `metadataRows`; no base walk | [`operator/list_changes.rs`](../../../../engine/crates/layerfs-daemon/src/operator/list_changes.rs) |
| `backend.daemon.workspace.list_changes` | One page of changed paths (`path`, `kind`, `markers`), `hasMore`, `nextPagePos`; walks base and live trees in bounded windows over one diagnostic base source, released once | [`operator/list_changes.rs`](../../../../engine/crates/layerfs-daemon/src/operator/list_changes.rs) |
| `sandbox.list_workspaces` | History from the Store plus one view per bound Workspace. With `history: false`, the Workspace views alone (`{ kind, version, workspaces }`): the project's stack is read once, outside the registry lock, and only the Workspaces bound to that project are copied and observed; one Branch record per Branch they are mounted on is read, and no Branch page, Layer, Commit or Store statistic | [`status/list.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/status/list.rs), [`operator/list_workspaces.rs`](../../../../engine/crates/layerfs-store-service/src/families/operator/list_workspaces.rs) `workspaces_for_stack` |
| `sandbox.doctor_workspaces` | A page of 32 registry facts taken with `try_lock`: no Store, SQL or overlay job; `Busy` while the registry is held. `stopped` is the cause of the failed request that stopped a FUSE mount, else null | [`status/doctor.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/status/doctor.rs) |

The `backend.daemon.workspace.*` calls select a Workspace by its mount
directory (`path`); only a `Ready` entry matches
([`status/observation.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/status/observation.rs)).

### Filesystem port

```text
kernel request (FUSE loop or NFS export)
  Mounted(Arc<BoundWorkspace>)::request(fence)
    -> FilesystemPort(RequestScope, Fence)        one per request
         fence checked only before an attempt
         call(job): one overlay job under the Workspace lock
         base(): a StoreOperation over pooled Store readers lent per demand,
                 made at the request's first Store read
```

| `RequestServices` method | Runs |
| --- | --- |
| `observe_visit`, `mutate_visit` | One kernel visit job: lookup/getattr, or a mutation with its reply custody |
| `directory_visit`, `publish_cookies`, `close_directory` | READDIR page, cookies, RELEASEDIR |
| `read_visit`, `close_file` | READ window, RELEASE |
| `base` | The immutable base view through pooled Store readers borrowed per demand |
| `recognize` | Compare written bytes with committed content to form `WriteClaims`; no SQL, outside the owner job |
| `forget`, `reserve_serial`, `reply_attempted` | `kernel_forget`; one inode serial (one early refill at low water); settle a reply ticket |

The fence is consulted only at owner admission, Store reader admission and
`reserve_serial`; an admitted job is always awaited. A failed Store read
ends that request alone (`BaseDemandFailed`). A refill refused `Busy` at
its one `BEGIN` reserved nothing and is not asked again. Source:
[`src/ports.rs`](../../../../engine/crates/layerfs-daemon/src/ports.rs);
the port contract is in [Kernel routes](../kernel-routes/README.md).

### Installs

| Phase | Daemon step | On failure | Source |
| --- | --- | --- | --- |
| Admission | Only in `InstallPending`; phase becomes `Installing` | Second installer `Refused(Request, Exists)` | [`startup/install.rs`](../../../../engine/crates/layerfs-daemon/src/application/startup/install.rs) |
| `Request` | Manifest is `Normal`, names the configured Store path, carries no `daemon_sqlite` | Protocol refusal | [`receive.rs`](../../../../engine/crates/layerfs-daemon/src/install/receive.rs) |
| `Claim` | `create_new` of the temporary name; target absent; send `Ready` | Claim name recorded before the attempt | [`receive.rs`](../../../../engine/crates/layerfs-daemon/src/install/receive.rs), [`file.rs`](../../../../engine/crates/layerfs-daemon/src/install/file.rs) |
| `Transfer` | Write each record until `bytes`; then `INSTALL_FINISH` | Partial file kept | [`receive.rs`](../../../../engine/crates/layerfs-daemon/src/install/receive.rs) |
| `Publish` | One `rename` to the Store path, no sync | — | same |
| `Open` | Open with the `Normal` profile; check the initial Branch and root | Opened Store kept in `InstallFailure` | same |
| `Reply` | `Installed(manifest + daemon_sqlite)`; build `Service`, phase `ControlReady` | Published and checked: still `ControlReady`; otherwise `Retained` | [`startup/install.rs`](../../../../engine/crates/layerfs-daemon/src/application/startup/install.rs) |

Every failure sends one `Refused(InstallRefusal)` unless the channel itself
failed; files are never removed automatically. `InstallWork` counts records,
writes, bytes, sync calls and the largest record
([`outcome.rs`](../../../../engine/crates/layerfs-daemon/src/install/outcome.rs)).
Durable execution is `NOT_RUN — disabled by owner until explicit
reauthorization`: the `Request` check refuses any non-`Normal` manifest
before the Durable sync branches in `install.rs` can run.

## Invariants

| Rule | Enforced by |
| --- | --- |
| The daemon launches and supervises no command; Sandbox or an external executor owns launch, streams, exit status and cancellation | [`startup/cli.rs`](../../../../engine/crates/layerfs-daemon/src/application/startup/cli.rs), [`lib.rs`](../../../../engine/crates/layerfs-daemon/src/lib.rs) |
| The daemon serves no Store calls: `Fork`, `History`, `Branches` are `Invalid`; off-table SDK methods are `UnknownMethod` | [`route/dispatch.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/route/dispatch.rs), [`operator/dispatch.rs`](../../../../engine/crates/layerfs-daemon/src/operator/dispatch.rs) |
| Commands run as a distinct non-root identity; daemon backing files stay outside the mount home | [`startup/config.rs`](../../../../engine/crates/layerfs-daemon/src/application/startup/config.rs), [`daemon_setup.rs`](../../../../engine/crates/layerfs-protocol/src/provision/daemon_setup.rs) |
| A Store install must be `Normal` | [`receive.rs`](../../../../engine/crates/layerfs-daemon/src/install/receive.rs) |
| No connection failure owns a slot; a stale or duplicate finish changes nothing | [`startup/lifecycle.rs`](../../../../engine/crates/layerfs-daemon/src/application/startup/lifecycle.rs) (`Slots::finish`) |
| An `accept` failure that leaves the listener usable ends neither the accept loop nor a connection, and no request is retried for it | [`connection/accept.rs`](../../../../engine/crates/layerfs-daemon/src/application/connection/accept.rs) (`passing`), [`connection/workers.rs`](../../../../engine/crates/layerfs-daemon/src/application/connection/workers.rs) (`serve`) |
| The accept loop joins only a worker that released its own slot; a slot taken from its worker detaches it | [`startup/lifecycle.rs`](../../../../engine/crates/layerfs-daemon/src/application/startup/lifecycle.rs) (`State::detach`), [`connection/workers.rs`](../../../../engine/crates/layerfs-daemon/src/application/connection/workers.rs) (`serve`) |
| A panic in one holder of a state table is recovered by the next holder; no control path answers a poisoned application state | [`table.rs`](../../../../engine/crates/layerfs-daemon/src/application/table.rs) |
| One attempt per operation; a stop after an effect keeps the exact owner and is reported, never retried or settled by a later read | [`teardown/kernel_detach.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/teardown/kernel_detach.rs), [`workspace/receipts.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/receipts.rs) |
| Whole operations run outside the registry mutex; admission checks and marks inside it | [`workspace/registry.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/registry.rs), [`route/dispatch.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/route/dispatch.rs) |

### Windows foreground startup

For a release candidate use a clean, verified source tree. In the build
environment set `LAYERFS_BUILD_COMMIT` to its full 40-digit commit ID and
`LAYERFS_BUILD_DIRTY` to `false`. A local modified build sets the latter
to `true`. Build both programs and their libraries with those same values.
The native controller refuses an unknown or different stamp.
Build the pair on Windows with
`cargo build --release --locked --workspace --bin layerfs --bin layerfs-service`.
Ship `layerfs.exe` and `layerfs-service.exe` together.
Keep the original pair available through the last verified unmount.
The [controller check](../../control/sandboxes/daemon-channel-and-exec.md)
uses the service executable beside the client process.

```mermaid
flowchart LR
  C[Private controller] -->|one setup on stdin| W[layerfs-service.exe]
  W -->|ready address| C
  C -->|authenticated control| A
  subgraph Process[Windows foreground process]
    W --> A[Shared daemon library]
    A --> N[NFSv3 loopback]
    A --> O[Workspace overlay]
  end
  A --> P[(Existing PostgreSQL or local NTFS SQLite Store)]
  K[Windows Client for NFS] --> N
```

The
[Windows package](../../../../engine/crates/layerfs-service/Cargo.toml)
links only the daemon library in production. It registers no system service
and adds no process or network hop. The library still owns the listener,
Workspace registry, NFS server, overlay and Commit lifecycle. A Windows
workspace build that also compiles the Unix binary gets a refusal under
that old name. Keep it out of the package.

The [foreground entry](../../../../engine/crates/layerfs-service/src/main.rs)
accepts only `--windows-nfs-stdin`. A trusted controller supplies one encoded
`DaemonSetup` on a private redirected stream and closes it. The Windows
entry waits up to five seconds for the bounded reader, including EOF.
It can accept at most 8,192 bytes, as for the Unix file. A stalled writer
gets no readiness line. The foreground process exits with a stage-only
error before decoding setup or opening a Store. The reader owns no other
resources and cannot start the daemon. Keep setup keys and database credentials
out of arguments, environment variables and logs. The entry refuses terminal
input and other flags. The library's [Windows startup function](../../../../engine/crates/layerfs-daemon/src/application/startup/windows.rs)
decodes and checks the record before binding. It refuses FUSE, installer
mode and any control address except `127.0.0.1:0`.

Without `idle_exit` this is the original foreground lifetime. The
[public Windows session](../../api/sdk/windows-nfs.md#setup-and-authority)
can opt in for an installed SQLite Store. The only accepted policy uses
1,000 ms and the empty regular sibling file named by appending `.guard`
to the state directory path. The controller creates it with a writer
handle that shares reads only. The service opens it for validation
without following a reparse point. No caller can supply another guard path.

The shared [idle watcher](../../../../engine/crates/layerfs-daemon/src/application/startup/idle.rs)
waits for a quiet registry with no Workspace or Bind in progress. On
Windows it then opens the guard read-only with sharing disabled. A
sharing violation keeps the service alive. Another error stops the
watcher with ownership unresolved. An exclusive open allows the same
registry and admission checks as on Unix under the startup lock. An
intervening Bind prevents exit. Only a successful idle close emits
`LAYERFS_DAEMON_IDLE_EXIT` on stderr and exits zero. Closing the owner
handle never requests a Commit, discard, forced unmount or file deletion.

Before accepting clients, a Windows foreground service with an installed
SQLite Store binds its fresh Hello instance to that Store handle once.
[Mount admission](../../../../engine/crates/layerfs-store-service/src/workspace/bind/run.rs)
records the instance in each mount's owner token. Neither a replacement
service nor a normal idle exit settles an old registration. See the
[explicit loss procedure](../store/sqlite.md#lost-windows-mount-registrations).

Supply a new empty folder on local NTFS with access restricted to the
launcher account and SYSTEM. The setup names `template.sqlite` in it and
a separate unused mount home. The caller owns those ACL and disk checks.
Keep the paths private and stable throughout startup. The service checks
the existing directory components on both local drive paths, refuses
reparse points and resolves existing names to detect overlapping paths
even through case and short-name aliases. It creates nothing in the
mount home, starts no Unix helper and does no sweep of another process's
files. A peer reset while awaiting acceptance ends only that connection.
The control listener logs temporary descriptor and buffer exhaustion
(`WSAEMFILE` and `WSAENOBUFS`) under the same rate limit and takes
the same pause as other transient accept failures. It keeps serving.
After receiving the first request under the handshake deadline, the
Windows control channel switches both streams to nonblocking mode.
A shutdown on a duplicate can leave a blocking receive parked. Workers
therefore check the shared close flag between readiness probes, including
a partial record or a final EOF wait. A WouldBlock advances no bytes.
Counters include every socket call. The record, nonce and send attempt
remain the same. Unix keeps blocking streams.

Supply an existing PostgreSQL Store or an installed
[local NTFS SQLite Store](../store/sqlite.md) with the Normal profile.
The latter requires the matching manifest, catalog authority and a
drive-absolute disk path. The service checks the file, sidecars and
separation from the overlay and mount directories before binding.
It pins the file through bootstrap. The regular opener retains its
own handle and checks under the writer lane. A startup error after
the overlay opens still requires retaining the directory.

The one `LAYERFS_DAEMON_LISTEN` line reports only the bound
control address. The controller authenticates and checks Hello before
binding a Workspace. The [process tests](../../../../engine/crates/layerfs-service/tests/windows_service.rs)
compare the Hello stamp and SHA-256 with the actual service executable.
It may request a direct endpoint or per-address loopback discovery. It
remains responsible for any system drive operations in its own logon.
See [Windows direct NFS](control-calls.md#windows-direct-nfs) and
[overlay retention](../overlay/README.md#database).

## Limits and failures

| Limit or failure | Value or error | Source |
| --- | --- | --- |
| Config record | 8 192 bytes | [`startup/config.rs`](../../../../engine/crates/layerfs-daemon/src/application/startup/config.rs) |
| Control connections | `connections` + 1 reserved; then an `AdmissionNotice` | [`connection/workers.rs`](../../../../engine/crates/layerfs-daemon/src/application/connection/workers.rs) |
| Request deadline | `request_deadline_ms` of the setup record ([Bridge](../bridge/README.md#daemon-setup)); a Sandbox provisions one hour (`REQUEST_DEADLINE_MS`), long enough that a Commit of a large target answers its caller; the cost is that a wedged request holds its pool slot up to an hour before a later accept expires it (`backend.daemon.reclaim` frees it sooner) | [`connection/workers.rs`](../../../../engine/crates/layerfs-daemon/src/application/connection/workers.rs), [`serve.rs`](../../../../control/crates/layerfs-sandbox/src/lifecycle/serve.rs) |
| An `accept` failure passed over | 50 ms pause (`PAUSE`); one stderr line of a kind per 10 s (`LOG_EVERY`) | [`connection/accept.rs`](../../../../engine/crates/layerfs-daemon/src/application/connection/accept.rs) |
| Retained connection failures | `LIMIT` 64, `TTL` 1 h, oldest dropped first | [`connection/retained.rs`](../../../../engine/crates/layerfs-daemon/src/application/connection/retained.rs) |
| Workspaces | `namespaces`; one more Mount is `Capacity`; a stopped maintenance failure also refuses Mount with `Capacity` | [`route/dispatch.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/route/dispatch.rs) |
| Mount admission and the registry | Mount reads the owner's retained maintenance failure while it holds the registry; the doctor's registry page answers `Busy` meanwhile | [`route/dispatch.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/route/dispatch.rs), [`status/doctor.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/status/doctor.rs) |
| Attach and drain observation | `READY_WAIT` 5 s, `DRAIN_WAIT` 5 s; expiry keeps owners `Retained` | [`startup/serving.rs`](../../../../engine/crates/layerfs-daemon/src/application/startup/serving.rs) |
| Platform | FUSE serving on Linux only; macOS serves NFS only | [`startup/serving.rs`](../../../../engine/crates/layerfs-daemon/src/application/startup/serving.rs) |
| Store kinds | SQLite and PostgreSQL, both always built | [`Cargo.toml`](../../../../engine/crates/layerfs-daemon/Cargo.toml) |

Per-call failures (refusal codes, `TeardownStage`, forced facts) are in [Control calls](control-calls.md).

## Demonstration

| Test or example | Command | Platform | Shows |
| --- | --- | --- | --- |
| [`daemon_slots.rs`](../../../../engine/crates/layerfs-daemon/tests/application/daemon_slots.rs) | `cargo +1.85.1 test --locked -p layerfs-daemon --test application daemon_slots` | macOS, Linux | The real daemon binary: undecodable records keep capacity, a full pool answers the capacity notice, a failure storm leaks no slot |
| [`daemon_slots.rs`](../../../../engine/crates/layerfs-daemon/tests/application/daemon_slots.rs) `thread_limit` | `cargo +1.85.1 test --locked -p layerfs-daemon --test application thread_limit` | Linux, non-root (`prlimit`; `NOT_RUN` elsewhere) | The real daemon denied every further thread through `RLIMIT_NPROC`: the connection closes before its hello, its slot is released, the refusal is one retained failure, and the same process answers once threads are admitted |
| [`lifetime.rs`](../../../../engine/crates/layerfs-daemon/tests/application/lifetime.rs) | `cargo +1.85.1 test --locked -p layerfs-daemon --test application lifetime` | macOS, Linux | The real daemon binary: `--new-session` leads its own session (a group leader does not start); an idle daemon ends after its quiet period with the marker and status 0, a held guard keeps it alive, a bind restarts the period, a bound Workspace leaves the watcher asleep (under half a CPU second in two) |
| [`idle_ending.rs`](../../../../engine/crates/layerfs-daemon/tests/workspace/idle_ending.rs) | `cargo +1.85.1 test --locked -p layerfs-daemon --test workspace idle_ending` | macOS, Linux | Both orders of a bind racing the idle decision: bind first keeps the Service open; decision first refuses later binds `Busy` `mount:ending` with no file made |
| [`accept_failures.rs`](../../../../engine/crates/layerfs-daemon/tests/application/accept_failures.rs) | `cargo +1.85.1 test --locked -p layerfs-daemon --test application accept_failures` | macOS, Linux | The real daemon binary under `RLIMIT_NOFILE` 97, else 98: its `accept` fails `EMFILE` while a Workspace is bound, one line is logged, the daemon stays up and answers control calls once descriptors are free; on macOS, where the daemon mounts the Workspace over NFS, the mount's committed and uncommitted content is whole |
| [`slot_state.rs`](../../../../engine/crates/layerfs-daemon/tests/application/slot_state.rs) | `cargo +1.85.1 test --locked -p layerfs-daemon --test application slot_state` | macOS, Linux | A retained failure owns no slot, stale finishes change nothing, the ring is bounded and timed, and a panicking holder leaves the state table whole for the next one |
| [`host_install.rs`](../../../../engine/crates/layerfs-daemon/tests/install/host_install.rs) | `cargo +1.85.1 test --locked -p layerfs-daemon --test install host_install` | macOS, Linux (loopback TCP) | One-time install of a sealed Init Store, then a full-root read; an existing Store is refused before upload; a partial transfer blocks another installer |
| [`doctor_registry.rs`](../../../../engine/crates/layerfs-daemon/tests/workspace/doctor_registry.rs) | `cargo +1.85.1 test --locked -p layerfs-daemon --test workspace doctor_registry` | macOS, Linux | The registry page reads no Store SQL or overlay job |
| [`owner_jobs.rs`](../../../../engine/crates/layerfs-store-service/tests/commit/owner_jobs.rs) | `cargo +1.85.1 test --locked -p layerfs-store-service --test commit owner_jobs` | any | A capture asleep behind an owed reply is woken by it; each job is counted once and a receipt holds that job alone, a failed one's too; only a job that waits for the lock reports a wait |
| [`port_call.rs`](../../../../engine/crates/layerfs-daemon/tests/store/port_call.rs) | `cargo +1.85.1 test --locked -p layerfs-daemon --test store port_call` | macOS, Linux | A kernel request's owner job runs in the port's call; a stopped mount runs none |
| [`named_mount.rs`](../../../../engine/crates/layerfs-daemon/tests/workspace/named_mount.rs) | `cargo +1.85.1 test --locked -p layerfs-daemon --test workspace named_mount` | macOS, Linux | `MountNamed` binds by names on the Workspace's reader and refuses as the Store lookup does |

## Pages

| Page | What it covers |
| --- | --- |
| [Control calls](control-calls.md) | `control/`: the registry, Mount and Attach, Status, NFS export, Unmount, forced teardown, dirty reports and failure codes. |
