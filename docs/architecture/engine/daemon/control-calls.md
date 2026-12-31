# Control calls

> **Status:** Current architecture guide for LayerFS 2.0.0; maintained with the source.

What each control request does inside the daemon, within [Daemon](README.md): the registry, Mount and Attach, status, the NFS export, Unmount and forced teardown, and how failures are reported.

| | |
| --- | --- |
| Source | [`engine/crates/layerfs-daemon/src/workspace`](../../../../engine/crates/layerfs-daemon/src/workspace) |

The records themselves (tags, replies, value shapes) are defined once in
[Bridge](../bridge/README.md). `Service::execute_control` runs each request
once on its connection's worker thread; a refusal is
`Reply::Refused(ControlRefusal)`, including after a failed detach
([`serve.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/route/serve.rs)).

| `Request` | Daemon action | Source |
| --- | --- | --- |
| `Mount` | Bind: overlay file, pool mount closing token (readers borrowed per demand from the daemon pool, none opened at mount), registry entry. Its `target` is a Branch id or, `BindTarget::Named`, a project and Branch name; a named bind finds the Branch by project and Branch name on the Store's writer (PostgreSQL) or a pooled reader borrowed for the lookup (SQLite); a miss withdraws the admission | [`dispatch.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/route/dispatch.rs), [`run.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/bind/run.rs) |
| `Attach` | Kernel mount over FUSE or NFS; an `Attach` with a `name` uses the Workspace's name as the mount home folder. `Attach { target: Some(path) }` (host mode `--path`) mounts on an explicit directory instead: `checked_mount_target` (absolute, no `.`/`..`, not `/`, at most `MOUNT_DIRECTORY_LIMIT` bytes) before send; the daemon refuses `Invalid` at `attach:target`, before any effect, a target that is missing, a symbolic link, not a directory, already a mount point (its device differs from its parent's), on 9p (Linux; WSL2 serves the Windows drives under `/mnt` with it, and fusermount3 mounts on none), not empty, or held by another Workspace of this daemon, adopts it under its canonical path (Ready's `directory`) and holds it (`Targets::reserve`: every filesystem check runs outside the daemon's target lock, which is held only to read or insert into the held set, so a target under a hung mount stalls only its own attach and a release never waits on I/O; two attaches that pass the checks meet at the insert, the second refused), until that Workspace's kernel is known detached or its binding goes (a retained or uncertain attach keeps it held); a binding that cannot take the hold refuses the attach before any kernel effect, and a poisoned registry answers `Poisoned`. Known gap, a documented follow-up: the mount-point check compares `st_dev` with the parent only, so a bind mount of the same filesystem is not detected; never creates it and never removes it at unmount or on a failed attach; a name it also carries plays no part in the path. `Attach { writeback: true }` negotiates the FUSE writeback cache; the NFS route, a daemon without FUSE serving and a kernel that does not offer it refuse `SdkRefused` `Unsupported` (detail `phase: attach:writeback`, `released`), after an unmount released the bind, since the caller sends none: with discard when no kernel connection or export ever served the binding (its overlay holds only its bind's marker-frontier whiteouts), so `released: false` then means only a failed close; without discard for one served before, kept with `released: false` when it has changes. `Attach { allow_other: true }` (a host mount's `--allow-other`, #1207) adds `allow_other` to the `fuse-user` route's `fusermount3` options; it is refused the same way at `attach:allow-other`, before any kernel effect, when the daemon's mounts are not `Mounting::User` or `/etc/fuse.conf` does not hold `user_allow_other` (read by `layerfs_os::share`; the message names the line and `share::ADD_USER_ALLOW_OTHER`, the commands that add it safely, #1227). Only a binding a plain Attach could still admit is released; any other (attached, busy or in custody) is refused as a second Attach is, with no effect | [`attach.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/fuse/attach.rs), [`export.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/export.rs), [`kernel.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/kernel.rs), [`writeback.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/writeback.rs) |
| `Drain` | A writeback Workspace: write out the kernel's dirty pages of every file open for writing, each opened by a name the kernel gave it ([FUSE](../kernel-routes/fuse.md#writeback-mounts)), answered `Drained(token)`; a refusal is at `drain`: `Busy` for a file it cannot reach, `Failed` for a failed `fsync` ([FUSE](../kernel-routes/fuse.md#writeback-mounts)). A Workspace served over NFS: the host's client writes back what it holds, the same flush a Commit starts with, on macOS in a helper that is ended after `HELPER_WAIT` (`flush_client`), refused `Failed` at `drain`; nothing while the Workspace is not `Idle`. Nothing for any other bound Workspace. The control route sends it before `Status`; the reserved recovery slot serves it as it serves `Status`. On a writeback mount it lasts as long as the kernel's write-out of the dirty bytes | [`writeback.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/writeback.rs), [`flush.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/flush.rs) |
| `Commit` | A writeback Workspace drains first ([Commit](../commit/README.md)); capture, construct, merge or publish, install; after the answer, what the released reader left is handed to the [reclaim thread](../overlay/lifetimes.md#maintenance) | [`dispatch.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/route/dispatch.rs) |
| `Status` | Observe; settle nothing | [`get.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/status/get.rs) |
| `RevokeForUnmount`, `DetachRevoked` | Revoke the exact generation, then detach with its ticket. | [Unmount](#unmount) |
| `ReleaseUnattached`, `ResumeRelease` | Release an idle binding or resume a refused cleanup after detach. | [Unmount](#unmount) |

## Registry

```text
Service.entries: Mutex<BTreeMap<WorkspaceId, Entry>>
  Entry::Binding                 a Mount in progress (Busy to others)
  Entry::Bound(Binding)
    kernel:    Unattached | Ready (FUSE) | Exported (NFS)
    workspace: Arc<BoundWorkspace>    snapshot: BranchSnapshot
    work:      Idle | Commit | Mount | Broken
    retirement: detach result, retry and outstanding cleanup when revoked
    epoch:     +1 on every transition   published: Option<CommitOutcome>
```

| Rule | Source |
| --- | --- |
| A token is `(WorkspaceId, namespace)`; a stale namespace is refused, never redirected | [`registry.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/registry.rs) |
| Admission requires `Idle` and marks the activity inside the lock; `Uncertain` or `LocalFailure` answers `Unknown` with the retained publication | [`registry.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/registry.rs) |
| An unresolved Commit stops local use. Keep its publication knowledge for status and teardown. A successful writeback fold finishes within the original call and keeps the second merge base. | [dispatch.rs](../../../../engine/crates/layerfs-daemon/src/workspace/route/dispatch.rs) |
| Mount checks, inside the lock, that no entry exists and capacity remains, then inserts `Entry::Binding` | [`dispatch.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/route/dispatch.rs) |
| The registry is the sole authority for which kernel connection an entry owns | [`kernel.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/kernel.rs) |
| A Commit whose captured reader or operation owner could not be released leaves `LocalFailure`; nothing later is admitted past it | [`dispatch.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/route/dispatch.rs) |
| An admitted operation (`Commit`, `Attach`, NFS export, `DetachRevoked`) holds the one `UnwindGuard` (retirement for `Commit`, custody otherwise); `Commit` records any known publication immediately after `run` so unwinding during invalidation or post-run steps transitions `Committing` to `LocalFailure` + `published` instead of `Uncertain`. NFS teardown works on a clone of the entry's `Exported`, so one that unwinds leaves the live export in the entry, revoked, and the entry `Uncertain`; a `Leaving` panic settles out of active (`Busy`) state | [`registry.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/registry.rs), [`dispatch.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/route/dispatch.rs), [`custody.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/custody.rs) |
| A poisoned registry authorizes no further product operation | [`failure.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/failure.rs) |

## Mount and Attach

[Attach](../../../../engine/crates/layerfs-daemon/src/workspace/route/attach.rs)
admits both routes, reserves the target, reads the root and prepares serials
in one Workspace operation. NFS creates its directory before requesting the
engine mount. FUSE creates it during session attach. Neither route creates
or removes an adopted directory. A clean refusal releases the reservation.
An unknown outcome keeps it with the binding.

```text
Mount                                  Attach (FUSE, Linux)
 registry: absent? capacity?            admit: Idle + Unattached
   insert Entry::Binding                root serial of the bound base
 Store::bind(owner, workspace, branch)  prepare_serials (before any
   copy template -> <n>.sqlite,           kernel request can create)
   pool mount token (no open)           kernel_mount_named(root, writeback)
 Entry::Bound { Idle, Unattached,       MountRequests::new(mount)
   epoch 1 }                            KernelSession::attach: mount,
 reply Bound { token, binding }           handshake, every loop entered
                                        Kernel::Ready, reply Ready
```

| Attach outcome | Entry afterwards | Source |
| --- | --- | --- |
| Ready | `Kernel::Ready`, `Idle` | [`attach.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/fuse/attach.rs) |
| Failed before any owner remains | Engine mount revoked, `Unattached`, `Idle` | same |
| Engine mount outcome unknown | `Attaching`, `Uncertain`; never a second attachment | same |
| Attach cleanup cannot establish detach | The daemon reports the failure and preserves uncertain ownership | same |

`ReadyMount` carries the token, the mount directory (a new child of the
mount home, or an adopted target's canonical path) and the negotiated
`MountReceipt`. The kernel side is in
[Kernel routes](../kernel-routes/README.md).

## Status

A change report, whole or by the page, lists the rows a Workspace holds above
its last saved Commit: those of the active generation and, while a Commit runs
or a refused one folds back, the rows that Commit captured. Of two rows for one
name or inode the upper one counts. So a change stays in the report until the
Commit that captured it is saved.

The counts of `Status` and of the list of Workspaces cover the same rows, from
counters and without a scan. A name or inode changed again after the capture is
in both generations and can count twice until that Commit is saved or its rows
are back. A conflicted merge is in no row and in no count
([`types.rs`](../../../../engine/crates/layerfs-overlay/src/contract/types.rs),
`uncommitted`).

Each row is named by its path in the Workspace's tree as it is now. Folders are
found from the changed names, the kernel's own links and the names the Store
has on record for saved trees, each checked against the committed tree
([`places.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/status/places.rs)).
A name that is not on record, as after a compaction of the Store, is found by
reading the folders of the committed tree until none is missing. That is exact,
it costs about 0.2 s in a tree of 16,000 folders, and the next report pays it
again. A path filter keeps the entries at or below its path; an inode with
several names is listed by one of them there. A name of a removed folder is an
entry only when nothing has its path now
([`gone.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/status/gone.rs)).

A Commit whose merge conflicted leaves the merge as the local base, in no row,
until a later Commit publishes it: the report is `partial` until then. It is
`partial` too when a Commit was saved while it was read, and lists nothing
then, and when a path was not found. A report for one path is also `partial`
when anything in the Workspace changed while it was read, because a name that
moved meanwhile may be missing from it. Each page checks its own reads
([`changed.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/status/changed.rs)).

| Call | Reads | Settles |
| --- | --- | --- |
| `Status(token)` | Registry copy (binding, activity, last publication, `MountStatus` from the receipt and attachment state, without sampling request or loop counters) and one engine `observe_state()` job, which drains no queued maintenance (#679); `local` carries its base root and dirty counts | Nothing; a failed engine read leaves `local` absent and its cause in the daemon's observation records |

Source: [`get.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/status/get.rs),
[`kernel.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/kernel.rs).

## Broken Workspaces

A Workspace is broken when a failed kernel request stopped its FUSE mount
(`Kernel::stopped_by`) or its overlay failed for good (`OwnerClient::broken`:
an unsafe SQLite error, a `COMMIT` that failed for another reason than
space, a failed `ROLLBACK` or space observation, a maintenance step that
failed for another reason than space, or a panic). `Binding::broken` gives
its cause; it marks only that Workspace (#469 steps 3–4).

| Call on a broken Workspace | Answer | Source |
| --- | --- | --- |
| `Commit`, `Attach` | `Refused { Failed, phase: "workspace:broken", detail: <cause> }`, before any effect | [`registry.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/registry.rs) `refuse_broken`, `broken` |
| `RevokeForUnmount`, `DetachRevoked` | Preserve any known publication. A Commit whose outcome is unknown stays unknown. If the broken overlay refuses kernel revocation, the references go with its file. | [close.rs](../../../../engine/crates/layerfs-daemon/src/workspace/teardown/close.rs) |
| `Status`, `sandbox.list_workspaces`, `sandbox.doctor_workspaces` | `WorkspaceStatus.broken`, `broken`/`brokenCause`, the row's `broken` | [`get.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/status/get.rs), [`list.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/status/list.rs), [`doctor.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/status/doctor.rs) |

Other Workspaces of the daemon, new mounts and Store file calls go on: no
failure of one Workspace refuses a mount (the former `mount:debt`). A broken
Workspace's `Uncertain` activity does not make Hello's `store_session`
`Uncertain` (`store_custody_uncertain`). Failed FUSE requests remain owned until drain.

## Export

The NFS route (always on macOS; `route = nfs` on Linux) shares the
registry, Workspace calls and Store steps with FUSE; only the kernel half
differs. The entry keeps its `Exported` and a shared reference to the same
helper configuration from Attach through flush, detach and shutdown. The
entry releases the export once the server has stopped and the engine mount
is revoked. A client detach that is not established
leaves it there, revoked, and answers `unmount:still_mounted`. An NFS call
that panics fences its export (every later call answers `NFS3ERR_IO`),
revokes its Workspace's publication and breaks that Workspace alone
([NFS](../kernel-routes/nfs.md#a-call-that-panics)).

| Step | NFS route | Source |
| --- | --- | --- |
| Attach | Serve the engine mount as one loopback NFSv3 export on a fresh port, under a fresh random path that admits its client ([who can reach it](../kernel-routes/nfs.md#who-can-reach-an-export)); the client mounts it with the mount helper; Ready only after the helper reports the mount, and the host's mount table is read once to record whether the mount is listed. The receipt names the `Nfs` route and `mount_id` = the port | [`export.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/export.rs) |
| Commit | Flush first (flush helper, or the export volume's own flush: `sync_volume_np(<dir>, SYNC_VOLUME_WAIT)` on macOS, `sync(2)` elsewhere; a failed flush refuses the Commit as `Failed` at `commit:flush`), close the export's descriptors, run the unchanged Commit; after an install of another root, close them again | [`export.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/export.rs), [`flush.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/flush.rs), [`invalidate.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/fuse/invalidate.rs) |
| Unmount | Force the client unmount once, then stop the export and close when safe. A failed helper can leave the export serving under retained custody. | [NFS](../kernel-routes/nfs.md) |
| Helper run | One attempt, at most `HELPER_WAIT` 60 s, then killed and reported; a child still unreaped past `REAP_WAIT` 5 s enters the retained queue and is polled by its one background reaper | [`helper.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/helper.rs), [`process/retained.rs`](../../../../engine/crates/layerfs-os/src/process/retained.rs) |

## Unmount

Public unmount permanently destroys the Workspace and discards uncommitted edits.

1. `RevokeForUnmount(token)` closes admission and revokes publication
   authorization for this generation. A refusal leaves commands alone.
2. `DetachRevoked(token, ticket)` consumes the single-use ticket under the
   registry lock. The same lock acquisition selects logical Close, takes
   the FUSE session or clones the NFS export. The daemon drops the lock
   before running any of those operations.
   A fresh revocation invalidates an earlier ticket, so
   a delayed packet cannot consume a newer retry. A transaction authorized
   earlier can still publish. At ticket consumption, include any publication
   the original Commit has reported for this generation, even if it arrived
   while a refused detach was retained. Report unknown outcomes without
   replaying them. Only after evidence of a detach attempt does Control
   settle that generation’s commands. A lost reply alone proves neither
   detach nor cleanup.
3. An unattached generation with deferred cleanup reports `UnmountPending`.
   For attached instances inspect `ForceUnmounted.cleanup`. The old
   instance stays fenced until the last worker releases its resources.
   The registry keeps the ticket after detach to identify public cleanup.
   Under the registry lock, either the running Commit inherits the close
   or detach schedules a worker. The owner takes the pending close once
   and runs it outside the lock.
4. Skip queued overlay reclamation and delete the private backing file as
   a whole after safe close. Protect shared objects through uncertain
   remote publication.

Only a staged ticket or confirmed retryable custody permits recovery after a
lost detach reply. FUSE takes its session during detach and restores it on
confirmed refusal. NFS reports mounted until shutdown begins. Only
`detached` confirms detach. Check activity and failure separately.
Unknown Commit knowledge alone never authorizes another detach.
Control compares the persisted witness before adding elapsed time to an
abandoned call's diagnostics, including for old records without attempt IDs.
It checks the witness, Workspace token and daemon instance again under
the discovery turn after probing. A deleted or superseded witness cannot
authorize revocation, command settlement or a release. The generation lease
covers resuming a saved release and completing its local cleanup. For an
already retired generation, an explicit repeat by ID holds the lease while
probing and rechecks the saved receipt and daemon before resuming release.

A definite Attach refusal leaves no discovery record. ReleaseUnattached
checks for an idle logical binding and waits for Close. It cannot detach
a kernel mount or acknowledge deferred cleanup.

After a definite refusal during cleanup of a detached generation,
`ResumeRelease` resumes that release. It does not repeat the kernel detach.
The machine retains the original receipt, including any known publication.
Older records may name earlier refusal phases. Reading a record never
authorizes replay of the original request.

## Force

A broken Workspace can close over a failed Commit.
Admission copies its original publication or unknown outcome before changing
the activity. For deferred logical cleanup, `UnmountPending` carries that
knowledge. A mounted Workspace reports it in the forced receipt.
Closing never rechecks the Branch head.
A failed close keeps that Commit knowledge for the next call. Once closed,
a namespace retirement error retains the original reply with that knowledge.

The daemon revokes the original generation under the registry lock. A
running Commit may finish an already authorized dispatch; its remaining
publication attempts are fenced.

For a FUSE mount the daemon binds the abort control at Attach. After
revocation, `DetachRevoked` writes the bound abort control at most once,
stops request service and immediately attempts lazy detach (`MNT_DETACH` or
`fusermount3 -uz`) before waiting for workers, verifying `/proc/self/mountinfo`.
A failed detach (`unmount:still_mounted`) keeps the stopped session, target
reservation and revocation so a later ticketed unmount can retry detach against
the same token and mount identity. After confirmed detach, a pending FUSE drain
or running Commit keeps the old generation charged against the namespace limit
and returns `Held`, joining pending workers before revoking kernel references,
closing the overlay, reader and Store intent.

For NFS the daemon runs the forced client helper once and verifies the mount
table even after a zero exit. When the detach cannot be established it keeps
the export in the entry, revoked, marks the entry `Uncertain` and answers
`unmount:still_mounted`: `Failed` when a later ticketed unmount of the same
generation may ask the helper again, `Unknown` when it may not. The helper
rules below decide which. After confirmed detach the accept thread closes
and joins the connections and releases all holdings. An inline call waits
up to `ExportServingConfig::drain_wait` (five seconds by default). Pending
cleanup returns `Held`. The running Commit or the retirement worker waits
for the same completion before releasing the generation and its Store intent.

| `ForceUnmounted` field | Values | Meaning |
| --- | --- | --- |
| `abort` | `Written`, `Short`, `Failed` | The one abort write |
| `commit` | `Absent`, `Published(outcome)`, `Unknown` | Knowledge of this generation’s publication |
| `cleanup` | `Held`, `Gone`, `Unobserved` | The one cleanup observation, below |

FUSE and NFS return `Held` while a Commit or worker owns the pending Close.
After kernel teardown, both routes close the binding and observe cleanup once.
Neither Status nor the unmount reply carries counters. Live FUSE work and NFS
activity are observed in process. The FUSE drain counters stay in the
in-process `Drained` receipt, and a traced call's FUSE observation carries
them in its own sections: 24 the receive loops, 25 the requests (active,
retained, completed), 26 the opcodes and 27 the abort. An NFS (`Exported`)
Workspace has no kernel observer, so those sections are `unavailable` for
it; nothing stands in for its final join.

| `ForcedCleanup` | Meaning | Source |
| --- | --- | --- |
| `Held` | The file is not deleted yet: a worker, reader, capture or other owner still holds the generation, or its deletion is pending. Close can still be pending. | [Registry](#registry) |
| `Gone` | Connection closed and file deleted by the roster | [`workspaces.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/roster/workspaces.rs) |
| `Unobserved` | The one observation failed, a failed deletion among its causes | [`close.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/teardown/close.rs) |

The roster's observation is one bit, whether the file is gone. A closed
Workspace whose file is not deleted yet stays visible and keeps its slot of
the owner's `namespaces` capacity, so a Mount past it is refused `Capacity`
at once; a failed deletion keeps the slot and its observation answers the
original cause ([`broken_workspace_isolation.rs`](../../../../engine/crates/layerfs-daemon/tests/broken_workspace_isolation.rs)).

| Rule | Source |
| --- | --- |
| The abort write uses the connection's own control, bound from the daemon's `fusectl` tree at Attach. A failed bind prevents Ready and starts attach cleanup. On detach, FUSE writes the bound control once when available, stops service and attempts lazy detach even if the write failed | [`forced.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/teardown/forced.rs), [`startup/serving.rs`](../../../../engine/crates/layerfs-daemon/src/application/startup/serving.rs), [FUSE teardown](../kernel-routes/fuse.md) |
| NFS uses `umount -f` on macOS and `umount -f -l` on Linux and verifies the mount table even on exit status zero. A failed lazy detach cannot be established from the mount table. Only a refused detach whose helper returned its own exit status records `Retirement::retry` and admits another attempt with a fresh ticket of the same generation. A timeout or signal leaves the outcome unknown: `unmount:still_mounted` answers `Unknown`, and a later unmount is refused `Unknown` at `force:admission` before any helper runs | [NFS](../kernel-routes/nfs.md), [export.rs](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/export.rs) |
| A helper past `KILL` and `REAP_WAIT` enters the retained queue, whose one background thread reaps and records its exit (shared with the macOS driver's `umount -f`). Its bound is one thread and 64 recorded exits, not time: a child whose exit never comes keeps that thread polling for as long as the custody lasts, because a deadline would drop the only handle that can reap it. For tests only, `ExportServingConfig` adds `mount_table`, `reap_wait` and `helper_wait`, and `ExportServing::reaped_helpers` reads observed exits | [`export.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/export.rs), [`process/retained.rs`](../../../../engine/crates/layerfs-os/src/process/retained.rs) |
| An uncertain Commit remains unknown unless the original publisher supplies a definite result. Unmount never republishes | [Force](#force) |
| On the NFS route the force helper is the abort | [`export.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/export.rs) |
| Outside Linux without NFS the guard runs and the call is refused (`kernel serving requires Linux`) | [`forced.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/teardown/forced.rs) |

## Failure

| `Failure` | Wire form | Source |
| --- | --- | --- |
| `Rejected(code, detail)` | `ControlRefusal`, phase `admission` | [`failure.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/failure.rs) |
| `Kernel(KernelFailure)` | Its code and stable phase (`attach:mount`, `unmount:still_mounted`, `mount:ending` (`Busy`: the daemon decided its idle ending; start another), `workspace:broken` (`Failed`, the detail is the cause; [above](#broken-workspaces)), ...), detail at most 2 048 bytes | [`failure.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/failure.rs), [`receipts.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/receipts.rs) |
| `History`, `Commit`, `Bind`, `Owner`, `Workspace` | `Busy`, `HeadMoved` (with `MovedState`), `Missing`, `Capacity`, `Invalid`, `Failed` or `Unknown`; a known publication travels in `published` | [`failure.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/failure.rs) |
| `Poisoned` | `Unknown`, phase `registry` | same |
| `After { cause, original }` | The original success is kept beside the later failure | [`receipts.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/receipts.rs) |

A failure whose code is `Unknown` is `uncertain()`. The worker closes its
connection after the reply. The daemon classifies failures by code and phase
and never parses the detail text.

## Related

- [Daemon](README.md): connections, phases and the operator methods.
- [Bridge](../bridge/README.md): every request and reply record.
- [Commit](../commit/README.md): what `Commit` runs.
- [Overlay](../overlay/README.md) and [Overlay lifetimes](../overlay/lifetimes.md): what `Held` and `Gone` observe.
- [Kernel routes](../kernel-routes/README.md), [FUSE](../kernel-routes/fuse.md), [NFS](../kernel-routes/nfs.md): attach, detach, drain and abort.
- [Control: Sandboxes](../../control/sandboxes/README.md): the caller of these requests.

A confirmed writeback publication whose local install was refused can finish
by folding the capture back in the original call. The daemon returns
`Committed { folded: true }`, with `merged` retaining merge decisions when it
merged. Workspace Commit
returns its ordinary publication result and a `warning` that the local base
did not advance. Unknown publication never takes this path.
