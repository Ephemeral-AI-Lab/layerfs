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
| `Status`, `Locate`, `Cleanup` | Observe; settle nothing | [`get.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/status/get.rs), [`cleanup.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/status/cleanup.rs) |
| `Unmount` | Without `discard`, on a writeback mount: a Commit published and not installed (`LocalFailure` with its publication) gets its one resolution first, after a drain (a refusal is at `unmount:drain`: `Busy` for a file it cannot reach, `Failed` for a failed `fsync`; nothing is unmounted), then the drain and the dirty check (rows left after the resolution report `Dirty`), then, for a clean view, the write-out record: a refused write-out no Commit has reported refuses `Failed` at `unmount:writeback`, nothing unmounted and the record kept for that Commit ([FUSE](../kernel-routes/fuse.md#writeback-mounts)). With `discard` no resolution runs; on a writeback mount a known publication not installed is admitted (the Workspace ends and the publication stays in the Branch), while a default mount refuses any retained custody as before (`ForceUnmount` relinquishes it). Then terminal teardown | [`normal.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/teardown/normal.rs) |
| `ForceUnmount` | One abort, then the same teardown | [`forced.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/teardown/forced.rs) |
| `Fork`, `History`, `Branches` | Refused `Invalid`: Store calls run in the caller's process | [`dispatch.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/route/dispatch.rs) |

## Registry

```text
Service.entries: Mutex<BTreeMap<WorkspaceId, Entry>>
  Entry::Binding                 a Mount in progress (Busy to others)
  Entry::Bound(Binding)
    kernel:    Unattached | Attaching | Ready | Leaving | Retained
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
| A Commit request on an `Uncertain` or `LocalFailure` Workspace that kept a resolution record first runs its one resolution ([Commit](../commit/README.md#one-resolution-of-retained-custody)): resolved, the entry is `Idle` and admission follows; unresolved, it answers `Unknown` with the reason | [`resolve.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/route/resolve.rs) |
| Mount checks, inside the lock, that no entry exists, capacity remains and no maintenance failure is retained, then inserts `Entry::Binding` | [`dispatch.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/route/dispatch.rs) |
| The registry is the sole authority for which kernel connection an entry owns | [`kernel.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/kernel.rs) |
| A Commit whose captured reader or operation owner could not be released leaves `LocalFailure`; nothing later is admitted past it | [`dispatch.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/route/dispatch.rs) |
| An admitted operation (`Commit`, `resolve_custody`, `Attach`, NFS export, `Unmount`, `ForceUnmount`) holds a `CustodyGuard`, NFS teardown before `detach` completes holds an `ExportGuard`, and FUSE teardown holds a `SessionGuard` (pre-detach / `abort`) and `DrainedGuard` (`Revoke` / `Close`); `Commit` records any known publication immediately after `run` so unwinding during invalidation or post-run steps transitions `Committing` to `LocalFailure` + `published` instead of `Uncertain`, while unwinding `ExportGuard` or pre-detach `SessionGuard` retains the live export or `KernelSession` (`Evidence::Interrupted`) at `TeardownStage::Detach` (`detached = false`, `forceable = true`) and other `Leaving`/`ExportLeaving` panics move to retained custody instead of leaving the entry active (`Busy`) | [`registry.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/registry.rs), [`dispatch.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/route/dispatch.rs), [`custody.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/custody.rs), [`kernel_detach.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/teardown/kernel_detach.rs) |
| A poisoned registry authorizes no further product operation | [`failure.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/failure.rs) |

## Mount and Attach

```text
Mount                                  Attach (FUSE, Linux)
 registry: absent? capacity?            admit: Idle + Unattached
   no stopped maintenance?                -> Attaching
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
| Connection or owner not disposable | `Retained`, `Uncertain`; reply `Retained` | same |

`ReadyMount` carries the token, the mount directory (a new child of the
mount home, or an adopted target's canonical path) and the negotiated
`MountReceipt`. The kernel side is in
[Kernel routes](../kernel-routes/README.md).

### Windows direct NFS

The [Windows control path](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/windows.rs)
uses the existing authenticated daemon connection and registry. After
Mount returns the exact Workspace token, `WindowsNfs` admits one direct
read-only or writable NFSv3 endpoint on IPv4 loopback. Command uid and gid
come from the protected setup. A direct or drive offer discloses its path
and port only in its initial reply. A writable UNC offer also allows the
authenticated ForRename query below. The binding holds the server and
engine mount.

Between calls both activity and kernel phase stay `Attaching`. There is no
Ready receipt, drive letter or public host registration. Another attachment
and an ordinary Commit are refused while this stage is active. A normal close can report dirty
paths first. A direct client must finish all its requests and close its
connections before its controller sends Finish with the exact token and
mount number. A mismatched number leaves the current endpoint alone.
Outside the registry lock the daemon allows two seconds for direct or
drive peers to leave. It checks the [listener queue and connection table](../kernel-routes/nfs.md#windows-tcp-export)
together. A connection pending when the drain began must also finish.
Any failed admission or incomplete record precludes success. After a
successful seal the daemon joins the server, checks release and revokes
the engine mount. Only success returns to `Unattached` and `Idle`.

If the seal fails or an in-process export guard drops without finishing,
the daemon signals cancellation and keeps the mount and interrupted server.
A call already inside the filesystem can outlive this refusal. The
controller receives retained custody without waiting for that call.
Neither a failed drain nor a failed revoke permits Commit. Loss of the
reply grants no right to replay.

An unsupported writeback or `allow_other` Attach can release only the
unattached binding observed at refusal. Under the registry lock, terminal
admission checks the same generation, idle state and attachment history
before closing. An export that started and finished between the checks
therefore keeps its edits and the refusal reports `released: false`. The same generation check
protects an ordinary Windows unmount between its clean check and Close.

A subsequent explicit [Commit](../commit/README.md#windows-direct-client)
can publish. A clean unmount releases the binding, then Cleanup reports
the retained Windows overlay as a separate failure. Restart in a fresh
directory and bind the stored Branch to inspect known committed bytes.
The old overlay remains in caller custody. The [process test](../../../../engine/crates/layerfs-service/tests/windows_service/process.rs)
also interrupts a daemon during a later uncommitted edit.

#### Optional discovery for the controller

A separate Discover request pairs the explicit access mode with an uppercase
drive slot D through Z. Z selects `127.0.0.1`, Y selects `127.0.0.2` and so
on. This gives each export its own TCP and UDP Portmapper on port 111.
The daemon binds both before offering an endpoint. A conflict refuses
that attachment without displacing the current listener. The direct
request leaves discovery off.

The trusted controller owns normal mapping, checking the exact letter
and export, ordinary client detach and observing the letter free. Only
then may it send Detached for the same token, mount number and letter.
The server must start sending the Workspace root before Detached or
ClosedUnc can enter the drain. A drive requires a valid MNT. A writable
UNC also accepts a complete private child LOOKUP. The client may have received those bytes
before the worker recorded success. The final drain, outside the registry
lock, requires the successful write. A direct Finish cannot release a discovered export. A wrong mount,
wrong letter or missing grant leaves the existing server in custody.
After acknowledgement the daemon withdraws discovery and applies the
same peer drain and engine release checks. A retained mapping or uncertain
client result gives the controller no right to send Detached.

The protocol test acts as the controller with a MOUNT3 client, including
an explicit UMNT. It checks both discovery transports, overlapping
independent Workspaces, a port conflict, the completion checks and a new
binding after Commit. It does not open an OS drive. The daemon cannot
independently establish a Windows cache flush or desktop visibility.

#### Letterless UNC

The controller can instead choose Unc for a private Windows path. Each
Workspace selects a loopback address from two bytes of its identity in
127.0.1.1 through 127.0.254.254. Read-only offers use `\\host\<private>`.
Writable offers use `\\host\layerfs\<private>`. Both draw a fresh 128-bit
private name. Only the fixed [parent directory](../kernel-routes/nfs.md#windows-tcp-export)
is listed for a writable UNC. A discovery collision fails that one request.
There is no drive reservation. The private reply yields a UNC path after
validating the token, mount, access mode and path. Never log it.

While that attachment is pending, ObserveUnc with the same token and mount
returns only the number of matching UMNT replies. This read-only sample
never releases admission. A Windows probe can already have increased the
count before the first file opens. After independently checking the data,
the system tests sample that count with a final read handle open and again
after closing it. Any increase between samples has ambiguous order. It
does not qualify. They keep serving to observe another matching reply.
Withdrawing discovery too early can leave the redirector connecting to
the retired endpoint and delay the first open on another share. The tests
require an increase over the post-close count within 23 seconds in both
normal and recovery cases. After a deliberate abnormal exit, the external
controller can [observe the old client's unmounts](../kernel-routes/nfs.md#after-loss-of-a-windows-unc-daemon)
while it starts a fresh instance and verifies the committed bytes. The
recovery tests also require both old replies and the new export drain
within 23 seconds of confirming death. Neither a change nor a timeout
authorizes a close or a Commit.

The controller flushes and closes all writers and verifies delivery before
reporting ClosedUnc with the exact token and mount. Uncertain callers keep
custody. The daemon checks the target and Workspace grant, withdraws discovery
and [seals request admission](../kernel-routes/nfs.md#windows-tcp-export).
The two-second UNC seal budget starts before waiting for a connection
being registered. An expired budget refuses the seal, even if the last
reply is complete when the waiting thread wakes.
Only this mode may end idle redirector sockets. The daemon cannot check
client memory or prove there are no other Windows users of the share.
A successful drain and revoke returns to Idle for ordinary Commit.
If an admitted drain fails, the daemon interrupts the export and keeps
the binding as Uncertain. This applies to a truncated record on a drive or UNC
export even after the client disconnected. A retained binding cannot
Commit. Terminal unmount and overlay cleanup remain separate.

An explicit [prepared Commit](../../api/sdk/windows-nfs.md#commit-on-a-live-writable-export)
requires a live writable UNC grant with the same token and mount.
The registry moves this binding alone to Committing. The daemon verifies
client write-out and closes eligible implicit descriptors outside the
registry lock. A definite preparation failure restores Attaching. The
shared Commit path owns capture, publication, installation and the
original reply. Settlement returns to Attaching. Unknown or locally
unsettled outcomes keep custody. A later resolution also preserves the
attachment. A Commit never sends ClosedUnc or revokes the engine mount.
Validation of the complete writer list and matching receipt precedes
resolution. Admission and resolution refusals keep the identity of any
earlier publication separate from a new attempt.
When a merge replaces the live root the daemon waits for a [fresh client
grant](../kernel-routes/nfs.md#windows-tcp-export) outside the registry
lock. A failed observation prevents another live Commit or ForRename on
that offer while leaving observation and verified closure available.

The [Windows CLI](../../api/sdk/windows-nfs.md) uses a separate authenticated
connection per call.
ForRename returns the existing private endpoint only for a live writable
UNC offer with the same Workspace token and mount while Attaching. It can
answer before MNT. It neither opens a source file nor checks a local
handle. A controller using the answer for a rename must check the current
offer again after opening its source. The service tests cover the control query.
The CLI is responsible for the file operation. A query acquires no mount
and authorizes no drain.
Status, ObserveUnc and terminal replies do not contain the share.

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
| `Cleanup(token)` | `observe_cleanup`: `Live`, `Held`, `Queued` or `Gone` from the overlay roster, also after the registry entry is gone | Nothing |

Source: [`get.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/status/get.rs),
[`kernel.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/kernel.rs),
[`cleanup.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/status/cleanup.rs).

