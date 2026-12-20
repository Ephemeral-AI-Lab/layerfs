# FUSE

> **Status:** Current architecture guide for LayerFS 2.0.0; maintained with the source.

The FUSE route of [Kernel routes](README.md): one Workspace over one `/dev/fuse` connection with the owner-authorized patched fuser 0.18.0.

| | |
| --- | --- |
| Source | [`layerfs-fuse/src`](../../../../engine/crates/layerfs-fuse/src) (`session/`, `dispatch/`, `request/`, `mount/`, `coherence/`), [fuser fork](https://github.com/Ephemeral-AI-Lab/fuser/blob/7393bca050fcbd0ed2a03f7e79bec0f8bd9755c4) |

`attributes`, `mount`, `request` and `session` are `#[cfg(target_os = "linux")]`;
`coherence` and `dispatch` build everywhere
([`lib.rs`](../../../../engine/crates/layerfs-fuse/src/lib.rs)). The daemon
owns one `KernelSession` per attached Workspace; dependencies run daemon ->
fuse -> workspace, never back.

## Session startup (`session/startup.rs`, `mount/profile.rs`)

```text
 KernelSession::attach(config, queue, services, identity)
   Filesystem  KernelFilesystem::new (root serial must match the mount)
   Directory   mkdir <mounts>/<new>, 0755; an existing path fails
               (skipped for an adopted explicit target)
   Device      open /dev/fuse read-write                  (Direct)
   Mount       mount("layerfs", dir, "fuse", NOSUID|NODEV|NOATIME,
                 "fd=..,rootmode=40000,user_id=..,group_id=..,
                  allow_other,default_permissions,max_read=..")
               or, Mounting::User: fusermount3 -o "nosuid,nodev,
                 noatime,[allow_other,]default_permissions,fsname=layerfs,
                 max_read=.."  (allow_other only when asked, #1207)
                 -- dir; the device comes back over _FUSE_COMMFD
   Handshake   Session::from_fd -> INIT -> negotiate()
   Spawn       "layerfs-mount-<id>" runs SessionRunner::run
               "layerfs-fence-<id>" waits for the first loop exit
   Serving     monitor.wait_ready: phase Serving, entered == loops
   Receipt     negotiation; /proc/self/mountinfo row; abort control
 Ok(KernelSession)      any failure -> AttachFailure{phase, remainder}
```

| `AttachPhase` | On failure | Source |
| --- | --- | --- |
| `Filesystem`, `Directory`, `Device`, `Mount` | Remove the directory it made, stop the request owner | [`attach.rs`](../../../../engine/crates/layerfs-fuse/src/session/attach.rs) |
| `Handshake`, `Spawn`, `Serving`, `Receipt` | One plain detach, then the normal drain: `Disposed(Some(Drained))` or `Retained(Undrained)` | [`attach.rs`](../../../../engine/crates/layerfs-fuse/src/session/attach.rs) |

| Negotiated value | Value | Source |
| --- | --- | --- |
| Flags | `FUSE_ASYNC_READ`, `FUSE_BIG_WRITES`, plus `FUSE_MAX_PAGES` when offered; a kernel missing either required flag fails INIT `Unsupported`. Nothing else, except `FUSE_WRITEBACK_CACHE` (bit 16, `WRITEBACK_CACHE` in the protocol) for a mount attached with `writeback: true`; a kernel that does not offer it fails INIT and the Attach is refused `Unsupported`. `FUSE_PASSTHROUGH` (bit 37, `max_stack_depth` 1) when the daemon installed its copy cache (a direct mount) and the mount is not writeback; not offered changes nothing ([read passthrough](#read-passthrough)) | [`mount.rs`](../../../../engine/crates/layerfs-fuse/src/mount.rs) |
| `max_write`; `max_readahead` | `WRITE_WINDOW` (256 KiB), so an aligned 256 KiB `write(2)` is one WRITE and one job; `READ_WINDOW` (128 KiB). The library derives `max_pages` (64 at 4 KiB pages) from the larger | [`mount.rs`](../../../../engine/crates/layerfs-fuse/src/mount.rs) |
| `max_background`, `congestion_threshold` | 1, 1; a writeback mount uses `WRITEBACK_BACKGROUND` (4) for both, chosen by an exploratory measurement | [`mount.rs`](../../../../engine/crates/layerfs-fuse/src/mount.rs) |
| Time granularity; `page_size` | 1 ns; `sysconf(PAGE_SIZE)` for the symlink-target limit | [`mount.rs`](../../../../engine/crates/layerfs-fuse/src/mount.rs) |
| Receive loops | `RECEIVE_LOOPS` = `RECEIVE_SLOTS` = 2 | [`state.rs`](../../../../engine/crates/layerfs-fuse/src/session/state.rs), [`disposition.rs`](../../../../engine/crates/layerfs-fuse/src/dispatch/disposition.rs) |

Serving is returned only after the mount exists, INIT completed and every
receive loop entered; a spawn or a probe of the mount is not that evidence.

## Drain, force and invalidation (`session/drain.rs`, `force.rs`, `invalidate.rs`)

```text
 Serving --detach(): umount2(dir, 0)--> EBUSY: Busy (service continues)
    | ok, stop_receive                 abort(): one write "1" to the abort
    v                                  control; Written -> stop_service
 drain(): quiesce (no active request,     (fence stopped, parked woken)
   loops Joined, owner and watcher         |
   joined, nothing retained) ->         force_drain(): quiesce, then one
   release: queue.finish(), rmdir        plain detach if none yet
    v                         \            |
 Drained (receipt)      Undrained{stage}  <+  (owner kept)
```

| Call | One attempt of | Refused before effect when | Source |
| --- | --- | --- | --- |
| `detach` | `umount2(dir, 0)`; no `MNT_DETACH` or `MNT_FORCE` | already detached, or abort written | [`drain.rs`](../../../../engine/crates/layerfs-fuse/src/session/drain.rs) |
| `drain` | join and quiesce, then release | not detached (`DrainStage::Detach`) | [`drain.rs`](../../../../engine/crates/layerfs-fuse/src/session/drain.rs) |
| `abort` | one `write(2)` of one byte on the bound control | detached, aborted, or no control (`ForceRefusal`) | [`forced.rs`](../../../../engine/crates/layerfs-fuse/src/session/forced.rs) |
| `force_drain` | quiesce, then one plain detach | abort not `Written`, or a recorded failed detach | [`forced.rs`](../../../../engine/crates/layerfs-fuse/src/session/forced.rs) |
| `Undrained::end_stalled` | `abort_detached`, then `force_drain` | stage is not `Join` | [`forced.rs`](../../../../engine/crates/layerfs-fuse/src/session/forced.rs) |
| `Undrained::retry_detach` | for a later terminal call: clears the recorded failed detach, then `force_drain` (local drain, one plain detach); the abort is not written again | stage is not `Detach`, or no recorded failed detach | [`forced.rs`](../../../../engine/crates/layerfs-fuse/src/session/forced.rs) |
| `Invalidator::inode(serial)` | one `inval_inode(inode, 0, 0)`: attributes and cached pages or listing | uncached target: `ENOENT`, reported as success | [`invalidate.rs`](../../../../engine/crates/layerfs-fuse/src/session/invalidate.rs) |
| `Invalidator::entry(parent, name)` | one `inval_entry` | same | [`invalidate.rs`](../../../../engine/crates/layerfs-fuse/src/session/invalidate.rs) |
| `Deferred::pages(serial)` | queues one `Invalidator::inode(serial)` for the mount's page thread (`layerfs-pages-<owner>`, started before serving, ended with the callbacks) | page thread not started: nothing was replied | [`invalidate.rs`](../../../../engine/crates/layerfs-fuse/src/session/invalidate.rs) |

`DrainStage` is `Detach`, `Join`, `Owner`, `Requests` or `Lane`
([`state.rs`](../../../../engine/crates/layerfs-fuse/src/session/state.rs)).
`end_stalled` covers a detach that succeeded while another mount of the same
superblock kept the connection alive. Dropping a `KernelSession` performs no
detach, abort, join or revocation; `Drained` is necessary for terminal
unmount, not sufficient. The daemon uses the `Invalidator` only after a Commit
installed a root other than the one shown, for each `Stale::Inode` or
`Stale::Entry` that `stale_after_install` returns
([`invalidate.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/fuse/invalidate.rs)).
The adapter itself defers one inode invalidation after an `O_APPEND` WRITE
whose resolved end differs from the kernel's (see
[Writes and `O_APPEND`](#writes-and-o_append)); it runs on the page thread
because an invalidation waits for pages a writer keeps locked until its
request is answered, which a receive loop must never wait for.

## Dispatch (`dispatch/`)

```text
 kernel -> receive loop thread (2 per mount)
   MountRequests::receive()   terminal? -> EIO reply, Disposal::Terminal
   Received::request(bytes)   > MAX_INPUT_BYTES -> ENOTCONN
   RequestOwner::serve(future)  poll here; Pending -> park until woken
     Complete -> completed += 1
     Retained(error) or panic -> failure kept, mount terminal
```

A request that ends itself (fenced, failed base demand, stale serial) is
`Complete`, not `Retained`, so it never makes the mount terminal.

| Item | Meaning | Source |
| --- | --- | --- |
| `MountRequests` | Per-mount request owner: counts, retained failures, parked threads, and its `Fence`. Each serving thread reuses one thread-local `Waker`. A completed future drops before the lock records completion and clears active state. A retained reply records its original error and stops admission before its future drops outside the lock. Its permit stays active through destruction, including unwinding. A poll panic transfers the future to retained custody. The transition to zero active requests notifies any quiescence waiters. | [`requests.rs`](../../../../engine/crates/layerfs-fuse/src/dispatch/requests.rs) |
| `MountWork` | `active`, `retained`, `requests`, `completed`, `terminal` | [`work.rs`](../../../../engine/crates/layerfs-fuse/src/dispatch/work.rs) |
| `stop_receive`, `stop_service` | Mark terminal. `stop_service` also stops the fence and unparks every running request. The last active request wakes any `wait_quiescent` callers, including while receiving remains open. | [`requests.rs`](../../../../engine/crates/layerfs-fuse/src/dispatch/requests.rs) |
| `finish` | Releases the owner only when terminal with nothing active or retained; else `Busy` | [`requests.rs`](../../../../engine/crates/layerfs-fuse/src/dispatch/requests.rs) |

A receive loop runs its request itself, so a request waiting on a Store
reader holds its loop; two loops let one request proceed while another waits.
Compare dispatch arms using `OpcodeWork.served_ns / OpcodeWork.served` with
the same opcode mix. Elapsed time includes time parked waiting for service.
The mount's `requests` counter also includes inline replies and refusals.

## Requests and replies (`request/`, `attributes.rs`)

| Reply case | Errno | Source |
| --- | --- | --- |
| Fenced step (forced teardown) | `ENOTCONN`, counted on the fence | [`terminal.rs`](../../../../engine/crates/layerfs-fuse/src/request/terminal.rs) |
| Failed base demand of this request | `EIO`; the mount keeps serving | [`terminal.rs`](../../../../engine/crates/layerfs-fuse/src/request/terminal.rs) |
| Stale serial: a LOOKUP, GETATTR, OPEN, OPENDIR, READ, READLINK or READDIR names a serial that neither a local row nor the base has, because an install dropped it while the kernel held it (a merge rebuilt that directory or file under a fresh serial, or took the other side's removal) | `ESTALE` for that request alone; nothing is retained and the mount keeps serving. Only the engine's own `Stale` answer counts (`ports::stale`): an uncertain, retained or owner failure that carries one stays retained. A name that binds an absent inode, or a count leaving its range, is still corruption and still retained | [`terminal.rs`](../../../../engine/crates/layerfs-fuse/src/request/terminal.rs), [`mount.rs`](../../../../engine/crates/layerfs-vfs/src/ports/mount.rs), [`eval.rs`](../../../../engine/crates/layerfs-vfs/src/job/eval.rs) |
| `Refusal` | `EEXIST`, `ENOENT`, `ENOTDIR`, `EISDIR`, `ENOTEMPTY`, `EPERM`, `EOPNOTSUPP`, `EINVAL`, `EMLINK`, `EFBIG` | [`attributes.rs`](../../../../engine/crates/layerfs-fuse/src/attributes.rs) |
| `Declined::NoSpace`, `Contended`, `TargetTooLong` | `ENOSPC`, `EAGAIN`, `ENAMETOOLONG` | [`attributes.rs`](../../../../engine/crates/layerfs-fuse/src/attributes.rs) |
| Missing LOOKUP name | Negative entry (node 0), 60 s entry TTL; every create, link, mkdir, symlink or rename through the mount replaces it | [`reply.rs`](../../../../engine/crates/layerfs-fuse/src/request/reply.rs) |
| FLUSH, FSYNC, FSYNCDIR and the unsupported set | `ENOSYS` | [`callbacks.rs`](../../../../engine/crates/layerfs-fuse/src/request/callbacks.rs) |
| Shared-mapping store | WRITE with `FUSE_WRITE_CACHE`, counted in `store_units`, at its own offset (a writeback mount: an ordinary WRITE, below) | [`callbacks.rs`](../../../../engine/crates/layerfs-fuse/src/request/callbacks.rs) |
| WRITE through an `O_APPEND` descriptor (the file flags of every WRITE, ABI 7.9) | Written at the file's end as the engine job finds it (`Position::End`), not at the kernel's offset; the full count is replied, then the inode's pages are invalidated if the two ends differ | [`callbacks.rs`](../../../../engine/crates/layerfs-fuse/src/request/callbacks.rs), [`mutation.rs`](../../../../engine/crates/layerfs-fuse/src/request/mutation.rs) |
| Reply not composable from the published result | `EIO`, request retained | [`mutation.rs`](../../../../engine/crates/layerfs-fuse/src/request/mutation.rs) |

| Identity | Rule | Source |
| --- | --- | --- |
| Inode number | Root serial is inode 1; any other is serial + 1; 0 is `ESTALE`. NFS's `fileid` follows the same rule | [`inode.rs`](../../../../engine/crates/layerfs-vfs/src/operations/kernel/inode.rs), [`attributes.rs`](../../../../engine/crates/layerfs-fuse/src/attributes.rs) |
| Generation | The mount's `owner_id` | [`reply.rs`](../../../../engine/crates/layerfs-fuse/src/request/reply.rs) |
| Link count | Directory: 0 once removed, else child directories + 2; others: namespace references | [`attributes.rs`](../../../../engine/crates/layerfs-fuse/src/attributes.rs) |
| Times | One stored mtime shows as atime, mtime, ctime and crtime | [`attributes.rs`](../../../../engine/crates/layerfs-fuse/src/attributes.rs) |

### Writes and `O_APPEND`

This section is the default profile; a [writeback mount](#writeback-mounts)
sends every WRITE at the kernel's offset. With writeback caching off the kernel asks for no attributes before a WRITE:
it resolves `O_APPEND` in `generic_write_checks` against the size it caches.
A merged install expires the attributes of a changed file (`inval_inode`)
but leaves that size, so until the next attribute read the kernel's end of a
file another Workspace appended to is behind the Workspace's. A write at the
kernel's offset would overwrite the merged bytes, and the next Commit would
publish that (#776 R4). The adapter therefore sends every WRITE of a
descriptor opened `O_APPEND` (other than a mapped store) as `Position::End`;
the job places it at the inode's size under the Workspace lock, and the
write recognizer does not examine its bytes. The kernel splits a large write
into `max_write` windows sent one after another under its inode lock (no
asynchronous direct I/O is negotiated), so each window lands after the one
before.

The kernel has already copied the bytes into its page cache at its own
offset and set its size to that offset plus the count. When the published
size differs from that, the reply is sent first and the inode's pages are
then dropped on the page thread; the kernel takes the size from its next
attribute read, and a size it finds changed drops the pages again
(`FUSE_EXPLICIT_INVAL_DATA` is not negotiated). Until that read a later
append still computes a stale offset, and each is placed and invalidated the
same way. A `pwritev2(RWF_NOAPPEND)` on an `O_APPEND` descriptor carries the
same file flags and is also placed at the end. A read-modify-write whose read
preceded the install can still write pre-merge content back: that writer is
concurrent with the merge, and no adapter rule can see it.

### Sizes while a write is in flight

The daemon publishes a WRITE before it replies, so a GETATTR served in between
answers with the new size, and the `stat` that sent it can return that size.
The kernel's own size, which bounds every `read`, moves only once it has
processed the WRITE reply. Until the `write` returns, another process can
therefore see the new size in `stat` and still read the old length (observed on
Linux 6.12 under this mount profile; writeback caching is off). The daemon
cannot see when the kernel has processed a reply, so no reply order closes
this. Once a `write` has returned, the kernel's size and the daemon's both
include it.

A batched FORGET reaches the adapter as single callbacks, each admitted and
served alone ([`inline.rs`](../../../../engine/crates/layerfs-fuse/src/request/inline.rs)).
`Accounting` keeps per-opcode counts and times, dispositions and the largest
READ/WRITE frames ([`accounting.rs`](../../../../engine/crates/layerfs-fuse/src/request/accounting.rs)).

## Mount syscalls (`mount/syscalls.rs`)

| Function | Syscall | Rule |
| --- | --- | --- |
| `create_directory` | `mkdir` 0755 | An existing directory is never adopted by it. An explicit target (`SessionConfig::adopted`) skips it: the daemon checked that directory is empty, and the session never removes it |
| `open_device` | `open("/dev/fuse", O_RDWR)` | The session takes the only descriptor |
| `attach` | `mount` type `fuse`, source `layerfs` | The daemon is mount owner; commands enter through `allow_other` |
| `attach_user` | `fusermount3` (setuid helper on `PATH`) | `Mounting::User` (the `fuse-user` route): no `allow_other` by default, so only the owner's identity, which the commands share, enters; with `SessionConfig::allow_other` (a host mount's `--allow-other`, below) it is added and any identity enters under `default_permissions`; type `fuse`, source `layerfs` as for `attach` |
| `detach` | `umount2(dir, 0)`; `fusermount3 -u -- dir` for `Mounting::User` | Exactly one plain attempt; never `-z` or another lazy unmount. The helper's words are mapped back to the errno they describe (`EBUSY` stays the reversible answer), else `EIO` with a `LAYERFS_FUSERMOUNT_UNMOUNT` stderr line; a helper past `HELPER_WAIT` is killed and answers `ETIMEDOUT` |
| `mount_entry` | read `/proc/self/mountinfo` | Topmost row at exactly this path; sends nothing to the mount |
| `abort_control`, `control_root` | open `<control>/<minor>/abort`; mount `fusectl` | Only a major-0 `fuse`/`layerfs` row; `/sys/fs/fuse/connections`, else a private 0700 copy (in a Sandbox, `/layerfs/daemon/fusectl`). An ordinary user cannot mount the copy: forced unmount is then unavailable (`abort_bound: false`), as is a refused open of the control on the user route; the kernel gives a connection's control files to its mount owner |
| `abort` | `write(control, "1")` | One write: `Written`, `Short(n)` or `Failed(errno)` |

All in [`mount.rs`](../../../../engine/crates/layerfs-fuse/src/mount.rs).


### The `fuse-user` route (`fusermount.rs`)

Host mode on Linux runs the daemon as the user who owns the Store, with no
privilege (`KernelRoute::FuseUser`, `Mounting::User`). The setuid
`fusermount3` from libfuse 3 makes and removes each mount
([`fusermount.rs`](../../../../engine/crates/layerfs-fuse/src/fusermount.rs)):

```text
 socketpair; child stdin = one end; _FUSE_COMMFD=0
 fusermount3 -o <options> -- <dir>    opens /dev/fuse, mounts, sends the
                                       device as one SCM_RIGHTS message
 recvmsg (rustix, MSG_CMSG_CLOEXEC) -> OwnedFd   no unsafe code
   within HELPER_WAIT (10 s, SO_RCVTIMEO); the helper's exit by the same
   deadline, else one kill and REAP_WAIT (5 s) for its exit
 no device (end of stream, unread answer, deadline)
   -> mount_entry(dir): nothing there      -> refused attach:mount
      this product's row (fuse/layerfs)    -> one bounded fusermount3 -u:
                                              detached -> refused attach:mount
                                              refused  -> custody kept
      helper exit not seen, table unreadable -> custody kept
   the refusal's detail names the helper's end and what was found and done
 Session::from_fd(device) ...        the rest of attach is unchanged
```

**`allow_other` on request** (#1207). A default `fuse-user` mount has no
`allow_other`, so the kernel admits only processes whose uid matches the
mount owner, root included in the refusal. WSL2's `\\wsl.localhost` server
(plan9) runs as root and only sets its filesystem uid to the default user
per request, so a Windows program is refused every access. An
`AttachWith { allow_other: true }` (record kind 24, 25 with a target; a
host mount's `--allow-other`) adds `allow_other` before
`default_permissions`: any identity enters and the kernel checks each access
against the inode's owner, group and mode with the caller's filesystem
uid, so the plan9 server acts with the default user's rights. `fusermount3`
grants it to an ordinary user only when `/etc/fuse.conf` holds
`user_allow_other`, on a line ending in its newline and under 256 bytes
(libfuse's `read_conf`); the daemon reads that file the same way
(`layerfs_os::share`) before
any kernel effect and refuses the attach `SdkRefused` `Unsupported` at
`attach:allow-other` when it does not, or when the daemon's mounts are not
`Mounting::User` (the direct route already mounts with `allow_other`; NFS
takes no such choice), releasing the bind as a refused writeback attach
does ([`attach.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/fuse/attach.rs),
[`writeback.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/writeback.rs)).
The daemon never edits `/etc/fuse.conf`.

A refusal whose run left nothing (`Refused::settled`) is an ordinary failed
attach: the entry returns to Unattached. Otherwise a mount may remain at the
directory: the attach fails with `AttachRemainder::Helper`, the daemon keeps
the custody (`Retained`, stage `Detach`), the directory and its target hold,
and nothing is retried. `fusermount3 -u` is bounded the same way; a helper
past its deadline answers `ETIMEDOUT`. Known gap, a documented follow-up: no
test reaches the kept-custody branch (`AttachRemainder::Helper`, reported
with `mounted: false`); the two fake-helper tests cover the settled ones.

fuser 0.18's own `Session::new` can mount through the helper, but it first
tries mount(2) and falls back on `EPERM`, and it unmounts when the session
drops; the session here keeps one attempt and an explicit detach, so the
helper is driven directly. The daemon on this route never opens or narrows
`/dev/fuse`, its mount home need not be traversable by others, and its
commands must share its identity (startup refuses another). Writeback stays
opt-in and is refused where the kernel does not offer it, as on the direct
route.

## Fuser Git dependency

`layerfs-fuse` uses the organization's [fuser fork](https://github.com/Ephemeral-AI-Lab/fuser)
at fixed revision [`7393bca050fcbd0ed2a03f7e79bec0f8bd9755c4`](https://github.com/Ephemeral-AI-Lab/fuser/blob/7393bca050fcbd0ed2a03f7e79bec0f8bd9755c4),
package version 0.18.0. The dependency is declared directly in
[its manifest](../../../../engine/crates/layerfs-fuse/Cargo.toml); the
[root lockfile](../../../../Cargo.lock) records that Git source and commit.
There is no local vendor, patch application or crates.io override. The branch
name is not the dependency identity and no published package is required. The
fork's tag [`v0.18.0-layerfs.1`](https://github.com/Ephemeral-AI-Lab/fuser/tree/v0.18.0-layerfs.1)
keeps the revision reachable; fork rulesets refuse branch force-pushes and tag
moves or deletions.

The fork owns three changes independently of LayerFS:

| Change | Behavior | Used here |
| --- | --- | --- |
| [Signed timestamps](https://github.com/Ephemeral-AI-Lab/fuser/blob/7393bca050fcbd0ed2a03f7e79bec0f8bd9755c4/src/time.rs) | Count nanoseconds forward from a negative whole second and avoid signed-minimum negation overflow. | Signed mtimes; the adapter's own [timestamp conversion](../../../../engine/crates/layerfs-fuse/src/attributes.rs) follows the same rule. |
| [Session lifecycle](https://github.com/Ephemeral-AI-Lab/fuser/blob/7393bca050fcbd0ed2a03f7e79bec0f8bd9755c4/src/session/lifecycle.rs) | Additive `Session::into_runner`, `SessionRunner` and `SessionMonitor`; all-loop startup observation and retained original receiver joins and cleanup outcomes. `Session::run` remains available. | [Attach and the fence watcher](../../../../engine/crates/layerfs-fuse/src/session/attach.rs), [session facts](../../../../engine/crates/layerfs-fuse/src/session/state.rs) and [drain](../../../../engine/crates/layerfs-fuse/src/session/drain.rs). |
| [Receive buffer](https://github.com/Ephemeral-AI-Lab/fuser/blob/7393bca050fcbd0ed2a03f7e79bec0f8bd9755c4/src/read_buf.rs) | Receive loops allocate `max_write + 4096` after INIT; the handshake keeps the maximum buffer. | Two loops, each negotiated to 256 KiB + 4 KiB, rather than 16 MiB + 4 KiB. |

A monitor deadline returns a snapshot; it does not cancel, detach, retry or
release the runner. Mount and connection disposition still belong to the caller.
The smaller receive buffer follows the negotiated write limit, not a total
file or Workspace capacity limit.

The fork's own repository maintains its code and tests. LayerFS uses ordinary
locked dependency builds and its integration tests. The boundary guard
([`check_product_boundary.py`](../../../../tools/check_product_boundary.py))
refuses any fuser source other than the fork at a full `rev`, a fuser
`[patch]`, `[replace]` or Cargo `paths` override, and a lock entry that differs
from the manifest; it does not check the fork's code. A revision change updates
the manifest, lock and this page together, is owner-approved with a native
mount test ([code review policy](../../../policy/code-review.md)), and needs a
fresh `prepare` before offline worktree builds, since a prepared Cargo home holds
only the revisions it fetched.

The earlier local-patch mechanism and its source/verification records remain
[available at the deletion-parent snapshot](https://github.com/Ephemeral-AI-Lab/layerfs/tree/8cfb6e273470d0bb2a4ec5a9256fcf4972441eb5/engine/patches/fuser-0.18.0).
Their original verdicts, including the Linux fractional signed-minimum FAIL and
its owner acceptance, are unchanged. Moving the source to the fork does not
re-run or broaden those proofs.

## Read passthrough

[`passthrough.rs`](../../../../engine/crates/layerfs-fuse/src/passthrough.rs)
(layerfs-project#413, experiment). A regular file of at least `MIN_BYTES`
(1 MiB) opened read-only, with no row in its Workspace, is answered
`FOPEN_PASSTHROUGH` on a copy of its committed content: the kernel reads the
copy and sends no READ. The copies, one per content root, are in the
daemon's own directory (`copies/`, beside `fusectl`, on the Sandbox's
disk), shared by the daemon's mounts: written once under a temporary name
and renamed when the written ranges cover the content's length (read from
the content itself when the copy starts; nothing past it is written), never
written again, evicted least recently used past `CACHE_BYTES` (2 GiB) but
never while an inode uses the copy as its backing file, and emptied when
the daemon starts. A copy outlives the mount that made it (a later mount of
the same content reuses it) and goes at eviction or at the next daemon
start, not at unmount. A copy starts only while its disk keeps
`DISK_RESERVE` (1 GiB) or a tenth of the disk, whichever is more, free
beside it and beside the bytes the copies being written still have to
write. Negotiating passthrough sets the FUSE superblock's `s_stack_depth`
to 1, so overlayfs stacked twice on the mount fails (the kernel allows a
depth of 2). The copies directory must be on a filesystem that is not
itself stacked (overlayfs, another FUSE passthrough mount): otherwise every
`FUSE_DEV_IOC_BACKING_OPEN` fails `ELOOP`, the first such failure sets the
mount's `refused`, and that mount asks for no further backing and serves
every open as before. A copy whose file vanished behind the cache is
forgotten at the next open that finds it missing, so it can be copied
again. The cache's own file work (disk space, creating and sizing a
temporary file) runs outside its lock, and no unlink runs on a request: a
copy given up or evicted is renamed aside (metadata only) and unlinked on
the cache's one unlink thread (a queue of 64; past it the unlink is done
where it was asked for). A copy whose rename aside fails is kept, and still
counted, rather than forgotten on disk. A copy found for an open is kept
from eviction from that moment, under the cache's lock.

**User-visible change: a writer of a file a passthrough reader holds gets
`EIO`.** While any process has such a file open read-only through
passthrough (a reader, a running program's binary), an open of it for
writing fails with `EIO`, and `truncate(2)` of its path with `ETXTBSY`.
Without passthrough both would be admitted. Once the last reader closed,
the writer is admitted. `O_TRUNC` never reaches OPEN (`atomic_o_trunc` is
not negotiated: it would change every mount); the kernel opens and then
truncates through the new handle with a size SETATTR. So an
`O_RDONLY | O_TRUNC` open (POSIX leaves it unspecified) answered with
passthrough fails with `ETXTBSY`; it never shows stale bytes.

A reader can get `EIO` too, in two narrow windows. The kernel applies an
OPEN reply in the opener's own context: when a reader registers a copy as a
writer is admitted, the writer's reply may be applied first and the
reader's passthrough open fails. And after the kernel left passthrough mode
(its last passthrough RELEASE not yet at the daemon) and admitted a writer
that has not written yet, a reader answered from the backing fails. A
writer admitted while the inode has a backing is not counted as a cached
open (the kernel refuses it while in passthrough mode and sends its RELEASE
at once), so readers in that time keep passing through instead of failing;
it counts as cached once the backing goes, and its first WRITE stops the
backing being answered.

A copy is made from the bytes the daemon already serves. The first
read-only open of content with no copy is answered as before; each READ
reply of that handle whose bytes the engine read at the open's base root,
with no local row (`KernelData::inherited_root`), is also written at its
offset into the temporary file (at most two copies at once, a copy no
READ reply wrote for 5 s not counted, so readers that hold files open and
read nothing keep no other content from getting a copy; the file is
created and sized outside the mount's lock). Whether a copy could start
is checked from the file's size before the content's own length is read
from the Store, so no Store read is spent on a copy that cannot start. When the written ranges cover
the file it is renamed. When the handle (the last that feeds it) is
released with ranges missing, those are read from the Store on a thread of
its own only if the readers wrote at least half the file or at most
`FILL_GAPS` (8 MiB) is missing; otherwise the copy is dropped, so a program
that reads a few blocks of a large file never pulls the rest. The fill
stops at its next 8 MiB block when the mount ends, and drops its Store
client. Each complete 8 MiB block of the copy starts its write-back at once
(`POSIX_FADV_DONTNEED` on the written range: it starts write-back of the
range's dirty pages without waiting and drops the range's pages already
clean), so a copy leaves no dirty pages behind for a later Commit to wait
on. Later opens of that content pass through.

| Request | Answer |
| --- | --- |
| Read-only open, unchanged, copy complete, no cached open of the inode, no content mutation in flight, nothing changed the inode while the open decided, no install since it read the base | `FOPEN_PASSTHROUGH`; the copy is registered (`FUSE_DEV_IOC_BACKING_OPEN`) and the serial pinned in the Workspace |
| Read-only open while the inode has a passthrough open, nothing written to it since its backing was registered, no content mutation in flight, no cached open | The same backing id, pinned too. Decided on the inode's record, not its rows: a chmod or utimes (a metadata row) leaves it passing through |
| Open for writing | The ordinary cached open, counted as a change of the inode before it is answered. While the inode is in passthrough mode the kernel refuses it with `EIO` (and sends its RELEASE before it returns); once the last passthrough handle closed it is admitted, even before that RELEASE reaches the daemon |
| SETATTR size (`truncate(2)`) while the inode has a passthrough open | Refused `ETXTBSY`, unless it comes through a non-passthrough handle of the inode (a cached open, or a writer admitted beside the backing): also the SETATTR of an `O_TRUNC` open answered with passthrough |
| Anything else (a changed file not already passing through, no copy, a cached open of the inode, a writer or write while the open decided or in flight, a pin refused during a merged Commit, an install between the open's base read and its pin, a writeback mount, a mount whose backing ioctl failed `EPERM`, `ELOOP` or `EOPNOTSUPP`, after which it asks for no other) | The ordinary cached open (`FOPEN_KEEP_CACHE`) |

Linux 6.12 fails with EIO an open whose mode conflicts with its inode's
(`fs/fuse/iomode.c`: cached and passthrough opens never coexist, every
passthrough open of an inode names one backing file, and an open without
`FOPEN_PASSTHROUGH` of an inode in passthrough mode is refused even with
`FOPEN_DIRECT_IO`). Every passthrough open of an inode reads that one
backing file (`fs/fuse/passthrough.c`), so the file must not change while
the kernel holds it, and no writer may be given the copy. No writer is: the
kernel refuses one while the inode is in passthrough mode, and an inode
with a cached open is never put into that mode. A read-only open's shared
writable mapping is refused by the kernel (EACCES). The daemon refuses a
size change, and each passthrough open pins its serial in the Workspace
(`layerfs_vfs::KernelPins`) until its RELEASE: a merged Commit that changes
the *content* of a pinned file, or brings back a pinned file the Workspace
removed (with the other side's value), is refused `LiveConflict` (code
`Busy`, nothing published) and succeeds once the readers closed. A merge
that changes only a pinned file's metadata (mode, times, link count) or
removes it installs: the reader keeps its copy, as an unlinked file keeps
its bytes. An open pins only once it decided to pass through, after its
Store reads and under the mount's lock. A first registration counts the
Workspace's installs before it reads the base and again once pinned, and is
served as before when they differ: an install after the pin meets it, one
before it is seen. An open answered from an existing backing is pinned with
no such check: the backing's own handles hold pins of the serial, so no
fence covers it (a fence is refused while a changed serial is pinned; an
exempt one is not fenced) and no install changed its content meanwhile; so
an open that began before the backing existed is still answered from it,
never refused by the kernel. An open answered the ordinary way keeps no pin
and refuses no Commit. While the Commit installs, the serials whose content
it changes are fenced and their opens served as before; every merged
install runs under such a fence ([Commit](../commit/README.md)).

The `Busy` refusal lasts as long as the reader: a long-lived holder, such
as a server that keeps a data file open or a running program (the kernel
holds its binary open as the process's `exe_file`), keeps every merged
Commit that changes that file's content refused until it closes the file
or exits. A Commit of the Workspace's own changes is never refused for it.

A read-only open reads the file's content outside the mount's lock and
decides under it. Each mount counts, per inode, its open handles and the
changes since an open began: a writer admitted (before its OPEN is
answered) or released (after its last write), a CREATE, and each content
mutation (a WRITE or a size change) both when it arrives and once it was
replied; a mutation is in flight between the two, also while it waits
behind a Commit's mutation hold. An open registers a copy only when that
count is unchanged and nothing is in flight, so a writer that opened, wrote
and closed meanwhile, or a path truncate admitted before the open but
applied after its read, never leaves a copy of the old content registered.
Unlink, link and rename change names, not a serial's content;
preallocation and range copies answer `ENOSYS`. An inode already passing
through stops passing through at its first WRITE (in the window before the
last passthrough RELEASE arrives, the kernel admitted a writer).

A mapping outlives its open: a mapping made through a passthrough open maps
the copy itself, and after `close` the pin and the passthrough mode end at
the RELEASE while the mapping still shows the bytes it mapped, like a
`MAP_PRIVATE` view of the old content, even after a writer or a Commit
changed the file. An evicted copy stays valid while mapped.

The daemon learns that the kernel left passthrough mode only from the last
RELEASE, which the kernel sends in the background after the close. Until it
arrives, a path truncate is refused `ETXTBSY` and a merged Commit
`LiveConflict` although no reader is open any more; the next try after the
RELEASE succeeds. No kernel-visible state tells the daemon sooner, except
an admitted writer's own handle, which SETATTR honours. When the session
releases the mount (its drain completed), the mount's pins, backing ids and
gap fills end, whoever still holds the mount's state.

## Related

- [Kernel routes](README.md): ports, operations and coherence rules.
- [Daemon](../daemon/README.md), [Daemon: Control calls](../daemon/control-calls.md): who attaches, detaches, drains and forces.
- [Overlay](../overlay/README.md): open state and lookup references.

## Writeback mounts

A Workspace attached with `AttachWith { writeback: true }` (`--writeback`)
negotiates `FUSE_WRITEBACK_CACHE`. The kernel then owns the file size and
`O_APPEND`, keeps written pages dirty and writes them out later as WRITEs
carrying `FUSE_WRITE_CACHE`. The adapter sends every WRITE of such a mount
as `Position::At(offset)` with `cached` false: no mapped-store clip, no
`Position::End` and no deferred page invalidation. FLUSH, FSYNC and
FSYNCDIR still answer `ENOSYS`: the kernel writes its dirty pages out, waits
for the replies and reports a refused one before it consults
`no_flush`/`no_fsync`, so `close`, `fsync` and `msync` return after the
write-out. `syncfs` does not wait for FUSE write-out and is not used.

A refused write-out WRITE (one carrying `FUSE_WRITE_CACHE`; a direct
WRITE's error is its writer's answer) records its serial on the session
(`KernelSession::take_writeout_failures`); the next Commit refuses `Failed`
at `commit:writeback` naming up to 16 paths and the count, and clears the
record. An unlinked file the base never held is counted as `N file(s) with no
name left`; an unlinked one the base holds is still named by its path there.
The writer's own `fsync` or `msync` still reports the error (`errseq`), but
the drain's `fsync` and close consume the error the kernel keeps on the file
(`AS_EIO`), so a writer's later `close` may return 0: the Commit's refusal is
the report that cannot be missed.

A drain's own failed `fsync` fails closed. Linux 6.12 `fuse_fsync` waits for
the running write-outs only after `file_write_and_wait_range` succeeded, and
that call fails when the file holds a write-out error this descriptor has not
seen, also one left over from an earlier write-out. So a successful `fsync`
means every write-out of the file has been answered, and a failed one does
not. The drain records the serial as a write-out failure, does not try that
file again by any name, drains the other files and then fails: a status or
unmount drain refuses `Failed` (at `drain` or `unmount:drain`), and a Commit
refuses `Failed` at `commit:writeback` and publishes nothing. The drain a
Commit makes before resolving retained custody does not refuse for it: the
resolution publishes nothing, and the Commit's own drain then refuses.
Because the record holds the serial, the error a status or unmount drain consumed still
refuses the next Commit. The next Commit's `fsync` waits for the write-outs
unless a newer one has failed, so once the failing write-outs are over a
Commit proceeds.

A write-out that was still running when a Commit refused after a failed
`fsync` records its failure afterwards and refuses a later Commit. The one
exception: a serial such a refusal marked and that has no name left (link
count zero, or neither a local row nor a base inode) is dropped from the
record, since no Commit can publish it. A file that still has a name is
always reported again. A refusal marks the files it names that are still
open for writing and whose `fsync` did not succeed in that drain, since only
their write-outs can be running. A mark ends once a drain's `fsync` of the
file succeeds (a status's or an unmount's too), or once a later Commit has
read the record and the file has no writable handle left (an unlinked file
still held open keeps it). A write refused after that is reported like any
other, also for a file removed since.

A normal unmount does not end the record unseen. After its drain and dirty
check (a dirty view answers `Dirty` first), a recorded failure the next
Commit would report refuses it `Failed` at `unmount:writeback`, naming the
files; nothing is unmounted and the record stays, so asking again refuses
again. A Commit reports it once (`commit:writeback`, publishing nothing) and
clears it, and the unmount can then follow; a discarding or forced unmount
drops it. The machine's unmount record does not keep these refusals, made
before any teardown effect: this one, the `unmount:drain` one, and a refusal
for retained Commit custody (`admission`, or `force:custody` for a forced
unmount)
([`unmount_guard.rs`](../../../../control/crates/layerfs-sandbox/src/record/unmount_guard.rs)),
so the next call reaches the daemon. The check is an observation before
terminal admission, like the dirty check: a write-out refused between it and
the detach ends with the mount. A view can be clean although a write-out
was refused: the file was removed, or the overlay was too full to store its
new times as well.

Not covered: an error the kernel raised by itself, with no refused WRITE in
the record, that a writer's own `fsync`, `msync` or `close` consumed before
any drain saw it.

A rename or a link writes nothing out, and the drain lists the files once.
The [writeback handle counts](../overlay/README.md#open-state) supply that
list and let a name change check the affected inode directly. A Commit's
listing starts a watch in the same owner job. If a file the mount holds open
for writing gains a name after it (renamed, exchanged or linked), the capture
refuses `Busy`: nothing is captured or published, and the next Commit drains
the file under its new name. A close before the rename writes out the file,
but the handle can still count as open until the daemon handles the kernel's
RELEASE, so capture can still refuse. A
program that keeps renaming files it holds open for writing can make every
Commit refuse while it runs. Not covered, and still captured empty or partial:
a file under a renamed directory, and data not yet written out in a file that
is not renamed or linked, whether written after the drain's `fsync` or in a
file created or truncated after the listing and kept open.

The daemon drains before a Commit, for `Request::Drain` (sent by the control
route before a status) and before a normal unmount's dirty check; a
discarding or forced unmount does not. The drain opens every linked file the
mount holds open through a writable handle by a name the kernel itself gave
it, checks it, `fsync`s and closes it. A writeback mount records, for each
regular file the kernel references, every `(parent, name)` it received the
file under (LOOKUP, a READDIRPLUS entry's own name, CREATE, MKNOD, LINK),
moves the name on a rename, removes it on an unlink or a rename over it
(only that name of a hard-linked file) and drops them all on FORGET (overlay
`kernel/names.rs`); directories keep their retained parents. `ls -l` and
`find` list through READDIRPLUS, so the kernel references the listed files
without a LOOKUP, and their names are recorded there. One name uses a compact
packed allocation. Multiple aliases use an ordered set keyed by parent and
raw name, with per-alias edits recorded in the undo journal. Removing all but
one alias returns the entry to the compact representation. A binding change finds
name holders among the serials its own job changed or bound. The drain's
identity check rejects stale names after a merge rebinds them. The
[writeback RSS test](../../../../engine/crates/layerfs-daemon/tests/writeback_faults2/memory.rs)
checks a 3 MiB budget for the mount's additional resident memory with 20,000
referenced single-name files. The drain walks a name's chain from the mount
directory with `openat`: each directory `O_PATH | O_DIRECTORY |
O_NOFOLLOW`, the file `O_RDONLY | O_NOFOLLOW | O_NONBLOCK`, and `fstat` must
show a regular file with the serial's inode on the mount directory's own
device (`st_dev`). So a renamed directory is walked at its current name,
depth is no path length limit, no symlink is followed, no FIFO opened and
nothing mounted below the Workspace reached. A file none of its kernel
names reaches (none recorded: opened by a name since unlinked, its other
names never looked up; or each gone under it, a directory above it renamed
by an installed merge) is named from the live view instead, as the dirty
check names it, its components kept as raw bytes, and walked the same way
(a limit of this fallback: a file with no binding of its own under a
directory the Workspace renamed takes its base path, the directory's old
name, so its walk fails and the drain refuses).
An unlinked file is skipped: it is not committed. A file that no name
reaches refuses `Busy` (`commit:drain`, `drain`, `unmount:drain`) naming
what is known (a failed `fsync` is not that case: it refuses `Failed`, as
above, and no other name is tried). Dirty pages exist only while a file is open, since its
release writes them out; RELEASE follows `close` asynchronously, so a drain
right after a close can still open that file once, which is harmless. A
drain lasts as long as the kernel takes to write the dirty bytes out: each
`fsync` waits for that file's write-out, so a large unwritten file makes the
Commit, status (`Drain`) or unmount that drains wait for it; the reserved
recovery slot serves `Drain` for status all the same.

A merged Commit of a writeback Workspace refuses `LiveConflict` (`Busy`)
when a regular file the merge changes is referenced by the kernel (a lookup
with a count, or an open file of the mount): its cached pages and size could
not be corrected by an install. A file the kernel does not reference has
neither, so the merge installs as on a default mount. Before the unheld
check refuses for files the kernel references only through cached names
(no descriptor or mapping), the Commit sends `inval_entry` for every
recorded name of every such file, however many (only the refusal is limited
to 16 paths), outside every owner job and lock, and waits at most 100 ms for
the references to go (FORGET); gone, the held check decides. The mutation
hold does not stop a first LOOKUP, so the install's own owner job, which
swaps the root kernel lookups see, checks the references again: one found
there to a regular file (a symlink, directory or special file is never
refused; a writeback mount records a name for exactly the regular files the
kernel references, so the job knows the kind without a read) refuses the
install. After the publication that is `LiveConflict` with the Commit
published and the Workspace not advanced (`LocalFailure`); its next Commit,
or a normal unmount of the writeback mount, resolves it once, after a drain
(so a still-open late descriptor's dirty pages are rows it sees) and with the
same release first. If only kernel references still block it, the install waits:
the request is refused with that `LiveConflict` again (`Busy`, publication
known), and rows written meanwhile over files the merge did not change stay
valid on the merged root. If rows written since the capture overlap what the
merge changed (a late writer's bytes), the custody is settled instead: the
capture folds back onto the old base and the Commit continues as an
ordinary merged Commit with the Branch head that holds the publication. Its
merge base is the capture's own candidate root, not the old base: the
publication already holds the capture's changes, so only the rows written
since and what the head gained since are merged, and another Workspace's
later delete or revert of the capture's change is kept. An overlap becomes
the usual content `Conflict` (both sides kept) or a `LiveConflict` while
referenced, and no byte is dropped. A discarding unmount of a writeback
mount needs no resolution: it ends the Workspace and the publication stays
in the Branch.
Proofs:
[`tests/writeback`](../../../../engine/crates/layerfs-daemon/tests/writeback/main.rs).
