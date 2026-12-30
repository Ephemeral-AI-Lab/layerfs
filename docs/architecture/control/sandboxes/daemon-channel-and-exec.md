# Daemon channel and exec

> **Status:** Current architecture guide for LayerFS 2.0.0; maintained with the source.

The caller side of [Sandboxes](README.md) in `layerfs-sandbox`: how a
Workspace call reaches the daemon, how a command runs and is cancelled, and
how a host operation is routed to the side that serves the Sandbox.

| | |
| --- | --- |
| Source | [`src/`](../../../../control/crates/layerfs-sandbox/src), [`exec/`](../../../../control/crates/layerfs-sandbox/src/exec), [`send.rs`](../../../../control/crates/layerfs-sandbox/src/route/machine/send.rs), [`machine/`](../../../../control/crates/layerfs-sandbox/src/route/machine) |

The request and reply records, their size limits, the handshake and the
daemon's admission notice are the [Bridge](../../engine/bridge/README.md)'s;
what the daemon does with each request is in
[Daemon: control calls](../../engine/daemon/control-calls.md). This page names
requests only.

## `daemon/`: the control channel

```text
 sandbox/<name>/control.json  {endpoint, secret, peer, instance}   0600
        |
        v
 Dial.open: TCP connect, authenticated handshake, Hello{expected_instance}
        |   (10 s connect/read/write while opening; cleared once ready)
        |   Recovery -> return the reserved socket and report Capacity
        |   other phase than ControlReady -> StaleSandbox
        v
 Controls (one per Sandbox, in this process)
   lend(): an idle Control --> else open one more (open < limit)
           --> else wait for a free one, <= 60 s --> Busy
   open refused: limit = open, for RECOVER (2 s); then limit = 6
   Lease dropped: failed or fenced Control closed, open -= 1;
                  healthy Control back to idle if idle < MAX_IDLE (1),
                  else open -= 1 and closed outside the lock (bounded EndSession)
        |
        v  one exchange at a time per Control
 Control.call(request): Encode -> Send -> Receive -> Validate, sent once
```

