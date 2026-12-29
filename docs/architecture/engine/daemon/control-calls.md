# Control calls

> **Status:** Current architecture guide for LayerFS 2.0.0; maintained with the source.

What each control request does inside the daemon, within [Daemon](README.md): the registry, Mount and Attach, status, the NFS export, Unmount and forced teardown, and how failures are reported.

| | |
| --- | --- |
| Source | [`engine/crates/layerfs-daemon/src/workspace`](../../../../engine/crates/layerfs-daemon/src/workspace) |

The records themselves (tags, replies, value shapes) are defined once in
[Bridge](../bridge/README.md). `Service::execute_control` runs each request
once on its connection's worker thread; a refusal is
`Reply::Refused(ControlRefusal)` and a stop after an effect is
`Reply::Retained(TeardownCustody)`
([`serve.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/route/serve.rs)).

| `Request` | Daemon action | Source |
| --- | --- | --- |
| `Mount`, `MountNamed` | Bind: overlay file, pool mount closing token (readers borrowed per demand from the daemon pool, none opened at mount), registry entry. `MountNamed` finds the Branch by project and Branch name on the Store's writer (PostgreSQL) or a pooled reader borrowed for the lookup (SQLite); a miss withdraws the admission | [`dispatch.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/route/dispatch.rs), [`run.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/bind/run.rs) |
| `Attach`, `AttachNamed`, `AttachWith` | Kernel mount over FUSE or NFS; `AttachNamed`, and `AttachWith` when it carries a name, use the Workspace's name as the mount home folder. `AttachWith { target: Some(path) }` (host mode `--path`; record kind 23, while a target-less `AttachWith` keeps kind 22; with `allow_other: true` they are kinds 25 and 24, so a default attach's bytes are unchanged) mounts on an explicit directory instead: `checked_mount_target` (absolute, no `.`/`..`, not `/`, at most `MOUNT_DIRECTORY_LIMIT` bytes) before send; the daemon refuses `Invalid` at `attach:target`, before any effect, a target that is missing, a symbolic link, not a directory, already a mount point (its device differs from its parent's), on 9p (Linux; WSL2 serves the Windows drives under `/mnt` with it, and fusermount3 mounts on none), not empty, or held by another Workspace of this daemon, adopts it under its canonical path (Ready's `directory`) and holds it (`Targets::reserve`: every filesystem check runs outside the daemon's target lock, which is held only to read or insert into the held set, so a target under a hung mount stalls only its own attach and a release never waits on I/O; two attaches that pass the checks meet at the insert, the second refused), until that Workspace's kernel is known detached or its binding goes (a retained or uncertain attach keeps it held); a binding that cannot take the hold refuses the attach before any kernel effect, and a poisoned registry answers `Poisoned`. Known gap, a documented follow-up: the mount-point check compares `st_dev` with the parent only, so a bind mount of the same filesystem is not detected; never creates it and never removes it at unmount or on a failed attach; a name it also carries plays no part in the path. `AttachWith { writeback: true }` negotiates the FUSE writeback cache; the NFS route, a daemon without FUSE serving and a kernel that does not offer it refuse `SdkRefused` `Unsupported` (detail `phase: attach:writeback`, `released`), after an unmount released the bind, since the caller sends none: with discard when no kernel connection or export ever served the binding (its overlay holds only its bind's marker-frontier whiteouts), so `released: false` then means only a failed close; without discard for one served before, kept with `released: false` when it has changes. `AttachWith { allow_other: true }` (a host mount's `--allow-other`, #1207) adds `allow_other` to the `fuse-user` route's `fusermount3` options; it is refused the same way at `attach:allow-other`, before any kernel effect, when the daemon's mounts are not `Mounting::User` or `/etc/fuse.conf` does not hold `user_allow_other` (read by `layerfs_os::share`; the message names the line and `share::ADD_USER_ALLOW_OTHER`, the commands that add it safely, #1227). Only a binding a plain Attach could still admit is released; any other (attached, busy or in custody) is refused as a second Attach is, with no effect | [`attach.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/fuse/attach.rs), [`export.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/export.rs), [`kernel.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/kernel.rs), [`writeback.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/writeback.rs) |
| `Drain` | A writeback Workspace: write out the kernel's dirty pages of every file open for writing, each opened by a name the kernel gave it ([FUSE](../kernel-routes/fuse.md#writeback-mounts)), answered `Drained(token)`; a refusal is at `drain`: `Busy` for a file it cannot reach, `Failed` for a failed `fsync` ([FUSE](../kernel-routes/fuse.md#writeback-mounts)). A Workspace served over NFS: the host's client writes back what it holds, the same flush a Commit starts with, on macOS in a helper that is ended after `HELPER_WAIT` (`flush_client`), refused `Failed` at `drain`; nothing while the Workspace is not `Idle`. Nothing for any other bound Workspace. The control route sends it before `Status`; the reserved recovery slot serves it as it serves `Status` and `Unmount`. On a writeback mount it lasts as long as the kernel's write-out of the dirty bytes | [`writeback.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/writeback.rs), [`flush.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/flush.rs) |
| `Commit` | A writeback Workspace drains first ([Commit](../commit/README.md)); capture, construct, merge or publish, install; after the answer, what the released reader left is handed to the [reclaim thread](../overlay/lifetimes.md#maintenance) | [`dispatch.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/route/dispatch.rs) |
| `Status`, `Locate` | Observe; settle nothing | [`get.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/status/get.rs) |
| `Unmount` | Without discard, refuse Broken, drain dirty pages, flush the export and check dirty paths and unreported write-out errors. Discard can end a broken mount. Neither call installs an earlier Commit. | [normal.rs](../../../../engine/crates/layerfs-daemon/src/workspace/teardown/normal.rs) |
| `ForceUnmount` | Revoke this generation, attempt detach and report any pending cleanup | [Force](#force) |

## Registry

```text
Service.entries: Mutex<BTreeMap<WorkspaceId, Entry>>
  Entry::Binding                 a Mount in progress (Busy to others)
  Entry::Bound(Binding)
    kernel:    Unattached | Attaching | Ready | Leaving
               | Exported | ExportLeaving | ExportKept      (NFS)
    workspace: Arc<BoundWorkspace>    snapshot: BranchSnapshot
    activity:  Idle | Committing | Closing | Attaching
               | Uncertain | LocalFailure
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
| An admitted operation (`Commit`, `Attach`, NFS export, `Unmount`, `ForceUnmount`) holds a `CustodyGuard`, NFS teardown before `detach` completes holds an `ExportGuard`, and FUSE teardown holds a `SessionGuard` (pre-detach / `abort`) and `DrainedGuard` (`Revoke` / `Close`); `Commit` records any known publication immediately after `run` so unwinding during invalidation or post-run steps transitions `Committing` to `LocalFailure` + `published` instead of `Uncertain`, while unwinding `ExportGuard` or pre-detach `SessionGuard` retains the live export or `KernelSession` (`Evidence::Interrupted`) at `TeardownStage::Detach` (`detached = false`, `forceable = true`) and other `Leaving`/`ExportLeaving` panics move to retained custody instead of leaving the entry active (`Busy`) | [`registry.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/registry.rs), [`dispatch.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/route/dispatch.rs), [`custody.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/custody.rs), [`kernel_detach.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/teardown/kernel_detach.rs) |
| A poisoned registry authorizes no further product operation | [`failure.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/failure.rs) |

## Mount and Attach

```text
Mount                                  Attach (FUSE, Linux)
 registry: absent? capacity?            admit: Idle + Unattached
   insert Entry::Binding                root serial of the bound base
 Store::bind(owner, workspace, branch)  prepare_serials (before any
   copy template -> <n>.sqlite,           kernel request can create)
   pool mount token (no open)           job: kernel_mount(root)
 Entry::Bound { Idle, Unattached,       serving.register(mount)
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
| `Status(token)` | Registry copy (binding, activity, epoch, last publication, `MountStatus` from maintained counters: no syscall, SQL job or kernel request) and one engine `observe_state()` job, which drains no queued maintenance (#679) | Nothing; a failed engine read goes in `local_failure` |
| `Locate(workspace)` | Finds the token, then `Status` | Nothing |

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
| `Commit`, `Unmount` without `discard`, `Attach` | `Refused { Failed, phase: "workspace:broken", detail: <cause> }`, before any effect | [`registry.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/registry.rs) `refuse_broken`, `broken` |
| `Unmount { discard: true }` | Admitted also over its Commit custody (`Uncertain`, `LocalFailure`); neither the overlay's refused kernel revoke (`revoke_kernel`: the references go with the file) nor its refused logical close stops the teardown: the mount admission, Store reader and `gc_intent` are released and the namespace retired, which closes the connection and deletes the file | [`normal.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/teardown/normal.rs), [`operation.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/bind/operation.rs) `close_once` |
| `ForceUnmount` | The same teardown after the abort; its custody is relinquished (`CommitKnowledge::Unknown` for `Uncertain`, and for `LocalFailure` without a publication); an unattached one is closed logically | [`forced.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/teardown/forced.rs) |
| `Status`, `sandbox.list_workspaces`, `sandbox.doctor_workspaces` | `WorkspaceStatus.broken`, `broken`/`brokenCause`, the row's `broken` | [`get.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/status/get.rs), [`list.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/status/list.rs), [`doctor.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/status/doctor.rs) |

Other Workspaces of the daemon, new mounts and Store file calls go on: no
failure of one Workspace refuses a mount (the former `mount:debt`). A broken
Workspace's `Uncertain` activity does not make Hello's `store_session`
`Uncertain` (`store_custody_uncertain`). Failed FUSE requests remain owned until drain.

## Export

The NFS route (always on macOS; `route = nfs` on Linux) shares the
registry, Workspace calls and Store steps with FUSE; only the kernel half
differs. NFS can keep a failed client detach in `ExportKept`.

| Step | NFS route | Source |
| --- | --- | --- |
| Attach | Serve the engine mount as one loopback NFSv3 export on a fresh port, under a fresh random path that admits its client ([who can reach it](../kernel-routes/nfs.md#who-can-reach-an-export)); the client mounts it with the mount helper; Ready only after the helper reports the mount, and the host's mount table is read once to record whether the mount is listed. The receipt has `abi_major == 0` and `mount_id` = the port | [`export.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/export.rs) |
| Commit | Flush first (flush helper, or the export volume's own flush: `sync_volume_np(<dir>, SYNC_VOLUME_WAIT)` on macOS, `sync(2)` elsewhere; a failed flush refuses the Commit as `Failed` at `commit:flush`), close the export's descriptors, run the unchanged Commit; after an install of another root, close them again | [`export.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/export.rs), [`flush.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/flush.rs), [`invalidate.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/fuse/invalidate.rs) |
| Unmount | Without discard: a change known already answers `Dirty` at once and is not looked at again, since a Commit that holds it may end meanwhile. With none known: a Workspace that is not `Idle` is refused as admission would refuse it, else the same flush, on macOS in a child of the daemon's own program (`layerfs-daemon --flush-volume <dir>`, `ExportServingConfig::write_back`) under the helper limit below (in the daemon's own process, with no limit, once that program file is gone; a file replaced by a build from before this flag refuses the flush, so there commit, then unmount with `--discard`), then the dirty check, so a write a program finished before the call is found even while its file is open (a failed flush refuses `Failed` at `unmount:flush`, before any effect, unless the mount table no longer lists the mount). Helper unmount (busy is reversible), stop the export, revoke, Close. A failed or timed-out helper is settled by the mount table: a mount listed at Attach and gone now completes teardown once the helper has ended, while a still-listed one, an unreadable table or a helper still running keeps `Retained(Detach)` | [`export.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/export.rs), [`flush.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/flush.rs) |
| ForceUnmount | Force helper once, then the same teardown; also finishes an export kept at `Detach` whose client mount stayed | same |
| Helper run | One attempt, at most `HELPER_WAIT` 60 s, then killed and reported; a child still unreaped past `REAP_WAIT` 5 s enters the retained queue and is polled by its one background reaper | [`helper.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/helper.rs), [`process/retained.rs`](../../../../engine/crates/layerfs-os/src/process/retained.rs) |

## Unmount

Public unmount permanently destroys the Workspace. The checked `Unmount`
below is internal. A caller cannot select it to test dirtiness.

1. `RevokeForUnmount(token)` closes admission and revokes publication
   authorization for this generation. A refusal leaves commands alone.
2. `DetachRevoked(token, ticket)` consumes the single-use ticket. A fresh
   revocation invalidates a delayed ticket. Only after evidence of a detach
   attempt does Control settle that generation’s commands. A lost reply
   alone proves neither detach nor cleanup.
3. An unattached generation with deferred cleanup reports `UnmountPending`.
   For attached instances inspect `ForceUnmounted.cleanup`. The old
   instance stays fenced until the last worker releases its resources.
4. Skip queued overlay reclamation and delete the private backing file as
   a whole after safe close. Protect shared objects through uncertain
   remote publication.

Only a staged ticket or confirmed retryable custody permits recovery after a
lost detach reply. FUSE keeps Closing and a retained NFS export can report
Uncertain. Unknown Commit knowledge alone never authorizes another detach.

A definite Attach refusal leaves no discovery record. ReleaseUnattached
checks for an idle logical binding and waits for Close. It cannot detach
a kernel mount or acknowledge deferred cleanup.

### Internal checked close

The internal checked close rejects a running Commit and checks dirty
state unless discarding. A plain FUSE detach that returns `EBUSY`
preserves the serving session. A successful detach stops receipt of new
requests and starts a bounded drain. A copied mount that prevents the
loops from joining triggers a single abort. Pending workers retain their
resources until they finish. A failure after confirmed detach is reported
separately and never authorizes detaching a replacement.

### Dirty check

```text
state job: dirty_inodes, dirty_directory_entries, captured,
           consolidating, base_root
clean if all zero, no capture, nothing consolidating,
         base_root == binding root, no pending merge
else read the pages of `workspace status` (changed.rs, 257 rows each)
  until more than 256 changes are found or no row is left, with one
  pass over the changed names (pass.rs) for all pages at most;
  none, and nothing captured, folding, moved or pending: clean
state job again after the pages: active moved -> never clean, truncated
reply Dirty(DirtyReport { paths <= 256, inodes, entries,
                          pending_merge, truncated })
```

The check is an observation before admission; a write after it is closed
with the Workspace. The changes and their paths are those `workspace status`
lists, so a row that is no change (an unbound local inode, a base directory
with an unchanged mode, a name taken away and given back) neither refuses nor
truncates. The times of the folders that such names were taken from are lost
with the Workspace; a Commit would have kept them. An in-flight capture
(`captured`) or a failed Commit's capture folding back (`consolidating`)
refuses unmount and sets `truncated`, since its rows move while they are
read. A Commit that captures while the check reads does the same: the check
compares the active generation at its end with the one it began with, since the
Commit may have left a merge that conflicted as the local base, in no row.
If that Commit published, nothing it captured is left, and an Unmount with no
later change closes. The whole Unmount runs under a maintenance hold, and a
refused one hands the queue back to the reclaim thread as the hold ends
(#679, [`normal.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/teardown/normal.rs)).
Force skips it. Source:
[`dirty.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/status/dirty.rs).

## Force

The daemon revokes the original generation under the registry lock. A
running Commit may finish an already authorized dispatch. Its remaining
publication attempts are fenced. Revocation preserves the known result or
reports uncertainty. It never looks up a new Branch head to infer success.

FUSE stops service, writes the bound abort control at most once and
lazy-detaches the original mount before waiting for workers. A failed
detach keeps the stopped session and its name reserved. An explicit
retry must match the original token and mount identity. NFS verifies
the mount table after the helper returns.

After confirmed detach, a pending FUSE drain or Commit keeps the old
generation charged against the namespace limit. The daemon returns
`Held` and joins pending workers before closing the overlay, reader and
Store intent. A running Commit inherits cleanup. Other deferred work
uses at most one closer per charged generation. A replacement cannot
inherit the old generation’s commands or cleanup.

| `ForcedFacts` field | Values | Meaning |
| --- | --- | --- |
| `abort` | `Written`, `Short`, `Failed` | The one abort write |
| `detach` | `NotAttempted`, `Detached`, `Busy`, `Failed` | Kernel detach evidence independent of local cleanup |
| `commit` | `Absent`, `Published(outcome)`, `Unknown` | Knowledge of this generation’s publication |
| `fenced` | count | Terminal replies the drain made |

| `ForcedCleanup` | Meaning | Source |
| --- | --- | --- |
| `Held` | A worker, reader, capture or other owner still holds the generation. Close can still be pending. | [Registry](#registry) |
| `Queued` | Closed and ready for checked connection close | same |
| `Gone` | Connection closed and file deleted by the roster | [`workspaces.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/roster/workspaces.rs) |
| `Unobserved` | The one observation failed, or reported `Live` after a Close | [`forced.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/teardown/forced.rs) |

| Rule | Source |
| --- | --- |
| FUSE uses its bound abort control once when available, then tries lazy detach even if the write failed. | [FUSE teardown](../kernel-routes/fuse.md) |
| An export kept at `Detach` whose export and receipt are still held and whose forced facts are unset is forced by the one forced client unmount (`umount -f` on macOS, `umount -f -l` on Linux); a still-listed mount keeps `Retained(Detach)` with forced facts. On Linux that helper detaches lazily, so its failure never counts as a detach even when the table no longer lists the mount. A forced client unmount answered `busy` (#538) or failed (#1230) with its own exit status, kept as above, admits one more forced client unmount per later force (`ExportKept::restartable`); a helper killed at its deadline never does, reaped or not, nor one ended by a signal (`Ran::answered`, #1242) | [`forced.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/teardown/forced.rs), [`custody.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/custody.rs) `ExportKept::forceable` |
| Normal NFS `Unmount` keeps `Retained(Detach)` when Attach never saw the mount listed (`Exported::tracked` false), when the table still lists it or cannot be read (`detach_helper`), when the killed helper's exit was not observed (`Ran::ended`: a plain Linux `umount` leaves the table before the superblock's shutdown flushes through the export), or when the helper detaches lazily (`-l`/`--lazy` in its own words: the mount leaves the table before the kernel gives its superblock back, so the table proves nothing); the mount point itself is never resolved (`listed` compares the configured path and the name below canonical mount home) | [`export.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/export.rs), [`helper.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/helper.rs) |
| A helper past `KILL` and `REAP_WAIT` enters the retained queue, whose one background thread reaps and records its exit (shared with the macOS driver's `umount -f`). Its bound is one thread and 64 recorded exits, not time: a child whose exit never comes keeps that thread polling for as long as the custody lasts, because a deadline would drop the only handle that can reap it. For tests only, `ExportServingConfig` adds `mount_table`, `reap_wait` and `helper_wait`, and `ExportServing::reaped_helpers` reads observed exits | [`export.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/export.rs), [`process/retained.rs`](../../../../engine/crates/layerfs-os/src/process/retained.rs) |
| An uncertain Commit remains unknown unless the original publisher supplies a definite result. Unmount never republishes. | [Force](#force) |
| On the NFS route the force helper is the abort | [`export.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/export.rs) |
| Outside Linux without NFS the guard runs and the call is refused (`kernel serving requires Linux`) | [`forced.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/teardown/forced.rs) |

## Failure

| `Failure` | Wire form | Source |
| --- | --- | --- |
| `Rejected(code, detail)` | `ControlRefusal`, phase `admission` | [`failure.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/failure.rs) |
| `Kernel(KernelFailure)` | Its code and stable phase (`attach:mount`, `unmount:kernel`, `force:capability`, `mount:ending` (`Busy`: the daemon decided its idle ending; start another), `workspace:broken` (`Failed`, the detail is the cause; [above](#broken-workspaces)), ...), detail at most 2 048 bytes | [`failure.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/failure.rs), [`receipts.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/receipts.rs) |
| `Retained(TeardownCustody)` | NFS keeps the export, detach evidence and forced facts. The daemon decides whether an explicit retry can proceed. | [Export](#export) |
| `History`, `Commit`, `Bind`, `Owner`, `Workspace` | `Busy`, `HeadMoved` (with `MovedState`), `Missing`, `Capacity`, `Invalid`, `Failed` or `Unknown`; a known publication travels in `published` | [`failure.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/failure.rs) |
| `Poisoned` | `Unknown`, phase `registry` | same |
| `After { cause, original }` | The original success is kept beside the later failure | [`receipts.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/receipts.rs) |

| `TeardownStage` | First boundary not established |
| --- | --- |
| `Detach` 1 | Kernel detach was neither success nor the reversible `Busy` |
| `Join` 2 | Not every receive loop is known joined |
| `Owner` 3 | The connection owner or its exit watcher did not return |
| `Requests` 4 | Request ownership remains |
| `Lane` 5 | The mount's request owner was not released |
| `Revoke` 6 | Engine mount revocation refused or unknown |
| `Close` 7 | Logical Close refused or unknown |
| `Registry` 8 | The registry could not record the transition |
| `Abort` 9 | The forced abort write was short or failed |

A failure whose code is `Unknown` (and not `Retained`) is `uncertain()`:
its connection ends after the reply and the daemon keeps a retained
failure record ([Daemon](README.md)). The detail text is never parsed to
infer the category.

## Related

- [Daemon](README.md): connections, phases and the operator methods.
- [Bridge](../bridge/README.md): every request and reply record.
- [Commit](../commit/README.md): what `Commit` runs.
- [Overlay](../overlay/README.md) and [Overlay lifetimes](../overlay/lifetimes.md): what `Held`, `Queued` and `Gone` observe.
- [Kernel routes](../kernel-routes/README.md), [FUSE](../kernel-routes/fuse.md), [NFS](../kernel-routes/nfs.md): attach, detach, drain and abort.
- [Control: Sandboxes](../../control/sandboxes/README.md): the caller of these requests.

A confirmed writeback publication whose local install was refused can finish
by folding the capture back in the original call. The daemon returns Folded
(tag 26) or MergeFolded (tag 27), retaining merge decisions. Workspace Commit
returns its ordinary publication result and a `warning` that the local base
did not advance. Unknown publication never takes this path.