## Export

The NFS route (always on macOS; `route = nfs` on Linux) shares the
registry, Workspace calls and Store steps with FUSE; only the kernel half
differs. `Exported`, `ExportLeaving` and `ExportKept` mirror `Ready`,
`Leaving` and `Retained`.

| Step | NFS route | Source |
| --- | --- | --- |
| Attach | Serve the engine mount as one loopback NFSv3 export on a fresh port, under a fresh random path that admits its client ([who can reach it](../kernel-routes/nfs.md#who-can-reach-an-export)); the client mounts it with the mount helper; Ready only after the helper reports the mount, and the host's mount table is read once to record whether the mount is listed. The receipt has `abi_major == 0` and `mount_id` = the port | [`export.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/export.rs) |
| Commit | Flush first (flush helper, or the export volume's own flush: `sync_volume_np(<dir>, SYNC_VOLUME_WAIT)` on macOS, `sync(2)` elsewhere; a failed flush refuses the Commit as `Failed` at `commit:flush`), close the export's descriptors, run the unchanged Commit; after an install of another root, close them again | [`export.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/export.rs), [`flush.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/flush.rs), [`invalidate.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/fuse/invalidate.rs) |
| Unmount | Without discard: a change known already answers `Dirty` at once and is not looked at again, since a Commit that holds it may end meanwhile. With none known: a Workspace that is not `Idle` is refused as admission would refuse it, else the same flush, on macOS in a child of the daemon's own program (`layerfs-daemon --flush-volume <dir>`, `ExportServingConfig::write_back`) under the helper limit below (in the daemon's own process, with no limit, once that program file is gone; a file replaced by a build from before this flag refuses the flush, so there commit, then unmount with `--discard`), then the dirty check, so a write a program finished before the call is found even while its file is open (a failed flush refuses `Failed` at `unmount:flush`, before any effect, unless the mount table no longer lists the mount). Helper unmount (busy is reversible), stop the export, revoke, Close. A failed or timed-out helper is settled by the mount table: a mount listed at Attach and gone now completes teardown once the helper has ended, while a still-listed one, an unreadable table or a helper still running keeps `Retained(Detach)` | [`export.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/export.rs), [`flush.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/flush.rs) |
| ForceUnmount | Force helper once, then the same teardown; also finishes an export kept at `Detach` whose client mount stayed | same |
| Helper run | One attempt, at most `HELPER_WAIT` 60 s, then killed and reported; a child still unreaped past `REAP_WAIT` 5 s enters the retained queue and is polled by its one background reaper | [`helper.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/helper.rs), [`process/retained.rs`](../../../../engine/crates/layerfs-os/src/process/retained.rs) |

## Unmount

```text
Unmount { token, discard }
  Retained(Detach) of a force refused EBUSY ------> detach retry (below)
  discard false, NFS, not dirty: client flush
     fails, mount still listed -------------------> refused Failed (no effect)
  discard false and dirty? -----------------------> reply Dirty (no effect)
  discard false, writeback, record unreported? ---> refused Failed (no effect)
  admit: Idle (writeback discard: or a published,
     not installed Commit); Ready -> Leaving(Probing)  activity Closing
  session.detach()
     Busy ------> Ready again, prior activity ----> refused Busy (reversible)
     error -----> Retained(Detach)
     Detached
  Draining; session.drain()
     stalled at Join -> one abort write, drain again
     still stopped ---> Retained(Join | Abort | ...)
  job: kernel_revoke(mount) --- fails ------------> Retained(Revoke)
  BoundWorkspace::close(): overlay, Store reader, mount intent
     fails after detach --------------------------> failure, terminal mount record
  depart: entry removed; retire_namespace:
     checked overlay close, file unlinked --------> reply Unmounted
     owner retirement fails ----------------------> failure, terminal mount record
```

| Rule | Source |
| --- | --- |
| No daemon-side request count refuses admission: the kernel's reversible `Busy` is the fence, because every caller, descriptor, working directory and mapping holds a mount reference. The entry returns with the activity it had, so a discard refused while a descriptor is held keeps a published Commit's custody (`LocalFailure`) | [`kernel_detach.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/teardown/kernel_detach.rs) |
| Only a known detach is terminal; after it every stop keeps the exact owner | same |
| A connection that outlived its mount (another mount namespace holds a copy) is ended by the same one abort write a forced unmount makes | same |
| A forced teardown kept at `Detach` with `abort: Written` and `detach: Busy` (`Kept::retryable`) is asked for its detach again, before the dirty check (that force already dropped the changes): a fresh local drain and one plain detach, never a second abort. Refused again, the same custody stays with this attempt's facts; detached, it goes through Revoke and Close and replies `Unmounted` (#538) | [`detach_retry.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/teardown/detach_retry.rs), [`dispatcher.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/fuse/dispatcher.rs) |
| A refused Close after known detach, or an owner retirement failure after the registry entry has departed, reports `force:detached` to the caller together with the cause. The caller records terminal mount ownership. A later call sees that terminal record and sends no second teardown. | [`normal.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/teardown/normal.rs), [`unmount_guard.rs`](../../../../control/crates/layerfs-sandbox/src/record/unmount_guard.rs) |
| An Unattached Workspace's Unmount is the logical Close alone | [`normal.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/teardown/normal.rs) |
| Once the overlay owner has closed, the mount intent is released (or marked uncertain) even when the Store reader's close then fails, and the reader's failure is the answer: no later unmount passes the closed owner again, so nothing else would release the row (#776 G5) | [`bind/operation.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/bind/operation.rs) |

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

`ForceUnmount { token, relinquish_unknown }` closes one attached Workspace
without waiting for the processes using its mount. It signals no process;
each step is made once.

```text
Retained(Detach) of a force refused EBUSY: taken out (Leaving(Stopping),
  activity Closing); Undrained::retry_detach(): local drain, one plain
  detach; refused -> the same Retained(Detach); detached -> Revoke, Close
  and ForceUnmounted as below (#538)
under the registry lock (a refusal changes nothing):
  1 ExportKept / Retained -> Retained   (a normal unmount stalled at
                                         Join, a forceable export kept
                                         at Detach, or one whose forced
                                         client unmount was busy or
                                         failed, its helper not killed,
                                         is admitted; #538, #1230)
  2 Committing | Attaching | Closing   -> Busy     force:admission
  3 no serving connection              -> Invalid / Unknown / Busy
  4 Commit knowledge: Idle -> Absent; LocalFailure + published ->
    Published; Uncertain + relinquish_unknown -> Unknown;
    else refused Unknown                            force:custody
  5 abort control not bound            -> Failed   force:capability
admit: Leaving(Stopping), activity Closing
session.abort()       one 1-byte write to the connection's abort
  refused before write -> Ready again;  Short/Failed -> Retained(Abort)
session.force_drain() local drain + its one plain detach
  stopped -> Retained(stage)
kernel_revoke -> Retained(Revoke);  closed() -> Retained(Close)
observe_cleanup once; depart; retire_namespace
reply ForceUnmounted { token, ForcedOutcome { facts, work, cleanup } }
```

| `ForcedFacts` field | Values | Meaning |
| --- | --- | --- |
| `abort` | `Written`, `Short`, `Failed` | The one abort write |
| `detach` | `NotAttempted`, `Detached`, `Busy`, `Failed` | The one plain detach; `Busy` means aborted and still mounted |
| `commit` | `Absent`, `Published(outcome)`, `Unknown` | Commit custody copied at admission, never settled later |
| `fenced` | count | Terminal replies the drain made |

| `ForcedCleanup` | Meaning | Source |
| --- | --- | --- |
| `Held` | Closed, but a kernel mount, file, reader, lookup, capture, base reader, reply ticket or owner still holds it | [`close.rs`](../../../../engine/crates/layerfs-overlay/src/backing/close.rs) |
| `Queued` | Closed and ready for checked connection close | same |
| `Gone` | Connection closed and file deleted by the roster | [`workspaces.rs`](../../../../engine/crates/layerfs-store-service/src/workspace/owner/roster/workspaces.rs) |
| `Unobserved` | The one observation failed, or reported `Live` after a Close | [`forced.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/teardown/forced.rs) |

| Rule | Source |
| --- | --- |
| The abort write uses the connection's own control, bound from the daemon's `fusectl` tree at Attach; without it Force is refused before any effect | [`forced.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/teardown/forced.rs), [`startup/serving.rs`](../../../../engine/crates/layerfs-daemon/src/application/startup/serving.rs) |
| A normal unmount stalled at `Join` with its abort unused is forced from its retained session; its plain detach counts as the one detach | [`forced.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/teardown/forced.rs), [`dispatcher.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/fuse/dispatcher.rs) |
| An export kept at `Detach` whose export and receipt are still held and whose forced facts are unset is forced by the one forced client unmount (`umount -f` on macOS, `umount -f -l` on Linux); a still-listed mount keeps `Retained(Detach)` with forced facts. On Linux that helper detaches lazily, so its failure never counts as a detach even when the table no longer lists the mount. A forced client unmount answered `busy` (#538) or failed (#1230) with its own exit status, kept as above, admits one more forced client unmount per later force (`ExportKept::restartable`); a helper killed at its deadline never does, reaped or not, nor one ended by a signal (`Ran::answered`, #1242) | [`forced.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/teardown/forced.rs), [`custody.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/custody.rs) `ExportKept::forceable` |
| Normal NFS `Unmount` keeps `Retained(Detach)` when Attach never saw the mount listed (`Exported::tracked` false), when the table still lists it or cannot be read (`detached_export`), when the killed helper's exit was not observed (`Ran::ended`: a plain Linux `umount` leaves the table before the superblock's shutdown flushes through the export), or when the helper detaches lazily (`-l`/`--lazy` in its own words: the mount leaves the table before the kernel gives its superblock back, so the table proves nothing); the mount point itself is never resolved (`listed` compares the configured path and the name below canonical mount home) | [`export.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/export.rs), [`helper.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/helper.rs) |
| A helper past `KILL` and `REAP_WAIT` enters the retained queue, whose one background thread reaps and records its exit (shared with the macOS driver's `umount -f`). Its bound is one thread and 64 recorded exits, not time: a child whose exit never comes keeps that thread polling for as long as the custody lasts, because a deadline would drop the only handle that can reap it. For tests only, `ExportServingConfig` adds `mount_table`, `reap_wait` and `helper_wait`, and `ExportServing::reaped_helpers` reads observed exits | [`export.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/export.rs), [`process/retained.rs`](../../../../engine/crates/layerfs-os/src/process/retained.rs) |
| `relinquish_unknown` permits local disposal of stopped unknown Commit custody; the receipt keeps it `Unknown` | [`forced.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/teardown/forced.rs) |
| On the NFS route the force helper is the abort | [`export.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/export.rs) |
| Outside Linux without NFS the guard runs and the call is refused (`kernel serving requires Linux`) | [`forced.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/teardown/forced.rs) |

## Failure

| `Failure` | Wire form | Source |
| --- | --- | --- |
| `Rejected(code, detail)` | `ControlRefusal`, phase `admission` | [`failure.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/failure.rs) |
| `Kernel(KernelFailure)` | Its code and stable phase (`attach:mount`, `unmount:kernel`, `force:capability`, `mount:ending` (`Busy`: the daemon decided its idle ending; start another), ...), detail at most 2 048 bytes | [`failure.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/failure.rs), [`receipts.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/receipts.rs) |
| `Retained(TeardownCustody)` | `Reply::Retained`: first `TeardownStage` not established, `detached`, counters, forced facts, `force_admitted` (a later forced unmount is admitted: `Kept::forceable` or `retryable`, `ExportKept::forceable` or `restartable`) | [`serve.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/route/serve.rs) |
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
