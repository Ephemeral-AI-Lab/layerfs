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
   Lease dropped: a Control that failed, was fenced or was answered `Unknown` is closed, open -= 1;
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
| `workspace.mount` | One combined `Mount` request (tag 33, `mount_protocol: 2`) carrying `BindTarget::Named`, `writeback`, `name`, `target`, and `allow_other`: the daemon binds and attaches in one RPC and rolls back the bind on a definite attach refusal. A daemon whose record does not carry this `mount_protocol` is `ProcessState::Older` to `route/place.rs`: ended when it answers that it holds no Workspace, else refused before anything is sent (`--force` replaces it). Under the Sandbox turn, Control reads the records of `workspace/` once for the name and the count, holds only the Store's lease, takes the connection, then writes the Workspace's record without a `namespace`, then sends. The request names the mount home folder: the Workspace's name, else the first 16 digits of its id, so the record holds the path before the answer. A definite refusal closes that record; a `--path` folder whose record has no `namespace` takes no other mount (`Busy`); after a lost reply (`Unknown`) it stays, and `workspace.unmount` asks the daemon for its namespace (`sandbox.doctor_workspaces`). On success the record is written again with it. | `Mounted` | [`daemon/workspace/mount.rs`](../../../../control/crates/layerfs-sandbox/src/route/daemon/workspace/mount.rs), [`machine/serve.rs`](../../../../control/crates/layerfs-workspace/src/machine/serve.rs) |
| `workspace.commit` | Addresses only the Workspace's own daemon (its own record names it: no other Workspace is asked, no Store is opened up front). Full 66-hex `--expected` ids pass directly to the daemon without opening any Store; only a short prefix resolves against the Workspace's own Store on demand. An unchanged fresh fork, which has no head, asks one `Status` for the Layer its answer shows. For `--detail`, runs inside a traced `Observed` under a fresh random scope (`commit_traced`), whose telemetry becomes `timings` ([`machine/timings.rs`](../../../../control/crates/layerfs-workspace/src/machine/timings.rs)) | `Committed` or `UpToDate`, merged (`from`, `head`), or `Conflict` | [`daemon/workspace/commit.rs`](../../../../control/crates/layerfs-sandbox/src/route/daemon/workspace/commit.rs), [`daemon/refusal.rs`](../../../../control/crates/layerfs-sandbox/src/route/daemon/refusal.rs) |
| `workspace.unmount` | Machine operation `workspace.destroy` finds the record by id or path and checks its exact token on the reserved connection. A record without a `namespace` (its mount gave no answer) is settled first, under the Sandbox turn, by one `sandbox.doctor_workspaces` there: unknown to the daemon, it is closed; still binding, `Busy`; else its record is completed with the namespace the daemon names. The daemon revokes publication and issues a single-use ticket. Control reads the command records before that, so that one it cannot read refuses the unmount while a Commit still works. It then marks the Workspace closing and ends its commands while its mount still stands (`settle_mounted`): one that ran on would take the bare folder for its Workspace. Only the command that itself calls the unmount, with its process group, ends after the detach. If all that is left was sent `SIGKILL` and waits on the mount, the detach goes on and the rest is ended after it (`settle_until`); any other failure to end them is the answer, the mount stays, and a later unmount goes on. `DetachRevoked` consumes the ticket. SQLite unmount skips opening the Store unless reclaim needs it. | Report detach, cleanup and Commit knowledge independently. | [Unmount](../../../../control/crates/layerfs-workspace/src/machine/unmount.rs) |
| `workspace.status` | Addresses only the Workspace's own daemon (no other Workspace is asked, no Store is opened up front): `Status(token)`; for a writeback Workspace or one served over NFS, as its Ready receipt says (`MountReceipt::holds_writes`: `selected` bit `1 << 16`, or `abi_major` 0), then `Drain(token)` and a second `Status` (`WorkspaceApi::observe`); a refused Drain does not fail the read. Its changes are one `backend.daemon.workspace.list_changed` call. The Branch head is read on demand from the Workspace's own Store (`data::branch::head`: a sqlite Store's service, opened for the read unless this process holds it, or one PostgreSQL `branch` trip, waited for 2 s at most); if unreadable, `branch_moved` and `branch_head` are answered `null` and `warning` says why. | status map, with `writeback` and `drain` (a refused Drain's message), and `broken` / `brokenCause` from the daemon's `WorkspaceStatus.broken` (#1426, #469) | [`daemon/workspace/status.rs`](../../../../control/crates/layerfs-sandbox/src/route/daemon/workspace/status.rs), [`machine/values.rs`](../../../../control/crates/layerfs-workspace/src/machine/values.rs), [`answers.rs`](../../../../control/crates/layerfs-workspace/src/answers.rs) |
| `sandbox.get` | `sandbox.list_workspaces` with `history: false` (the daemon's Workspaces alone; a daemon from before the option answers the whole read model, of which only `kind`, `version` and `workspaces` are kept; each broken Workspace carries `broken: true` and `brokenCause` from `Binding::broken`, #1426, #469), then on the same lent connection `backend.daemon.connection_failures`, bounded to 2 s and fenced; a window admission used up, or a fence the OS refuses to arm, refuses the read unsent (`Unavailable`). Neither takes a Store lease or opens a Store ([Store leases](README.md#store-leases)) | `workspaces`, `daemon_capacity` | [`dispatch.rs`](../../../../control/crates/layerfs-sandbox/src/route/machine/dispatch.rs), [`status/capacity.rs`](../../../../control/crates/layerfs-sandbox/src/status/capacity.rs) |

| Failure | Becomes | Outcome known? | Source |
| --- | --- | --- | --- |
| Daemon refusal (`Reply::Refused`, or one a traced observation's `Reply::Observed` wraps) | its control code (`Busy`, `HeadMoved`, `Missing`, `Capacity`, `Invalid`, `Failed`, `Unknown`), `detail.phase` | yes, except `Unknown` | `refusal` in [`daemon/refusal.rs`](../../../../control/crates/layerfs-sandbox/src/route/daemon/refusal.rs) |
| Daemon SDK refusal of a control request that may be refused so (`Reply::SdkRefused` to an `Attach` asking for writeback, a target or `allow_other`, or to `Drain`) | the refusal as it came (`Unsupported` for a writeback or allow_other attach the daemon cannot serve) | yes | same |
| Sent, connection ended before the reply (phase `Receive`) | `Unavailable`, `outcome: "unknown"`, `retryable: false`, `attempted: true` (also flat beside `error`) | no | same |
| Other transport or protocol failure, or a reply of the wrong kind | `Failed`, in words: where the exchange stopped and its cause; once sent, "the request was sent; its outcome is not known" and `attempted: true` (flat and in `detail`); a failed fence is named | no once `attempted` | `failure`, `mount_failure` in [`daemon/refusal.rs`](../../../../control/crates/layerfs-sandbox/src/route/daemon/refusal.rs), [`daemon/failure.rs`](../../../../control/crates/layerfs-sandbox/src/route/daemon/failure.rs) |
| A runtime stop, delete or reopen of the Sandbox's daemon that failed | `Failed`, in words; once sent (and the daemon not observed stopped), uncertain as above | no once sent | `wire` in [`daemon/refusal.rs`](../../../../control/crates/layerfs-sandbox/src/route/daemon/refusal.rs) |
| A stopped terminal step | Return the daemon refusal directly. A new explicit call can obtain a fresh ticket for the same generation when the daemon reports `REVOKED_BEFORE_DETACH` or `DETACH_RETRYABLE`. A detach in progress refuses another attempt. `RELEASE_PENDING` permits only the Store release. | no | [Unmount admission](../../../../control/crates/layerfs-sandbox/src/record/unmount_guard.rs) |
| SDK method over one control record, before sending | `TooLarge` | yes: not sent | [`daemon/call.rs`](../../../../control/crates/layerfs-sandbox/src/route/daemon/call.rs) |
| Open refused: capacity notice, `Hello` answered on the reserved slot, closed before admission, reset | `Capacity`, `Unknown` or `Unavailable`, each `retryable: true`; nothing attempted | yes | `daemon/pool.rs` |
| No free connection in 60 s | `Busy`, "nothing was attempted" | yes | `daemon/pool.rs` |
| A thread the OS refused to start: a fence or the 2 s bound of a capacity read | `Unavailable`, in words; nothing was sent | yes: not attempted | [`channel/fence.rs`](../../../../control/crates/layerfs-sandbox/src/route/daemon/channel/fence.rs), [`status/capacity.rs`](../../../../control/crates/layerfs-sandbox/src/status/capacity.rs) |
| Daemon neither `ControlReady` nor `Recovery`, or another instance | `StaleSandbox` | yes | `daemon/pool.rs` |
| Commit conflict | `Conflict` with `head`, `base`, `markers` (refused for markers an earlier merge left; no merge ran), `merged` (a merge ran and is installed in the Workspace, which follows `head`), `markersWritten` (files that merge marked), `conflicts`, `written`; the message names the Workspace's state and both ways on (fix and commit, or unmount and mount a fresh Workspace) | yes: nothing committed | `commit` in [`machine/values.rs`](../../../../control/crates/layerfs-workspace/src/machine/values.rs) |

No step is retried, rebound or re-attached on the caller's behalf.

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
   only then the waiting process becomes the command
   stdout/stderr --> Spool (1 MiB inline each, then a file)
        |
        v
 Running::finish: record removed (or kept with detached: true while descendants
                  run); cancelled if marked, or its Workspace closes, and
                  code > 128; events sent
```

| Item | Rule | Source |
| --- | --- | --- |
| Network | A namespaces Sandbox's command runs in the Sandbox's own network namespace, as a child of the init stage that holds it (it never runs on the machine's network); its stdio are pipes and a socket pair and its status a message on a pipe, which no network namespace affects, and nothing in a Sandbox dials its daemon or worker. The daemon this channel reaches stays on the machine's network. | [Backends: own network](backends.md#every-namespaces-sandboxs-own-network) |
| Exec record | `<sandbox folder>/workspace/<workspace id>/exec/<exec id>.json`: `{ v, id, workspace, path, name, owner, route, stop, started, tag?, program?, cancel?, detached? }`. `owner` is pid, start time and boot; `route` is `local`; `stop` is null until the command's process waits to run it: a record without one, whose owner is gone, is of a command that never ran; `tag` is the log tag of the `workspace.exec` call (it travels to a worker in the `sandbox.host` frame's `tag`) and `program` the command's first word that is not an assignment, each written only when there is one (so a record from before layerfs-project#178 has neither, and a cancel that rewrites it puts it back byte for byte). When the root process exits while background descendants still run in its stop handle, the record is kept with `detached: true` so a later `workspace.cancel`, `workspace.unmount`, or `sandbox.remove` can still end them (`ExecRecord::active` keeps a detached record active while its handle has running processes). Kept on the side that keeps the Workspace's record: the home on `native`, a worker's root elsewhere. `record::running` lists the active records for `sandbox.get`'s `running`; it reads only. | [`record/exec.rs`](../../../../control/crates/layerfs-sandbox/src/record/exec.rs) |
| Environment | A `namespaces` command starts from its image's configured `Env` (recorded at the Sandbox's create), over the container search path, then LayerFS's `HOME`, then the caller's `env` ([Backends: Command environment](backends.md#backendnamespaces-linux-namespaces-and-the-helper)). For `Process` (`process`), caller variables are cleared except `PATH`; on macOS `RUSTUP_HOME`, `CARGO_HOME` and `GIT_CONFIG_GLOBAL` are passed from the caller's environment or `HOME` (`~/.rustup`, `~/.cargo`, `~/.gitconfig` or XDG `git/config`) when present and not overridden by `request.environment`. Those are the caller's own writable directories, not copies, so `cargo install`, `rustup update` or git writes change the host toolchain. | [`instance/exec.rs`](../../../../control/crates/layerfs-sandbox/src/backend/process/instance/exec.rs) |
| Command settings | A `namespaces` command's process takes the umask, nice value, CPU affinity and `RLIMIT_*` limits of the process that asked for it (the caller on the host machine, the worker on another machine), and the Sandbox's outer init stage restores the default signal handling its creator could have changed before it starts anything; an ignored `SIGCHLD` would otherwise leave every Exec waiting for an end the kernel reaped without a word. The command starts with descriptors 0-2 only. | [Backends: Commands](backends.md#backendnamespaces-linux-namespaces-and-the-helper) |
| Duplicate id | A live record of the id is `Exists`, found by path, with no scan. | `Running::start` |
| Stop handle | `{ cgroup: { path } }` (namespaces: `<sandbox cgroup>/ws-<workspace>/exec-<exec>`) or `{ group: { pgid, pid, pid_start, pid_boot } }` (process; a descendant that calls `setsid` leaves the process group and escapes cancel); written while the process that becomes the command waits in it, and only then does the command run. | `stop_value` in `exec/record.rs`, [Backends](backends.md#runtimecancelrs-stop-handles) |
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
| Unmount or remove with records | `workspace.exec` never takes the Sandbox folder discovery lock (`discovery::guard`), so commands do not wait behind a stalled mount. Workspace unmount marks the Workspace closed, then stops the command of every record, with a shared deadline and without the Sandbox record lock (`settle_until`), so a caller that stands still while it holds that lock keeps no command alive. A command that starts at the same time records its handle before it looks for the mark (`Running::spawned`): the unmount finds the handle, or the command ends itself. A Workspace no daemon serves any more (a gone or ended daemon's, a mount that was never made) is closed by one function, `record::discovery::close`: commands stopped, output removed, records last. An unmount and the end of a daemon stop the commands while their mounts still stand, and again once the mounts are gone (`settle_mounted`, then `settle_until`): only then ends one that waits on such a mount, or the command that itself calls the unmount. Sandbox removal refuses while commands run unless forced; the removal itself then marks every Workspace closed and stops what still started, before its first effect. On macOS, only when all that is left of them was sent `SIGKILL` are the mounts of its dead daemons cleared, and the rest ended once more: a command that waits on such a mount ends only then. Keep the cleanup record through settlement. | [`exec/settle.rs`](../../../../control/crates/layerfs-sandbox/src/exec/settle.rs) |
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
| Operations | Ten internal host ops, one table (`OPS`): `sandbox.create`, `sandbox.close` (what `sandbox.remove` sends), `sandbox.list_workspaces`, `backend.daemon.connection_failures`, `workspace.mount`, `workspace.exec`, `workspace.cancel`, `workspace.commit`, `workspace.destroy` (what `workspace.unmount` sends), `backend.daemon.workspace.status`. A worker runs exactly these. | [`machine/call.rs`](../../../../control/crates/layerfs-sandbox/src/route/machine/call.rs) |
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

Workspace unmount shares one five-second admission budget across discovery
and recovery calls. Under the sibling guard it locks the existing binding
inode exclusively. A concurrent unmount gets `Busy`. Exec shares that inode
from its status observation until command registration. No separate unmount
lease is created. The caller releases the discovery turn during daemon I/O,
except when draining under an enclosing close. After the status probe it
rechecks the binding, inode and daemon instance before acting.

Caller death releases the descriptor. A subsequent explicit call consults
the exact daemon token. A later revoke fences an older, unused ticket.
Missing proves departure but cannot prove a Commit outcome. A lost reply
never automatically triggers another detach. The live binding remains
until command cleanup succeeds. Only unresolved Store or Commit evidence
survives unlink, addressable by exact Workspace id. A replacement using
the old path never inherits that evidence.
