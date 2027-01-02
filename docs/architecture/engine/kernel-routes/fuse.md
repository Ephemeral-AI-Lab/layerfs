# FUSE

> **Status:** Current architecture guide for LayerFS 2.0.0; maintained with the source.

The FUSE route of [Kernel routes](README.md): one Workspace over one `/dev/fuse` connection with the owner-authorized patched fuser 0.18.0.

| | |
| --- | --- |
| Source | [`layerfs-fuse/src`](../../../../engine/crates/layerfs-fuse/src) (`session/`, `dispatch/`, `request/`, `mount/`, `coherence/`), [fuser fork](https://github.com/Ephemeral-AI-Lab/fuser/blob/9f8c02261306f933590e57c3da291003263217bb) |

`attributes`, `mount`, `request` and `session` are `#[cfg(target_os = "linux")]`;
`coherence` and `dispatch` build everywhere
([`lib.rs`](../../../../engine/crates/layerfs-fuse/src/lib.rs)). The daemon
owns one `KernelSession` per attached Workspace; dependencies run daemon ->
fuse -> workspace, never back.

## Session startup (`session/attach.rs`, `mount.rs`)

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
   Receipt     negotiation and /proc/self/mountinfo row
   Abort       bind the abort control for this connection
 Ok(KernelSession)      any failure -> AttachFailure{phase, cause, teardown, ...}
```

| `AttachPhase` | On failure | Source |
| --- | --- | --- |
| `Filesystem`, `Directory`, `Device`, `Mount` | Remove the directory it made, stop the request owner | [`attach.rs`](../../../../engine/crates/layerfs-fuse/src/session/attach.rs) |
| `Handshake`, `Spawn`, `Serving`, `Receipt`, `Abort` | Stop service and keep an unverified session without a path-based detach. With identity evidence, use `force_unmount()`. Attach passes the same `Drained` or `StillMounted` receipt to the daemon. | [`attach.rs`](../../../../engine/crates/layerfs-fuse/src/session/attach.rs) |

| Negotiated value | Value | Source |
| --- | --- | --- |
| Flags | `FUSE_ASYNC_READ`, `FUSE_BIG_WRITES`, plus `FUSE_MAX_PAGES` when offered; a kernel missing either required flag fails INIT `Unsupported`. Without writeback also `FUSE_NO_OPEN_SUPPORT` (protocol 7.23), required the same way: [files open without a request](#files-open-without-a-request). When the kernel offers both READDIRPLUS flags a default mount selects them together. The writeback profile selects `FUSE_WRITEBACK_CACHE` (bit 16, `WRITEBACK_CACHE` in the protocol) for a mount attached with `writeback: true`; a kernel that does not offer it fails INIT and the Attach is refused `Unsupported` | [`mount.rs`](../../../../engine/crates/layerfs-fuse/src/mount.rs) |
| `max_write`, `max_readahead` | `READ_WINDOW` (128 KiB) | [`mount.rs`](../../../../engine/crates/layerfs-fuse/src/mount.rs) |
| `max_background`, `congestion_threshold` | 1, 1; a writeback mount uses `WRITEBACK_BACKGROUND` (4) for both, chosen by an exploratory measurement | [`mount.rs`](../../../../engine/crates/layerfs-fuse/src/mount.rs) |
| Time granularity; `page_size` | 1 ns; `sysconf(PAGE_SIZE)` for the symlink-target limit | [`mount.rs`](../../../../engine/crates/layerfs-fuse/src/mount.rs) |
| Receive loops | `RECEIVE_SLOTS` = 2, one loop per slot | [`disposition.rs`](../../../../engine/crates/layerfs-fuse/src/dispatch/disposition.rs) |

Serving is returned only after the mount exists, INIT completed and every
receive loop entered; a spawn or a probe of the mount is not that evidence.

## Drain, force and invalidation

Daemon teardown uses one path (`RevokeForUnmount` then ticketed `DetachRevoked`):
`force_unmount()` writes the bound abort control once when available, stops
request service and immediately attempts `MNT_DETACH` or `fusermount3 -uz`,
then verifies `/proc/self/mountinfo` against the mount identity captured at
attach (rejecting stacked mounts and unreadable tables). A failed detach
(`StillMounted`) keeps the revoked generation available for an explicit
ticketed retry. `force_unmount()` is the only teardown of a `KernelSession`:
there is no plain, reversible detach.

The session removes a private directory only while its identity still
matches. It leaves adopted directories untouched. Worker cleanup never
revisits the path. After the bounded drain a pending session stays
charged until the last user exits. The daemon keeps Store protection
throughout the drain.

Dropping a `KernelSession` performs no detach, abort, join or revocation;
`Drained` is necessary for terminal unmount, not sufficient. The daemon uses
the `Invalidator` only for a Commit that installs a root other than the one
shown: before the install for the files it removes
([below](#files-a-merge-removes)), after it for each `Stale::Inode`,
`Stale::Removed` or `Stale::Entry` that `stale_after_install` returns
([`invalidate.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/fuse/invalidate.rs)),
except inodes the kernel does not reference (see [below](#late-lookup-answers)).
The adapter itself defers one inode invalidation after an `O_APPEND` WRITE
whose resolved end differs from the kernel's (see
[Writes and `O_APPEND`](#writes-and-o_append)); it runs on the page thread
because an invalidation waits for pages a writer keeps locked until its
request is answered, which a receive loop must never wait for.

### Cached directory listings

On an ordinary Linux mount the first OPENDIR for a directory returns
`FOPEN_KEEP_CACHE` and `FOPEN_CACHE_DIR`. The kernel can serve a listing without
READDIR. It detects local namespace changes when a scan starts. After a
merged install the daemon invalidates the changed names of each directory
before its inode. The name notification waits for the directory lock. A
reader filling the listing from the previous tree therefore finishes before
the daemon drops its pages.

A directory position records the last name the reply accepted. After a
cache miss the kernel may present that position on a different open handle,
even when the first has closed. The overlay keeps these positions with the
directory's lookup reference until FORGET. A new scan from the beginning
that reaches the daemon replaces the old positions, even when the directory
is now empty. Overlapping opens drop cached pages and use private positions
that they release on close. This makes a reader resuming by position see
local edits and prevents a long-lived reader from pinning every subsequent
listing. Writeback and NFS also keep positions on each handle.

See [cookie publication](../../../../engine/crates/layerfs-overlay/src/kernel/cookie.rs)
and [the install walk](../../../../engine/crates/layerfs-store-service/src/workspace/commit/merge.rs).

For a complete reply, the open handle remembers the final offset together
with its namespace revision, installed generation and base root. The next
read at that offset still checks the live mount and descriptor. An exact
match saves a second merge of the directory just to find its end. A short
reply, a change of view or a new handle cannot supply that answer.
The publishing job rejects a duplicate rewind before it detaches the
cached pages, preserving all positions published since that rewind.

### Adaptive READDIRPLUS

A mount without writeback selects `FUSE_DO_READDIRPLUS` and
`FUSE_READDIRPLUS_AUTO` together. Linux can send PLUS even for the first
page of a names-only listing. [`plus.rs`](../../../../engine/crates/layerfs-fuse/src/request/plus.rs)
keeps 16 caller slots per mount, each with three relaxed atomics. Starting reads of two distinct files
predicts demand for attributes on the next listing. A second directory
without intervening reads, a caller collision or a second of inactivity
clears the prediction. Plain READDIR never asks for attributes.

On successive listings of distinct directories by the same caller, PLUS
can also supply child directory lookups from the inline metadata already
decoded for file types. This path applies only to the first page of a
clean inode-cached listing. It reads no additional metadata or lengths,
skips regular files and symlinks, and uses the same publication checks.

The reply budget comes from the actual PLUS buffer, capped at one read
window and one page of rows. Both wire forms occupy the same bytes. The
adapter converts only the prefix that fits and asks the publishing job to
take a lookup per verified entry. The job checks that no revision or install
passed the reading visit and that no affected inode is outgoing. It declines
a batch with an existing lookup reference. Hard links never participate in
the grant, so a writer cannot be active under another name. A mismatch
publishes the offsets alone. A successful grant records the parent of each
outstanding answer before a later install can invalidate it. Such entries
use the ordinary LOOKUP lifetimes for name and attributes separately.
Linux snapshots the attribute version before requesting the page
([`readdir.c`](https://github.com/torvalds/linux/blob/v6.6/fs/fuse/readdir.c#L329)).
For an inode the kernel already holds, [`fuse_change_attributes`](https://github.com/torvalds/linux/blob/v6.6/fs/fuse/inode.c#L266)
ignores an older version or an unstable size. Writes advance the version
([`file.c`](https://github.com/torvalds/linux/blob/v6.6/fs/fuse/file.c#L1030))
and truncate marks size unstable during SETATTR
([`dir.c`](https://github.com/torvalds/linux/blob/v6.6/fs/fuse/dir.c#L1798)).

Dots, unverified names, reused cookies and replies without a grant carry the
real inode number and type in the directory record, with zero lookup node ID.
They populate no inode cache and need no FORGET. A subsequent open or stat
can perform an ordinary LOOKUP.

### Late LOOKUP answers

The kernel makes the inode a LOOKUP answer names only when the program that
asked runs again (`fuse_iget` after `request_wait_answer`). An inode
invalidation before that finds no inode and does nothing, and the answer then
brings the mode, size and time from before the install, valid for the 60 s
attribute lifetime: a `stat` shows them, and a read is cut at the old size.
An inode that exists already is safe: the invalidation raises its
`attr_version`, and the kernel drops an older answer.

So the daemon asks the engine which changed files the kernel references and in
which folders it looked them up (`kernel_lookups`, one short owner job per 512
changed inodes; a LOOKUP counts its reference in the job that decides its
answer, so none is missed), and sends one entry notification to each of these
folders (`Invalidator::answered`) before the inode notifications. An entry
notification takes the folder's lock, which a program holds from its LOOKUP
until the inode exists. The name does not matter. A pass remembers up to
512 folders to skip repeated waits. Eviction can repeat a harmless wait.

A lookup through several folders (a hard link) may need every parent.
The owner returns the highest cached parent serial, then serves at most
512 parents per job in increasing order up to that serial. A FORGET cannot
shift later results, and new lookups cannot extend the walk. A pending
answer pins its parent. One such walk covers the rest of this pass.
The Commit sends the notifications outside the owner job and outside the
publication lane. The in-lane probe, name expiry and removed-page eviction
only ask which serials have lookup rows and never enumerate parents.

A file the kernel used after its one LOOKUP answer makes it wait for nothing:
a request that names the file (an OPEN, a GETATTR, a LOOKUP in a directory)
comes from a kernel that has the inode, and that inode is from this answer.
With two answers counted nothing is concluded, since the other one may be on
its way. So programs that read what they look up do not hold up a Commit;
programs that only `stat` may.

### Files a merge removes

A program may open a path in the moment between the install of a merge and the
notification that takes the old name out of the kernel. The kernel still knows
the file that had it. Where an OPEN is sent, its answer is `ESTALE` and the
kernel looks the path up again (`do_filp_open`, `LOOKUP_REVAL`). A mount that
is asked no OPEN refuses nothing: the program has the old file, and the first
READ that the kernel cannot serve itself gives the program `ESTALE`.

So the kernel has to ask before the install, not after it. Once a merge is known and
before the publication lane, the Commit (`BoundWorkspace::announce_removed`)

1. marks the files and folders that the merged root no longer has
   (`Overlay::set_outgoing`, one owner job). From then on a LOOKUP answer that
   names such a file gives its name no lifetime, so every open of the path is
   one LOOKUP, as it is one OPEN on a mount that sends them. The mark is read
   in the job that decides the answer (`Overlay::outgoing`): one decided before
   the install cannot be used for another open after it;
2. sends one entry notification for each name that these files had, and for
   each that the merge takes from a file or folder that stays (a rename), when
   the kernel references it. It only ends the name's lifetime (`FUSE_EXPIRE_ONLY`,
   `Invalidator::expire`). It waits for the folder's lock, and so for every
   answer from before the mark that first brings the name.

After the install the daemon invalidates every changed name, including
replacements. This can take the folder lock again. The same walk gives
Workspace status both sides of each changed binding.

The file and the pages stay until the notifications after the install. A LOOKUP that is answered before it names the same file, whose pages
are still there: the program reads them without a request. (If the names were
dropped here, each of these programs would read the file anew from the
daemon, and a READ that the install overtakes is `ESTALE`.) What is open
already goes on as it would with OPEN: a descriptor from before the install is
`ESTALE` once its pages are gone. An open with `O_TRUNC` that looked up the
path before the install and sends its SETATTR after it is answered `ESTALE`
too, for a size that names no descriptor only (`MutationReply::Attr`): the
kernel looks the path up again and truncates the new file. An append has no
second request before its first WRITE, which finds the file gone (`ENOENT`).

Three limits:

- A name without a lifetime is looked up again without the folder's lock, and
  no notification waits for such an answer. One decided before the mark and
  taken in after the notification would give the name its lifetime again, and
  an open of the path between the install and the notification after it would
  get the old file. Mounts without OPEN use a year for positive names
  (`NAME_TTL`). Writeback mounts keep the 60 s name lifetime. A failed
  Commit leaves its mark. What
  is left is a walk the kernel repeats after an `ESTALE` (`LOOKUP_REVAL`): it
  asks for each name of the path again. The name of a file that is gone gets
  another file then, under the lock. Only `link` can ask so for a name that
  was good, when its other path was the stale one.
- A name taken from a file that stays is ended but not marked: the mark is the
  file's, and would leave its other names without a lifetime after the install.
  A LOOKUP between the two gives the name its lifetime back, until the
  notification after the install. One that a merge step in the lane takes is
  told only after it.
- A kernel before 6.2 does not know the flag and drops the file with the name.
  Opens by the path are as good; a few more READs meet the install.

A folder that goes keeps its name until after the install. Programs may have it
as their working directory, and this Commit may still fail. Its attributes get
no lifetime instead, and the kernel drops those it has (`Invalidator::attributes`,
after the LOOKUP answers on their way). With `default_permissions` the kernel
then asks for them at every step into the folder (`fuse_permission`); once it is
gone the answer is `ESTALE` and the path is looked up again. Nothing below it
needs a notification.

To find these names the Commit compares the listings of its own root and of the
merged one. After the install the daemon walks both saved roots again,
including every replacement. Workspace status uses the before and after
serials from that walk to follow names across the install.

The install clears the mark in its own job. A Commit that fails leaves it, and
the next merge replaces it: the kernel looks these names up at every open
until then.

A merge step in the lane that removes further files and folders marks those as
well. When the kernel references one of them the Commit gives the lane back,
sends their notifications, and takes the lane once more at the head it merged
with; a head that moved meanwhile refuses the Commit `LiveConflict`, naming
them. A Commit that merges nothing announces nothing.

## Dispatch (`dispatch/`)

```text
 kernel -> receive loop thread (2 per mount)
   MountRequests::receive()   terminal? -> EIO reply, Disposal::Terminal
   Received::request(bytes)   > MAX_INPUT_BYTES -> ENOTCONN
   RequestOwner::serve(future)  poll here; Pending -> park until woken
     Complete -> completed += 1
     Retained(error) or panic -> keep first cause, count later, terminal
```

The first request refused after a retained failure writes one stderr line
(`daemon.log`), `LAYERFS_MOUNT_STOPPED <mount directory>: <cause>`, in one
attempt and after its own reply, so a log that blocks does not hold the
caller; a mount nobody uses after the failure gets no line. The doctor
reports the same cause as [`workspace.activity`](../../control/doctor/checks.md), and the stopped
mount makes the Workspace broken (`Binding::broken`, from `Kernel::stopped_by`): `workspace status`
(from `WorkspaceStatus.broken`) and `sandbox get` (from the list's `broken`) read it as `broken`,
`reason: failed`, `fix: layerfs workspace unmount <ws>` (#1426, #469,
[Control calls](../daemon/control-calls.md#broken-workspaces), [`workspace.status`](../../api/sdk/workspace.md#workspacestatus), [`sandbox.get`](../../api/sdk/sandbox.md#sandboxget)). Both take only
the innermost cause: the outer errors print the request, which can hold file
bytes.

A request that ends itself (fenced, failed base demand, stale serial) is
`Complete`, not `Retained`, so it never makes the mount terminal.

| Item | Meaning | Source |
| --- | --- | --- |
| `MountRequests` | Per-mount request owner: counts, retained failures, parked threads, and its `Fence`. Each serving thread reuses one thread-local `Waker`. A completed future drops before the lock records completion and clears active state. A retained reply or a poll panic stops admission and counts one failure under the lock; only the first failure's original cause (the error, or the panic payload) is kept, and a later one's is dropped. The future, panicked or not, and any later cause drop only after the lock is released, so a destructor that panics again cannot poison it. Its permit stays active through destruction, including unwinding. The transition to zero active requests notifies any quiescence waiters. | [`requests.rs`](../../../../engine/crates/layerfs-fuse/src/dispatch/requests.rs) |
| `MountWork` | `active`, `retained`, `requests`, `completed`, `terminal` | [`work.rs`](../../../../engine/crates/layerfs-fuse/src/dispatch/work.rs) |
| `stop_receive`, `stop_service` | Mark terminal. `stop_service` also stops the fence and unparks every running request. The last active request wakes any `wait_quiescent` callers, including while receiving remains open. | [`requests.rs`](../../../../engine/crates/layerfs-fuse/src/dispatch/requests.rs) |
| `finish` | Requires a terminal owner with no active requests. After detach and join it releases the first failure's cause outside the lock and clears the count. The drain receipt derives active and retained counts from the registered threads and the failure count before release. `inspect_failure` and `stopped_by` read the first cause in place. No failed request is retried or credited as completed. | [`requests.rs`](../../../../engine/crates/layerfs-fuse/src/dispatch/requests.rs) |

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
| Missing LOOKUP name | Negative entry (node 0), 60 s (`TTL`); every create, link, mkdir, symlink or rename through the mount replaces it | [`reply.rs`](../../../../engine/crates/layerfs-fuse/src/request/reply.rs) |
| FLUSH, FSYNC, FSYNCDIR and the unsupported set; OPEN of a regular file, except on a writeback mount | `ENOSYS` | [`callbacks.rs`](../../../../engine/crates/layerfs-fuse/src/request/callbacks.rs) |
| Shared-mapping store | WRITE with `FUSE_WRITE_CACHE`, counted in `store_units`, at its own offset (a writeback mount: an ordinary WRITE, below) | [`callbacks.rs`](../../../../engine/crates/layerfs-fuse/src/request/callbacks.rs) |
| WRITE through an `O_APPEND` descriptor (the file flags of every WRITE, ABI 7.9) | Written at the file's end as the engine job finds it (`Position::End`), not at the kernel's offset; the full count is replied, then the inode's pages are invalidated if the two ends differ | [`callbacks.rs`](../../../../engine/crates/layerfs-fuse/src/request/callbacks.rs), [`mutation.rs`](../../../../engine/crates/layerfs-fuse/src/request/mutation.rs) |
| Reply not composable from the published result | `EIO`, request retained | [`mutation.rs`](../../../../engine/crates/layerfs-fuse/src/request/mutation.rs) |

| Identity | Rule | Source |
| --- | --- | --- |
| Inode number | Root serial is inode 1; any other is serial + 1; 0 is `ESTALE`. NFS's `fileid` follows the same rule | [`number.rs`](../../../../core/crates/layerfs-content/src/filesystem/name/number.rs), [`attributes.rs`](../../../../engine/crates/layerfs-fuse/src/attributes.rs) |
| Generation | The mount's `owner_id` | [`reply.rs`](../../../../engine/crates/layerfs-fuse/src/request/reply.rs) |
| Link count | Directory: 0 once a non-root directory is removed, else 1 (root included); others: namespace references | [`attributes.rs`](../../../../engine/crates/layerfs-fuse/src/attributes.rs) |
| Block size (`st_blksize`) | Empty regular file: 64 KiB (`EMPTY_FILE_BUFFER_BYTES`), so programs that size their buffers from it write a new file in fewer WRITEs; every other file: 4 KiB, because a program that seeks fills its whole buffer each time. It is a suggestion and says nothing about storage | [`attributes.rs`](../../../../engine/crates/layerfs-fuse/src/attributes.rs) |
| Times | One stored mtime shows as atime, mtime, ctime and crtime | [`attributes.rs`](../../../../engine/crates/layerfs-fuse/src/attributes.rs) |

### Files open without a request

The default profile. The first OPEN is answered `ENOSYS`; the kernel then opens
every file by itself, keeps its pages across opens as `FOPEN_KEEP_CACHE` would
(`fuse_file_open`, `fc->no_open`), and sends no OPEN, FLUSH or RELEASE any more.
READ, WRITE, GETATTR and SETATTR name the inode; the handle they carry names
nothing and is ignored, and CREATE answers one of the same kind. A file that
CREATE opened before the first OPEN was answered still sends its RELEASE, which
is answered and changes nothing.

The reference that the kernel's lookups hold until FORGET says that a file is in
use: an inode with an open file or a mapping is never forgotten. So a file whose
last name goes stays readable and writable through what had it open, as an
[orphan](../overlay/lifetimes.md#orphans). What the engine no longer learns is
when a file is closed; nothing waits for it ([digests](../overlay/payload.md#digests)).

A [writeback mount](#writeback-mounts) keeps OPEN and RELEASE: its drain must
know the files that are open for writing. Directories keep OPENDIR and
RELEASEDIR, and the [NFS route](nfs.md) its own descriptors.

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
| `open_device` | `open("/dev/fuse", O_RDWR)` | The session takes it; the `Invalidator` has the other one (a duplicate) for the one notification that the library does not send, and goes with the session |
| `attach` | `mount` type `fuse`, source `layerfs` | The daemon is mount owner; commands enter through `allow_other` |
| `attach_user` | `fusermount3` (setuid helper on `PATH`) | `Mounting::User` (the `fuse-user` route): no `allow_other` by default, so only the owner's identity, which the commands share, enters; with `SessionConfig::allow_other` (a host mount's `--allow-other`, below) it is added and any identity enters under `default_permissions`; type `fuse`, source `layerfs` as for `attach` |
| `detach_lazy` | `umount2(dir, MNT_DETACH)`; `fusermount3 -uz -- dir` for `Mounting::User` | Forced teardown: detaches the mount from the namespace immediately even while external processes hold descriptors or working directories there; bounded by `HELPER_WAIT` on `Mounting::User` |
| `is_mount_point`, `mount_entry`, `entries`, `mounted_at` | read `/proc/self/mountinfo` | Rejects same-device bind targets and stacked rows at the target or control path; collects target and control in one table scan; sends nothing to the mount. Used after `detach_lazy` to verify the mount left the table before completing forced teardown |
| `abort_control`, `control_root` | open `<control>/<minor>/abort`; mount `fusectl` | Only a major-0 `fuse`/`layerfs` row; `/sys/fs/fuse/connections`, else a private 0700 copy (in a Sandbox, `/layerfs/daemon/fusectl`). The daemon requires a writable control on both routes: if missing or denied, Attach unwinds the mount and reports `attach:abort` after disposal (or `unmount:still_mounted` if disposal cannot confirm detach). Every `KernelSession::attach` requires it |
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
`Attach { allow_other: true }` (flag bit 3; a host mount's
`--allow-other`) adds `allow_other` before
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
directory. The daemon reports `attach:mount` and keeps the target reserved.
An unsettled helper or a request owner that failed to close blocks a new
attachment. Neither failure triggers a retry. Both `fusermount3 -u` and
`-uz` have the same bound. A timeout returns `ETIMEDOUT`. The fake-helper tests cover both settled refusals
and a lost device followed by a refused detach. The latter keeps the
binding and makes no second helper call on a new attach request.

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
at fixed revision [`9f8c02261306f933590e57c3da291003263217bb`](https://github.com/Ephemeral-AI-Lab/fuser/blob/9f8c02261306f933590e57c3da291003263217bb),
package version 0.18.0. The dependency is declared directly in
[its manifest](../../../../engine/crates/layerfs-fuse/Cargo.toml); the
[root lockfile](../../../../Cargo.lock) records that Git source and commit.
There is no local vendor, patch application or crates.io override. The branch
name is not the dependency identity and no published package is required. The
revision is the candidate from [fuser #3](https://github.com/Ephemeral-AI-Lab/fuser/pull/3).
Before release, verify that the fork retains the pin under a protected tag.
Fork rulesets refuse branch force-pushes and tag moves or deletions.

The fork owns four changes independently of LayerFS:

| Change | Behavior | Used here |
| --- | --- | --- |
| [Signed timestamps](https://github.com/Ephemeral-AI-Lab/fuser/blob/9f8c02261306f933590e57c3da291003263217bb/src/time.rs) | Count nanoseconds forward from a negative whole second and avoid signed-minimum negation overflow. | Signed mtimes; the adapter's own [timestamp conversion](../../../../engine/crates/layerfs-fuse/src/attributes.rs) follows the same rule. |
| [Session lifecycle](https://github.com/Ephemeral-AI-Lab/fuser/blob/9f8c02261306f933590e57c3da291003263217bb/src/session/lifecycle.rs) | Additive `Session::into_runner`, `SessionRunner` and `SessionMonitor`; all-loop startup observation and retained original receiver joins and cleanup outcomes. `Session::run` remains available. | [Attach and the fence watcher](../../../../engine/crates/layerfs-fuse/src/session/attach.rs), [session facts](../../../../engine/crates/layerfs-fuse/src/session/state.rs) and [drain](../../../../engine/crates/layerfs-fuse/src/session/drain.rs). |
| [Receive buffer](https://github.com/Ephemeral-AI-Lab/fuser/blob/9f8c02261306f933590e57c3da291003263217bb/src/read_buf.rs) | Receive loops allocate `max_write + 4096` after INIT; the handshake keeps the maximum buffer. | Two loops, each negotiated to 128 KiB + 4 KiB, rather than 16 MiB + 4 KiB. |
| [Directory replies](https://github.com/Ephemeral-AI-Lab/fuser/blob/9f8c02261306f933590e57c3da291003263217bb/src/reply.rs) | READDIRPLUS can return names without lookups, bound a reply before taking references, and set separate name and attribute lifetimes. | The adapter can decline a lookup without losing the directory inode number. |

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
fresh `cargo fetch --locked` (the bundle tool's `fetch` step) before offline
builds, since a Cargo home holds only the revisions it fetched.

The earlier local-patch mechanism and its source/verification records remain
[available at the deletion-parent snapshot](https://github.com/Ephemeral-AI-Lab/layerfs/tree/8cfb6e273470d0bb2a4ec5a9256fcf4972441eb5/engine/patches/fuser-0.18.0).
Their original verdicts, including the Linux fractional signed-minimum FAIL and
its owner acceptance, are unchanged. Moving the source to the fork does not
re-run or broaden those proofs.

## Related

- [Kernel routes](README.md): ports, operations and coherence rules.
- [Daemon](../daemon/README.md), [Daemon: Control calls](../daemon/control-calls.md): who attaches, detaches, drains and forces.
- [Overlay](../overlay/README.md): open state and lookup references.

## Writeback mounts

A Workspace attached with `Attach { writeback: true }` (`--writeback`)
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
file again by any name, drains the other files and then fails. A status
drain refuses `Failed` at `drain`, and a Commit
refuses `Failed` at `commit:writeback` and publishes nothing. The drain a
Commit makes before resolving retained custody does not refuse for it: the
resolution publishes nothing, and the Commit's own drain then refuses.
Because the record holds the serial, the error a status drain consumed still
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
file succeeds (including a status drain), or once a later Commit has
read the record and the file has no writable handle left (an unlinked file
still held open keeps it). A write refused after that is reported like any
other, also for a file removed since.

Unmount discards the writeback error record with the Workspace.
A clean view can still have a recorded write failure, for example after
a file was removed. Commit before unmount to check for failures and
preserve the changes.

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

The daemon drains before a Commit and for `Request::Drain`, which the
control route sends before status. Unmount skips this writeback step.
The drain opens every linked file the
mount holds open through a writable handle by a name the kernel itself gave
it, checks it, `fsync`s and closes it. A writeback mount records, for each
regular file the kernel references, every `(parent, name)` it received the
file under (LOOKUP, CREATE, MKNOD, LINK; writeback does not negotiate READDIRPLUS),
moves the name on a rename, removes it on an unlink or a rename over it
(only that name of a hard-linked file) and drops them all on FORGET (overlay
`kernel/names.rs`); directories keep their retained parents. One name uses a compact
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
nothing mounted below the Workspace reached. The daemon records the name a
CREATE or RENAME makes before it replies, and until the kernel has applied
that reply it can still have the old answer for it: a cached "no such file",
or the file or empty directory a rename replaces. So when a name is missing,
names something else or may not be opened, the chain is walked once more, and
each directory is listed before a name is looked up in it. The kernel holds a directory's lock
from before it sends the CREATE or RENAME until it has applied the reply, and
a listing takes that lock: the drain waits for the change. Only a name still
missing or wrong then is refused. A directory the daemon cannot list (no read
permission, or no `/proc`) is not waited for, and any other failure starts no
second walk. A file none of its kernel
names reaches (none recorded: opened by a name since unlinked, its other
names never looked up; or each gone under it, a directory above it renamed
by an installed merge) is named from the live view instead, as the dirty
check names it, its components kept as raw bytes, and walked the same way
(a limit of this fallback: a file with no binding of its own under a
directory the Workspace renamed takes its base path, the directory's old
name, so its walk fails and the drain refuses).
An unlinked file is skipped: it is not committed. A file that no name
reaches refuses `Busy` (`commit:drain`, `drain`) naming
what is known (a failed `fsync` is not that case: it refuses `Failed`, as
above, and no other name is tried). Dirty pages exist only while a file is open, since its
release writes them out; RELEASE follows `close` asynchronously, so a drain
right after a close can still open that file once, which is harmless. A
drain lasts as long as the kernel takes to write the dirty bytes out: each
`fsync` waits for that file's write-out, so a large unwritten file makes the
Commit or status (`Drain`) wait for it. The reserved
recovery slot serves `Drain` for status all the same.

The files are opened and `fsync`ed, one after the other, on a thread that lives
for that part of the drain and has a descriptor table of its own, without
`/dev/fuse` (`unshare` with `CLONE_FILES`, then a `close` of each copy). That
`fsync` sleeps in the kernel, where no signal ends it, until the daemon's
workers answer. If the daemon is killed then, its end closes `/dev/fuse`, the kernel
aborts the connection, the `fsync` fails and the process ends. A thread that
shared the table would hold `/dev/fuse` open and wait for workers that are
gone: neither the process nor any program waiting on the mount would end. That
is still so where the thread cannot get its own table (a system call filter
that refuses `unshare`, no memory, no `/proc`); the daemon says so once on its
standard error.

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
install. After publication, an install refusal is handled inside that same original
Commit call: if installation definitely failed before changing local state and
release completes cleanly, the capture folds back onto the old base, the
Workspace returns to `Idle` (`Committed` with `folded: true`, and `merged`
when merged), and the captured candidate becomes the next merge base so a later Commit merges only later rows
and later Branch changes while preserving another Workspace's delete or revert
of the capture's change. If local settlement or release cannot complete safely,
the Workspace becomes Broken (which can surface as `LocalFailure`). No later
Commit or writeback unmount reads an old request or installs its root: unmount
ends the Workspace and the publication stays in the Branch
([Commit: terminal disposition](../commit/README.md#terminal-disposition)).
Proofs:
[`tests/writeback`](../../../../engine/crates/layerfs-daemon/tests/writeback/main.rs).