| Part | What it is | Source |
| --- | --- | --- |
| `Control` | One sequential authenticated connection; numbers its calls. Once an exchange fails, its session ends or a fence closes its channel, it is quarantined and refuses every later call before sending. | [`channel/exchange.rs`](../../../../control/crates/layerfs-sandbox/src/route/daemon/channel/exchange.rs) |
| `Dial` | Checks the recorded daemon identity in Hello. A pooled open that gets `Recovery` ends the session and waits for ordinary capacity. A one-shot recovery call uses `open_within` directly, bypassing the process pool and keeping the caller’s deadline through the reply | [`channel/pool.rs`](../../../../control/crates/layerfs-sandbox/src/route/daemon/channel/pool.rs) |
| `Controls`, `Lease` | Each process can borrow six connections concurrently and keeps at most one idle per Sandbox. Healthy excess connections send `EndSession` outside the pool lock under a 250 ms fence. The daemon admits 32 ordinary connections by default | `daemon/pool.rs`, [`serve.rs`](../../../../control/crates/layerfs-sandbox/src/lifecycle/serve.rs) |
| `Controls::end_idle`, `registry::end_idle_sessions` | Before starting a local command, a one-shot CLI ends idle sessions for the selected daemon. This releases the slot used to reopen the Sandbox so commands waiting for peers can outnumber the 32 ordinary control slots. A process about to exit (the `layerfs` command after its one call; `close()` in Node) takes each idle connection out of the pool, sends `EndSession` once and closes it, all fenced at one deadline 250 ms away (`SESSION_END`); one whose fence cannot be armed closes unfenced, without `EndSession`; the daemon releases the slot at the end, as for any closed connection. A lent connection stays with its call, and a later call opens a connection again. Without it the daemon reads the closed socket and logs one `ConnectionFailure` line per process. Done for every daemon, a host-process daemon on the caller's own Mac included: macOS answers the daemon's socket fence after the peer's end `NotConnected`, and `wait_peer_end` (`layerfs-protocol` `duplex/channel.rs`) takes that as the socket already closed, closes the write side and reports no failure. Long-lived processes (a machine's worker, a binding that never calls `close()`) keep their connections. | `daemon/pool.rs`, [`registry.rs`](../../../../control/crates/layerfs-sandbox/src/lifecycle/registry.rs) |
| `Fence` | One absolute deadline a connection cannot outlive: a thread shuts the socket (or the channel's close handle) at it, which quarantines the connection. A thread the OS refuses to start is the error: nothing is fenced, and the caller refuses before it sends. | [`channel/fence.rs`](../../../../control/crates/layerfs-sandbox/src/route/daemon/channel/fence.rs) |
| `WorkspaceApi` | The Workspace calls on one borrowed `Control`; owns no process. | [`src/workspace/`](../../../../control/crates/layerfs-workspace/src) |
| `operator::call` | Admits `sandbox.list_workspaces`, `sandbox.doctor_workspaces`, `backend.daemon.workspace.list_changed` and `backend.daemon.connection_failures` | [`channel/operator.rs`](../../../../control/crates/layerfs-sandbox/src/route/daemon/channel/operator.rs) |

The pool exists because the daemon serves each authenticated connection on
its own worker: one shared connection would make every call wait behind the
one before it.

| Call | Requests sent | Answer | Source |
| --- | --- | --- | --- |
| `workspace.mount` | `MountNamed` (the daemon finds the Branch by project and Branch name; the caller reads no Store), then `Attach`, or `AttachWith { writeback: true }` with `--writeback` (`WorkspaceApi::with_writeback`), `AttachWith { allow_other: true }` with a host mount's `--allow-other` (`WorkspaceApi::with_allow_other`, #1207): two acknowledged steps. `WorkspaceApi::mount` keeps the Workspace of a failed attach bound (`MountFailure.bound`). The daemon's `SdkRefused` answer to either step (a missing project or Branch; `Unsupported` for a writeback or allow_other attach it cannot serve) is the call's answer as it came. For a definite refusal of the attach (any code but `Unknown`) `workspace.mount` sends one `ReleaseUnattached(token)` for that new Workspace on the same connection, which releases it, and answers `Failed` in the daemon's own words and phase (an unmount refused `Missing` at admission found nothing bound and answers the same; if it is refused otherwise or fails, it is not sent again and the refusal names the Workspace that stays bound and how it ends); after `Unknown`, a `Retained` custody or a failed exchange it sends no unmount and names the Workspace that stays bound ([`machine/mount_failure.rs`](../../../../control/crates/layerfs-workspace/src/machine/mount_failure.rs)). A writeback or allow_other attach's refusal whose bind the daemon kept (`released: false`) names the Workspace and a forced `sandbox remove` as its `fix` (none in the host environment, which `sandbox remove` never removes). Nothing records `writeback` or `allow_other`; later calls read `writeback` from the Ready or Status receipt. | `Mounted` | [`daemon/workspace/mount.rs`](../../../../control/crates/layerfs-sandbox/src/route/daemon/workspace/mount.rs), [`recovery.rs`](../../../../control/crates/layerfs-sandbox/src/route/daemon/workspace/recovery.rs) |
| `workspace.commit` | `CommitAttempt` (attempt ID, `force`, message) or legacy `Commit` for internal calls. For the long form (`--detail`) inside a traced `Observed` under a fresh random scope (`commit_traced`), whose telemetry becomes `timings` ([`machine/timings.rs`](../../../../control/crates/layerfs-workspace/src/machine/timings.rs)) | `Committed` or `UpToDate`, merged (`from`, `head`), or `Conflict` | [`daemon/workspace/commit.rs`](../../../../control/crates/layerfs-sandbox/src/route/daemon/workspace/commit.rs), [`daemon/refusal.rs`](../../../../control/crates/layerfs-sandbox/src/route/daemon/refusal.rs) |
| `workspace.unmount` | Machine operation `workspace.destroy` revokes the exact token on the reserved connection. `DetachRevoked` consumes the ticket before Control cancels that generation’s commands. SQLite unmount keeps the lease and skips opening the Store unless reclaim needs it. | Report detach, cleanup and Commit knowledge independently. | [Unmount](../../../../control/crates/layerfs-workspace/src/machine/unmount.rs) |
| `workspace.status` | `Status(token)`, preceded by `Drain(token)` (answered `Drained`) for a writeback Workspace or one served over NFS, read from the Ready receipt the Sandbox state holds (`MountReceipt::holds_writes`: `selected` bit `1 << 16`, or `abi_major` 0; `WorkspaceApi::observe`); a refused Drain does not fail the read; the Branch head is read on the Store's own route | status map, with `writeback` and `drain` (a refused Drain's message), and `broken` / `brokenCause` from the daemon's `WorkspaceStatus.broken`: a FUSE mount a failed request stopped (it answers every later kernel request `EIO`, #1426) or an overlay that failed for good. Health is that fact over the daemon's `activity`: the answered state is then `broken`, `reason: failed`, `fix: layerfs workspace unmount <ws>`, `activity` as reported (#469) | [`daemon/workspace/status.rs`](../../../../control/crates/layerfs-sandbox/src/route/daemon/workspace/status.rs), [`machine/values.rs`](../../../../control/crates/layerfs-workspace/src/machine/values.rs), [`answers.rs`](../../../../control/crates/layerfs-workspace/src/answers.rs) |
| lost-reply recovery | `Locate`: a read-only observation; binds, attaches and removes nothing | observation | `recovery.rs` |
| `sandbox.get` | `sandbox.list_workspaces` with `history: false` (the daemon's Workspaces alone; a daemon from before the option answers the whole read model, of which only `kind`, `version` and `workspaces` are kept; each broken Workspace carries `broken: true` and `brokenCause` from `Binding::broken`, #1426, #469), then on the same lent connection `backend.daemon.connection_failures`, bounded to 2 s and fenced; a window admission used up, or a fence the OS refuses to arm, refuses the read unsent (`Unavailable`). Neither takes a Store lease or opens a Store ([Store leases](README.md#store-leases)) | `workspaces`, `daemon_capacity` | [`dispatch.rs`](../../../../control/crates/layerfs-sandbox/src/route/machine/dispatch.rs), [`status/capacity.rs`](../../../../control/crates/layerfs-sandbox/src/status/capacity.rs) |

| Failure | Becomes | Outcome known? | Source |
| --- | --- | --- | --- |
| Daemon refusal (`Reply::Refused`, or one a traced observation's `Reply::Observed` wraps) | its control code (`Busy`, `HeadMoved`, `Missing`, `Capacity`, `Invalid`, `Failed`, `Unknown`), `detail.phase` | yes, except `Unknown` | `refusal` in [`daemon/refusal.rs`](../../../../control/crates/layerfs-sandbox/src/route/daemon/refusal.rs) |
| Daemon SDK refusal of a control request that may be refused so (`Reply::SdkRefused` to `AttachWith` or `Drain`) | the refusal as it came (`Unsupported` for a writeback or allow_other attach the daemon cannot serve) | yes | same |
| Sent, connection ended before the reply (phase `Receive`) | `Unavailable`, `outcome: "unknown"`, `retryable: false`, `attempted: true` (also flat beside `error`) | no | same |
| Other transport or protocol failure, or a reply of the wrong kind | `Failed`, in words: where the exchange stopped and its cause; once sent, "the request was sent; its outcome is not known" and `attempted: true` (flat and in `detail`); a failed fence is named | no once `attempted` | `failure`, `mount_failure` in [`daemon/refusal.rs`](../../../../control/crates/layerfs-sandbox/src/route/daemon/refusal.rs), [`daemon/failure.rs`](../../../../control/crates/layerfs-sandbox/src/route/daemon/failure.rs) |
| A runtime stop, delete or reopen of the Sandbox's daemon that failed | `Failed`, in words; once sent (and the daemon not observed stopped), uncertain as above | no once sent | `wire` in [`daemon/refusal.rs`](../../../../control/crates/layerfs-sandbox/src/route/daemon/refusal.rs) |
| A stopped terminal step (`Retained`) | `Failed`, with the custody's `stage` (`Detach`, `Join`, ...) and `detached` in `detail`, and a message that ends with the custody's own words (what an NFS `umount` printed); the machine persists the stage in `workspace/<id>.unmount`, and only `Detach` is forceable; a forced detach that did not happen (busy, #538, or failed, #1230) is sent again by the next call | no | `refusal` in [`daemon/refusal.rs`](../../../../control/crates/layerfs-sandbox/src/route/daemon/refusal.rs), [`unmount_guard.rs`](../../../../control/crates/layerfs-sandbox/src/record/unmount_guard.rs) |
| SDK method over one control record, before sending | `TooLarge` | yes: not sent | [`daemon/call.rs`](../../../../control/crates/layerfs-sandbox/src/route/daemon/call.rs) |
| Open refused: capacity notice, `Hello` answered on the reserved slot, closed before admission, reset | `Capacity`, `Unknown` or `Unavailable`, each `retryable: true`; nothing attempted | yes | `daemon/pool.rs` |
| No free connection in 60 s | `Busy`, "nothing was attempted" | yes | `daemon/pool.rs` |
| A thread the OS refused to start: a fence or the 2 s bound of a capacity read | `Unavailable`, in words; nothing was sent | yes: not attempted | [`channel/fence.rs`](../../../../control/crates/layerfs-sandbox/src/route/daemon/channel/fence.rs), [`status/capacity.rs`](../../../../control/crates/layerfs-sandbox/src/status/capacity.rs) |
| Daemon neither `ControlReady` nor `Recovery`, or another instance | `StaleSandbox` | yes | `daemon/pool.rs` |
| Commit conflict | `Conflict` with `head`, `base`, `markers` (refused for markers an earlier merge left; no merge ran), `merged` (a merge ran and is installed in the Workspace, which follows `head`), `markersWritten` (files that merge marked), `conflicts`, `written`; the message names the Workspace's state and both ways on (fix and commit, or unmount and mount a fresh Workspace) | yes: nothing committed | `commit` in [`machine/values.rs`](../../../../control/crates/layerfs-workspace/src/machine/values.rs) |
| Unmount with uncommitted changes | `Dirty` with `changed`, `pendingMerge`, `truncated` | yes | `unmounted` in `daemon/values.rs` |

No step is retried, rebound or re-attached on the caller's behalf.

### Windows NFS on an authenticated connection

Windows builds expose [WorkspaceApi](../../../../control/crates/layerfs-sandbox/src/route/daemon/workspace/mount.rs)
on one caller-owned Control. The caller authenticates the connection and checks
Hello. The Windows path does not start a machine, create a Sandbox or open the
Unix connection pool. A logical bind supplies a Workspace token.
[windows_nfs](../../../../control/crates/layerfs-sandbox/src/route/daemon/workspace/windows.rs)
requests a direct export or an export with loopback discovery. The private
endpoint is delivered to the controller. Between operations the offer remains Attaching without a Ready
receipt. Neither endpoint delivery nor the first MOUNT reply establishes a
Windows drive mapping.

The [UNC offer](../../engine/daemon/control-calls.md#letterless-unc)
has a distinct mode and no letter. The caller takes the entire private
path from the authenticated offer. For a writable attachment the path
includes the private child below `\\host\layerfs`. The caller flushes and
closes its Windows writers, verifies the server view and sends ClosedUnc
exactly once. This
mode cannot claim drive ownership or be substituted for a direct connection.
An optional ObserveUnc sample carries a reply count and no endpoint. The
channel rejects a different token, mount or reply kind. Probes can affect
the count, so the caller remains responsible for checking its writers.
The Rust controller API does not install or start the Windows NFS client.

[commit_unc](../../../../control/crates/layerfs-sandbox/src/route/daemon/workspace/commit.rs)
requests one prepared Commit for an exact writable UNC mount. The controller
must pause all writes and supply the [complete file list](../../api/sdk/windows-nfs.md#commit-on-a-live-writable-export).
The answer follows the existing Commit and conflict contract. Ordinary
Commit keeps its previous admission rules. Both calls leave teardown to
the owner. When the daemon reports publication alongside a local failure,
the Windows caller keeps the publication kind and known Commit ID. Loss of
the reply leaves the operation uncertain. The channel sends no replacement.

The public [WindowsNfsSession](../../../../control/crates/layerfs-workspace/src/route/windows/session.rs)
owns one foreground service for an existing local project. It pins the
packaged service, checks a build marker before writing the setup,
starts the adjacent executable through private pipes, and verifies its
authenticated Hello including the digest before offering controller
inputs. The private runtime and guard have fresh names. The Rust owner
keeps both the child handle and the guard through the last Workspace
call. A [guarded idle close](../../engine/daemon/README.md#windows-foreground-startup)
requires the service's exact marker and exit zero from that process.
A confirmed close releases the Store, record and directory pins immediately.
An unresolved close keeps those pins while the controller owns the child.
No launch failure or timeout triggers a substitute process or a replay.
On abnormal exit, after stopping calls, the owner can explicitly release
one [lost mount registration](../../engine/store/sqlite.md#lost-windows-mount-registrations)
per original Workspace with `release_lost_mount`. The session must still
own the original child, installation pins and authenticated instance.
After any such settlement attempts the Rust owner can consume the
session with `into_service_process` to retain the exact child for
[exit verification](../../api/sdk/windows-nfs.md#if-the-foreground-daemon-dies).
This releases the guard, directory and Store pins. It cannot certify
a clean close, release a GC registration or remove any files.

The [Windows CLI](../../api/sdk/windows-nfs.md) accepts an explicit
[controller](../../../../control/crates/layerfs-workspace/src/route/windows/authority.rs)
over a private pipe. With no external controller, standalone mount uses
a [private process](../../../../control/crates/layerfs-workspace/src/route/windows/owner.rs)
to retain the service child. Only the executable opts into this role.
The calling process authenticates the service before Bind and seals the
[local receipts](../home/README.md#native-windows-cli-controller-records).
The private process waits for exit. A later independent command reads
the receipts without assuming ownership of the old process handle.
After confirming release of a lost registration, the next standalone
mount on that Branch or an unavailable unmount of that Workspace can
delegate a bounded
[unmount observer](../../engine/kernel-routes/nfs.md#after-loss-of-a-windows-unc-daemon)
to the installed CLI. That observer can answer no file operations.

Each [call](../../../../control/crates/layerfs-workspace/src/route/windows.rs)
connects once to the selected local daemon, authenticates and verifies the
expected instance and ControlReady phase. Before dispatch the [Windows
channel](../../../../control/crates/layerfs-sandbox/src/route/daemon/channel/windows.rs)
compares the controller's compiled source revision and dirty flag with
the Hello stamp. It streams the Windows service companion next to the
controller executable through SHA-256 and compares the digest with
the running daemon's Hello. The package must be trusted and kept stable.
The read denies write and delete sharing and rejects a reparse point at
the file. No path from the envelope, search path or peer selects it.
A missing or unreadable companion, unmarked or different build, or a
changed instance gives Unavailable before a Workspace operation.
The controller ends its own session and leaves the owner in place.
The startup timeout ends after successful verification. There is no
connection retry or command replay. An explicit controller bypasses local receipts.

Rename requires ForRename on the exact writable UNC attachment. The channel
matches the token, mount, mode and endpoint. The [controller](../../../../control/crates/layerfs-sandbox/src/route/daemon/workspace/windows.rs)
accepts either two mount-relative paths or a relative source and a new
name. The typed `rename_unc_paths` accepts two full paths. They share
either the exact authenticated UNC root or an uppercase DOS alias from
`D:` through `Z:`. The alias must identify the exact offered root. A local
volume, another share, a nested alias, a drive-relative name or two
different roots fail admission. The controller validates the original
ASCII components, requires the same parent and reduces the destination
to a leaf. It opens the source through the authenticated UNC root, sends
ObserveUnc and checks a supplied alias against its original device string
before the single non-replacing handle rename. The caller reserves its
alias through the result. The controller never creates, follows or removes
it. A disconnected client keeps an uncertain result.

[WindowsNfsDrive](../../../../control/crates/layerfs-sandbox/src/route/daemon/workspace/windows_drive.rs)
adds the controller’s local checks for a discovery offer. The caller owns the
ordinary-user and reserved-volume preflight, the slot lock and the actual
system operations. Keep the export name off command lines and out of logs.
The controller checks vacancy before the single mount attempt and compares
the current MRxNfs device, letter, loopback address and complete share after
success. It saves the full target including the logon marker. A path check
observes one instant and cannot lock the Windows namespace.

A detach consumes that receipt. It requires the unchanged device before the
ordinary unmount, a successful result and a vacant slot afterward. Only then
can the controller send the returned Detached request once. Failed or
uncertain attempts leave custody with the caller. Dropping a receipt
never calls the operating system. This helper supplies no system mount
implementation or kernel Ready receipt.

The [reply check](../../../../control/crates/layerfs-sandbox/src/route/daemon/channel/windows.rs)
correlates the token, requested access and optional drive letter for an offer,
or the token and mount number for a close. A retained reply must name that
binding. Lost or mismatched replies retire the channel without resending.
A direct client closes before Finish. For discovery, the caller must verify
the exact mapping, ordinary unmount and vacant slot before Detached. Commit
requires the export to have finished. Terminal unmount and physical cleanup
remain separate observations. Windows preserves the overlay and reports the
cleanup failure. The public machine CLI and the language bindings do not
acquire a native drive through this interface.

## `exec/`: commands and cancel

```text
 workspace.exec(ws, command, { exec_id? })
   ExecId: caller's, or "exec-<16 hex>"; first progress event {exec:{id}}
   Running::start: exec record created new under the Sandbox lock
   ExecRequest { identity, ["bash","-c",command], ["HOME=<scratch>"],
                 directory: the Workspace path, stdin: false }
        |
        v
 Sandbox::run_in(request, ExecSlot{workspace, exec, spawned}, sinks)
   spawned(stop) --> Running::spawned: stop handle written to the record
   stdout/stderr --> Spool (1 MiB inline each, then a file)
        |
        v
 Running::finish: record removed (or kept with detached: true while descendants
                  run); cancelled if marked and code > 128; events sent
```

| Item | Rule | Source |
| --- | --- | --- |
| Network | A namespaces Sandbox's command runs in the Sandbox's own network namespace, as a child of the init stage that holds it (it never runs on the machine's network); its stdio are pipes and a socket pair and its status a message on a pipe, which no network namespace affects, and nothing in a Sandbox dials its daemon or worker. The daemon this channel reaches stays on the machine's network. | [Backends: own network](backends.md#every-namespaces-sandboxs-own-network) |
| Exec record | `<sandbox folder>/workspace/<workspace id>/exec/<exec id>.json`: `{ v, id, workspace, path, name, owner, route, stop, started, tag?, program?, cancel?, detached? }`. `owner` is pid, start time and boot; `route` is `local`; `stop` is null until spawn; `tag` is the log tag of the `workspace.exec` call (it travels to a worker in the `sandbox.host` frame's `tag`) and `program` the command's first word that is not an assignment, each written only when there is one (so a record from before layerfs-project#178 has neither, and a cancel that rewrites it puts it back byte for byte). When the root process exits while background descendants still run in its stop handle, the record is kept with `detached: true` so a later `workspace.cancel`, `workspace.unmount`, or `sandbox.remove` can still end them (`ExecRecord::active` keeps a detached record active while its handle has running processes). Kept on the side that keeps the Workspace's record: the home on `native`, a worker's root elsewhere. `record::running` lists the active records for `sandbox.get`'s `running`; it reads only. | [`record/exec.rs`](../../../../control/crates/layerfs-sandbox/src/record/exec.rs) |
| Environment | A `namespaces` command starts from its image's configured `Env` (recorded at the Sandbox's create), over the container search path, then LayerFS's `HOME`, then the caller's `env` ([Backends: Command environment](backends.md#backendnamespaces-linux-namespaces-and-the-helper)). For `Process` (`process`), caller variables are cleared except `PATH`; on macOS `RUSTUP_HOME`, `CARGO_HOME` and `GIT_CONFIG_GLOBAL` are passed from the caller's environment or `HOME` (`~/.rustup`, `~/.cargo`, `~/.gitconfig` or XDG `git/config`) when present and not overridden by `request.environment`. Those are the caller's own writable directories, not copies, so `cargo install`, `rustup update` or git writes change the host toolchain. | [`instance/exec.rs`](../../../../control/crates/layerfs-sandbox/src/backend/process/instance/exec.rs) |
| Command settings | A `namespaces` command's process takes the umask, nice value, CPU affinity and `RLIMIT_*` limits of the process that asked for it (the caller on the host machine, the worker on another machine), and the Sandbox's outer init stage restores the default signal handling its creator could have changed before it starts anything; an ignored `SIGCHLD` would otherwise leave every Exec waiting for an end the kernel reaped without a word. The command starts with descriptors 0-2 only. | [Backends: Commands](backends.md#backendnamespaces-linux-namespaces-and-the-helper) |
| Duplicate id | A live record of the id is `Exists`, found by path, with no scan. | `Running::start` |
| Stop handle | `{ cgroup: { path } }` (namespaces: `<sandbox cgroup>/ws-<workspace>/exec-<exec>`) or `{ group: { pgid, pid, pid_start, pid_boot } }` (process; a descendant that calls `setsid` leaves the process group and escapes cancel); written only once the command runs in it. | `stop_value` in `exec/record.rs`, [Backends](backends.md#runtimecancelrs-stop-handles) |
| Output | Each stream kept in memory up to 1 MiB (`INLINE`), then spilled to its file in the run folder (an unlinked file when there is no place); the answer carries its last 1 MiB and the file, and nothing reads it back (#1274). The backend reads the pipe only as fast as the spool takes it (8 KiB windows). After the root process exits, stdout and stderr are drained for at most 200 ms (`POST_EXIT_DRAIN`); if a descendant still holds either open when that limit ends, the pipes are closed (so unredirected writes after that receive `SIGPIPE`/`EPIPE`), later output is not returned, and the answer sets `output_held: true`. Stdin stops feeding as soon as the root exits and never blocks the answer. `truncated` is always false. | [`streams.rs`](../../../../control/crates/layerfs-sandbox/src/spawn/streams.rs), [`output.rs`](../../../../control/crates/layerfs-sandbox/src/exec/output.rs), [`exec/run.rs`](../../../../control/crates/layerfs-workspace/src/exec/run.rs) |
| Exit | The root process's: its code, or 128 + the signal. Descendants are not signalled when the exec answers; they keep running in the Sandbox until they exit or are ended by `workspace.cancel`, `workspace.unmount`, or `sandbox.remove` (redirecting stdout/stderr to a file when they keep writing after the pipes close). Descriptors and filesystem drain remain separate facts. | [Backends](backends.md#exit-codes) |

| Cancel case | What happens | Source |
| --- | --- | --- |
| Live record, handle known | Marked (`cancel`) under the Sandbox lock, then signalled once outside it: SIGTERM, the grace (`grace_ms`, default 5000), then the kill. Answer `{ outcome: "cancelled", signal }`. On `process`, a child that called `setsid` is outside the process group and is not reached. | `cancel` in [`exec/settle.rs`](../../../../control/crates/layerfs-sandbox/src/exec/settle.rs), [`runtime/stop.rs`](../../../../control/crates/layerfs-sandbox/src/runtime/stop.rs) |
| Detached record (root exited, descendants left) | Claimed under the Sandbox lock (`claim` sets this process as owner, marks `cancel`, and clears `detached` so concurrent callers cannot reuse the id or reclaim the record while the unlocked cancel runs), signalled once outside it (SIGTERM, grace, then kill), then removed once confirmed ended (`cancelled` or `already_ended`) or restored to `detached: true` on `unknown` or a stop error. | `detached_cancel` in [`exec/settle.rs`](../../../../control/crates/layerfs-sandbox/src/exec/settle.rs) |
| Live record, no handle yet | Unmarked record: marked only and answered `cancelled` with `SIGKILL` (told the handle, the owner finds `cancel` in `Running::spawned` and ends the command at once; its exec answers `kind: "cancelled"` with 128 + the signal). | `cancel` in [`exec/settle.rs`](../../../../control/crates/layerfs-sandbox/src/exec/settle.rs), `exec/cancel.rs`, `Running::spawned` |
| No record yet | A pending mark beside the record path, answered `ended`. The next `Running::start` of that id within 30 s consumes it and the command is ended at spawn; an expired or clock-skewed mark is ignored. Use unique ids. | [`exec/pending.rs`](../../../../control/crates/layerfs-sandbox/src/exec/pending.rs) |
| Nothing left running | `ended`, no signal. | `runtime/cancel.rs` |
| Stale record (owner gone) | Ended through its handle with zero grace, removed, logged to `log/exec.jsonl`, by the next start, cancel, unmount or remove that finds it. | `stale` |
| Unmount or remove with records | Workspace unmount fences new commands and stops command groups with a shared deadline. Sandbox removal has a separate force policy. Keep the cleanup record through settlement. | [`exec/settle.rs`](../../../../control/crates/layerfs-sandbox/src/exec/settle.rs) |
| Worker not reached | `workspace.cancel` answers `{ outcome: "unknown" }`: nothing is known to have changed. | [`exec/call.rs`](../../../../control/crates/layerfs-workspace/src/exec/call.rs) `cancel_call`, `cancelled` |

Cancel is one explicit attempt: nothing times a command out, retries or
replays. A cancel at spawn may end the command under SIGTERM (143) or SIGKILL
(137); the exec reports the actual 128 + signal.

## `route.rs` and `host/`: the host operation

```text
 caller: on_machine / reach(record, Call)
   resolve project -> Store kind; PostgreSQL URL resolved here (password
   included, never rewritten; a loopback host the machine does not share
   refused, no machine asked), never written
   place::on_machine(machine)
     |                                 |
 Executor::Local                  Executor::Worker
   Store lease held                 frame Sent{call, message, sandbox,
   host_args -> Host                  store/project records, choice,
   local(Host, Call)                  postgresql} --"sandbox.host"-->
     |                                in_worker: thin Store record and
     |                                project record under its root,
     |                                then the same local(Host, Call)
     v                                 v
 the answer (an exec's output is in it; no output events)
```

| Item | Rule | Source |
| --- | --- | --- |
| Operations | Ten internal host ops, one table (`OPS`): `sandbox.create`, `sandbox.close` (what `sandbox.remove` sends), `sandbox.list_workspaces`, `backend.daemon.connection_failures`, `workspace.mount`, `workspace.exec`, `workspace.cancel`, `workspace.commit`, `workspace.unmount`, `backend.daemon.workspace.status`. A worker runs exactly these. | [`machine/call.rs`](../../../../control/crates/layerfs-sandbox/src/route/machine/call.rs) |
| Reads that only ask the daemon | `sandbox.list_workspaces` and `backend.daemon.connection_failures` (`sandbox.get`'s two reads, `Op::asks_daemon_only`) return before the lease, the Store open and the run root's creation on the local side, and before the record writes and the Store open in a worker: they hold and write nothing (layerfs-project#181). The frame a caller sends for them is the same as for any operation, so a worker of an earlier build still answers. | `host_op`, `in_worker`, `host_args` in [`send.rs`](../../../../control/crates/layerfs-sandbox/src/route/machine/send.rs); [Store leases](README.md#store-leases) |
| Frame | Built from the typed `Call` in one field order and read back to the same request; a frame that names no operation, or a non-text message, is refused before any effect. `workspace.mount` carries `writeback: true` and `allow_other: true` only when asked, so a default mount's frame is unchanged and a frame without them mounts without the writeback cache or `allow_other`. `workspace.commit` carries `detail: true` the same way. A folder-scoped Workspace call carries `scope`, `<store>/<project>` with `/<namespace>` after it when the scope has a Branch namespace; the worker refuses a Workspace outside it, or a `scope` it cannot read, before any effect. | [`machine/frame.rs`](../../../../control/crates/layerfs-sandbox/src/route/machine/frame.rs) |
| Reach | A worker not reached is `Unreached`, nothing sent; nothing starts the machine. `on_machine` turns it into the refusal, which names `layerfs machine start`. | `reach`, `on_machine` in [`send.rs`](../../../../control/crates/layerfs-sandbox/src/route/machine/send.rs) |
| PostgreSQL reach | Before a mount ends a daemon for one that dials another address or login, and after a daemon's failed start: one session of its own reads the schema's binding (same Store) and finds the project; else `Unavailable` naming the host (never the URL) or `NoSuchProject`. A mount that starts its Store's first daemon makes no check before it: the daemon's start is one. A mount that waits for the folder's guard longer than a start takes (500 ms), with no daemon of its Store recorded, makes the check itself outside that guard before it waits on, so mounts that come while a server does not answer are all refused after one wait. | `reaches` in [`send.rs`](../../../../control/crates/layerfs-sandbox/src/route/machine/send.rs), [`place.rs`](../../../../control/crates/layerfs-sandbox/src/route/place.rs) |
| Remove | After the host op `sandbox.close` succeeds (a `sandbox.remove`), a sqlite Store held open on this side is checkpointed and released before the answer. | `closed` |

## Related

- [Sandboxes](README.md): the topic, its limits and tests.
- [Backends](backends.md): `Sandbox::run_in`, stop handles and exit codes behind exec.
- [Engine: Bridge](../../engine/bridge/README.md): the control records and handshake this channel carries.
- [Engine: Daemon: control calls](../../engine/daemon/control-calls.md): the daemon's side of each request.
- [Machines: workers and reach](../machines/workers-and-reach.md): the worker that runs `sandbox.host`.
- [Control](../README.md): where each call runs.
- [API: `workspace` calls](../../api/sdk/workspace.md) and [API: `sandbox` calls](../../api/sdk/sandbox.md): the calls and their answers.

For a single orphaned Workspace, unmount checks for an in-flight request,
cancels that Workspace's commands and clears the mount unless another
generation now uses the path. Whole-daemon reclamation has a separate
order. It clears mounts before cancelling commands.

Workspace unmount shares one five-second wait across discovery turns and
recovery calls. If both the reply and the subsequent status probe are lost,
the unmount record remains. A later call inspects that exact incarnation
before sending another request. Only a confirmed departure permits terminal
cleanup of its command records. Process termination and cleanup may outlast
the admission wait.

A still-present entry after a lost unmount reply does not prove the first
request stopped. Keep the witness and answer Unknown until the daemon
confirms departure. Without that confirmation, a surviving mount may
require Sandbox shutdown. Status lacks the original abort and detach facts.
