# Kernel routes

> **Status:** Current architecture guide for LayerFS 2.0.0; maintained with the source.

How the kernel reaches a mounted Workspace: route-neutral mount ports, then FUSE or a loopback NFSv3 export, with the cache-coherence rules both keep.

| | |
| --- | --- |
| Layer | [Engine](../README.md) |
| Crates | `layerfs-vfs` (the mount ports, `ports/`), `layerfs-fuse`, `layerfs-nfs` |
| Source | [`layerfs-vfs/src/ports`](../../../../engine/crates/layerfs-vfs/src/ports), [`layerfs-fuse/src`](../../../../engine/crates/layerfs-fuse/src), [`layerfs-nfs/src`](../../../../engine/crates/layerfs-nfs/src), [pinned fuser fork](fuse.md#fuser-git-dependency) |
| Uses | [Workspace](../workspace/README.md), [Overlay](../overlay/README.md) |
| Used by | [Daemon](../daemon/README.md) |
| Flows | [A Workspace session](../../flows/workspace.md) |

## Picture

```text
 any process that sees the mount (shell, Exec, external executor)
         | ordinary filesystem calls
 +-------v---------------- kernel ---------------------+
 |  FUSE driver (/dev/fuse)    |  NFSv3 client         |
 +-----------------------------+-----------------------+
         |                         | TCP 127.0.0.1:<port>
 +-------v-----------+     +-------v-------------+
 | layerfs-fuse      |     | layerfs-nfs         |
 |  KernelSession    |     |  Server, Kernel     |
 |  (patched fuser)  |     |  (synthetic kernel) |
 |  KernelFilesystem |     |  RPC/XDR/MOUNT      |
 +-------+-----------+     +-------+-------------+
         +-----------+-------------+
 +-------------------v--------------------------------+
 | layerfs-vfs ports                                  |
 |  MountServices -> RequestServices, Fence           |
 |  KernelRead KernelData KernelMutation              |
 |  DirectoryStream            Phase timing           |
 +-------------------+--------------------------------+
                     | impl MountServices for Mounted (daemon)
 +-------------------v--------------------------------+
 | Workspace visits ---> Overlay (own SQLite file)    |
 |      | base reads (never under the Workspace lock) |
 |      v                                             |
 |  Store (committed base)                            |
 +----------------------------------------------------+
```

One engine mount of a Workspace is served by exactly one route. The daemon
chooses it, attaches it and tears it down. The route per platform is the
`kernel` field of [`control/SUPPORT.json`](../../../../control/SUPPORT.json),
generated from [`support.rs`](../../../../control/crates/layerfs-machine/src/table/support.rs):
`"nfs"` for the macOS `host` platform only; `"fuse"` for macOS docker,
apple-container and lima and for Linux `host` and docker; `null` (unsupported)
for every other row, Windows included
([Control: Machines](../../control/machines/README.md)). A daemon launched for
host mode on Linux takes `fuse-user` instead: FUSE mounted for an ordinary
user through `fusermount3` ([FUSE](fuse.md#the-fuse-user-route-fusermountrs)).

## What it does

### Ports (`ports.rs`)

| Item | What it is | Source |
| --- | --- | --- |
| `MountServices` | One mounted Workspace; `request(&Fence)` makes a fresh per-request scope with no provider I/O, no new cache and no whole-Workspace lock | [`mount.rs`](../../../../engine/crates/layerfs-vfs/src/ports/mount.rs) |
| `RequestServices` | What one kernel request may ask. Acquiring calls (`observe_visit`, `read_visit`, `mutate_visit`, `directory_visit`, `publish_cookies`, `base`, `recognize`, `reserve_serial`) are refused once the fence stops; disposal calls (`reply_attempted`, `close_file`, `close_directory`, `forget`) never are | [`mount.rs`](../../../../engine/crates/layerfs-vfs/src/ports/mount.rs) |
| `Fence` | One mount's terminal stop, set once by forced teardown and never cleared; it keeps the mount's `FailedDemands` (count, first and latest cause) | [`mount.rs`](../../../../engine/crates/layerfs-vfs/src/ports/mount.rs) |
| `BaseDemandFailed` | A Store read for one request failed; only `Fence::failed_demand` builds it, so every marker has its record | [`mount.rs`](../../../../engine/crates/layerfs-vfs/src/ports/mount.rs) |
| `ServiceReply<T>` | A value plus the completion receipt; the value drops first | [`mount.rs`](../../../../engine/crates/layerfs-vfs/src/ports/mount.rs) |
| `Mounted` | The daemon's implementation over a `BoundWorkspace`. Each owner job runs in the call, on the receive worker's thread, and its future only carries the answer; the fence is checked before the job, and on entry to and every poll of the wait for a Store reader | [`ports.rs`](../../../../engine/crates/layerfs-daemon/src/ports.rs) |
| `wait` | Runs a port's future on the request's own thread: ready at the first poll, or the thread parks until the waker or the mount's forced stop unparks it. `KernelRead`, `KernelData` and `KernelMutation` call it and return their answer; only an enumeration is a future itself | [`wait.rs`](../../../../engine/crates/layerfs-vfs/src/ports/wait.rs) |

A job already admitted is awaited to its original result even after the fence
stops: a stopped mount starts nothing new and still gives back what it holds.

### Operations (`operations/`)

```text
 LOOKUP/GETATTR/OPEN/OPENDIR   KernelRead::prepare
   loop: observe_visit -> Value(Decided) | Refused | Needs(n): base(); supply; repeat
 READ/READLINK                 KernelData::read
   read_visit -> local window; base() only for inherited bytes
 mutation                      KernelMutation::perform
   reserve_serial (creates) -> recognize (WRITE) -> mutate_visit loop
   Applied{publication} -> reply attempt -> reply_attempted, exactly once
 READDIR                       DirectoryStream
   directory_visit -> window -> kernel takes k -> publish_cookies(k names)
```

| Type or module | Kernel requests | Source |
| --- | --- | --- |
| `KernelRead` | LOOKUP, GETATTR, OPEN, OPENDIR; holds nothing after its visits (a LOOKUP also carries the directory it named, and a refused LOOKUP the directory row its own job read) | [`lookup.rs`](../../../../engine/crates/layerfs-vfs/src/requests/lookup.rs) |
| `KernelData` | READ, READLINK; one reply body: a resident whole file's or a single chunk's slice of the cached body, or bytes the reply owns (a local window, a link target, a multi-part chunked range flattened for the single-slice reply). Dropping it, after the reply or without one, releases the body (layerfs-project#393) | [`read.rs`](../../../../engine/crates/layerfs-vfs/src/requests/read.rs) |
| `KernelMutation` | Every changing request; holds one `Publication` ticket until `replied` | [`mutation.rs`](../../../../engine/crates/layerfs-vfs/src/requests/mutation.rs) |
| `DirectoryStream` | READDIR (FUSE negotiates plain READDIR with `FOPEN_KEEP_CACHE | FOPEN_CACHE_DIR`, refusing READDIRPLUS with `ENOSYS`, priming `InodeMemo` and `SiblingGroup` from cached lengths) and NFS READDIRPLUS with attributes; only accepted names become valid offsets, and `publish_kernel_cookies` returns outgoing serials atomically. A FUSE window lists a few names more than a reply of the mount's size holds: that size and the length of an entry are learned from the last reply (137 names of up to 8 bytes for one page, 109 of 14, 69 of 40), an NFS window up to `PAGE_ROWS` (1,024). After a window of removed names only, the next is twice as large. A listed name of at most 22 bytes is carried in place (`NameBytes`) from the decoded page to its publication. The statement that reads a window's local names reads the kind of each one's inode with it, and the whole row only for a reply with facts; while no capture is open it seeks that row by the active generation, else by the latest one of the view | [`directory.rs`](../../../../engine/crates/layerfs-vfs/src/requests/directory.rs) |
| `create` | CREATE, MKNOD (regular only), MKDIR, SYMLINK; mode masked to `0o7777` | [`create.rs`](../../../../engine/crates/layerfs-vfs/src/requests/create.rs) |
| `write` | WRITE at the kernel's offset (at most `WRITE_WINDOW`); SETATTR of mode, size, mtime; `time` converts any instant of an `i64` second and a nanosecond in `[0, 10^9)` exactly, `(i64::MIN, 0)` included (only FUSE sends times before 1970: NFSv3 seconds are unsigned) | [`write.rs`](../../../../engine/crates/layerfs-vfs/src/requests/write.rs) |
| `link`, `remove`, `rename` | Rename flag `0` replaces, `1` (no-replace) does not, any other is `Invalid` | [`rename.rs`](../../../../engine/crates/layerfs-vfs/src/requests/rename.rs) |
| `flush` | FLUSH, FSYNC, FSYNCDIR: `Synchronize::NotImplemented`; nothing is buffered in the daemon (on a writeback mount the kernel writes its dirty pages out before it would send them) | [`flush.rs`](../../../../engine/crates/layerfs-vfs/src/requests/flush.rs) |
| `unsupported` | xattrs, ACCESS, locks, BMAP, IOCTL, POLL, LSEEK, FALLOCATE, COPY_FILE_RANGE: `Absent::NotImplemented`; FIFOs, sockets, devices and foreign uid/gid: `NotPermitted` | [`unsupported.rs`](../../../../engine/crates/layerfs-vfs/src/requests/unsupported.rs) |

`Declined` is a definite answer with no publication: `Refused(Refusal)`,
`NoSpace`, `Contended` or `TargetTooLong`. Each failure type keeps the
request's identity and what it still owns; `relinquish` ends only a fenced
request or one whose base demand failed. Base reads run between owner
visits, after the visit's receipt dropped, so no request holds the Workspace
lock while it waits on the Store.

### Phase timing (`phase.rs`)

`Phases` keeps one count and one nanosecond total per `Phase`: `ReadVisit`,
`ReadSupply`, `MutateVisit`, `MutateSupply`, `MutateRelease`,
`DirectoryVisit`, `DirectoryFinish`, `Forget`, `CloseDirectory`
([`phase.rs`](../../../../engine/crates/layerfs-vfs/src/requests/phase.rs)).
The running callback's `Phases` sits in a thread-local that only the FUSE
`Timed` guard sets
([`accounting.rs`](../../../../engine/crates/layerfs-fuse/src/request/accounting.rs)),
so NFS calls charge nothing.

### Coherence

```text
 request A (mutation)                 request B (read)
   mutate_visit -> owner job commits publication P_A (ticket T_A)
   reply A composed from P_A          observe_visit after B arrived:
   reply A attempted                  sees P_A if it ran after it
   reply_attempted(T_A)  <- only after A's reply attempt
 kernel drops an attribute reply sampled before a newer inode version
```

| Rule | FUSE | NFS | Source |
| --- | --- | --- | --- |
| Replies come from published state | `published(value, expected)`; `Incoherent::Unpublished` or `Foreign` refuses the reply | Reply only when the published stat names the expected serial; else `NFS3ERR_IO`, mutation retained | [`request/coherence.rs`](../../../../engine/crates/layerfs-fuse/src/request/coherence.rs), [`mutation.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/mutation.rs) |
| Entry and attribute lifetime | `TTL` 60 s for names, attributes, and missing names (`NAME_TTL = TTL`); outgoing files use `Duration::ZERO` on LOOKUP and READDIRPLUS; bounds how long the kernel answers alone, never makes an answer correct | `actimeo=60` and close-to-open | [`reply.rs`](../../../../engine/crates/layerfs-fuse/src/request/reply.rs), [`export.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/export.rs) |
| Page cache on open | Kept: default mounts use `FUSE_NO_OPEN_SUPPORT`; writeback mounts set `FOPEN_KEEP_CACHE` on and `FOPEN_DIRECT_IO` off (`open_flags`); directories set `FOPEN_KEEP_CACHE | FOPEN_CACHE_DIR` (`open_dir_flags`) | client cache | [`request/reply.rs`](../../../../engine/crates/layerfs-fuse/src/request/reply.rs) |
| Ready receipt | Names its route (`Fuse` or `FuseUser`) and the negotiated connection facts | Names the `Nfs` route; connection facts zero, `mount_id` the export's port; `holds_writes` is true, so Status drains first | [`mount.rs`](../../../../engine/crates/layerfs-protocol/src/daemon/mount.rs) |
| WRITE count | Full count or an error, never short | Short only after a later window failed; earlier windows stay published | [`request/coherence.rs`](../../../../engine/crates/layerfs-fuse/src/request/coherence.rs), [`mutation.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/mutation.rs) |
| Inode number | Root is inode 1; any other serial is serial + 1 | `fileid`: the same number, so a git index written through one route matches the other | [`number.rs`](../../../../core/crates/layerfs-content/src/filesystem/name/number.rs) |
| Hard links | Aliases share one serial, so one kernel inode | Aliases share one serial, so one `fileid` | [`link.rs`](../../../../engine/crates/layerfs-vfs/src/requests/link.rs), [`attributes.rs`](../../../../engine/crates/layerfs-nfs/src/protocol/attributes.rs) |
| Ticket release | After the one reply attempt (fuser reports no send result) | After `write_record` returns | [`coherence.rs`](../../../../engine/crates/layerfs-fuse/src/request/coherence.rs), [`server.rs`](../../../../engine/crates/layerfs-nfs/src/server.rs) |
| After a Commit installs a root other than the one shown | `inval_entry` per stale child name before `inval_inode` per stale referenced serial (after `answered(folder)` barriers), before the answer | Mode-preserving SETATTR refresh through the client, after the answer and best effort (at most 4,096 inodes) | [`invalidate.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/fuse/invalidate.rs); [FUSE](fuse.md), [NFS](nfs.md) |
| Durability of a reply | `FLUSH`/`FSYNC`/`FSYNCDIR` answer `ENOSYS` once; the kernel then reports success and stops sending them | WRITE answers `FILE_SYNC`, meaning published, but the client can hold a finished `write(2)` until the file is closed; the daemon flushes the client before each Commit and status: the flush helper when set, else the export volume's own flush (`sync_volume_np(<dir>, SYNC_VOLUME_WAIT)` on macOS, `sync(2)` elsewhere); a failed flush refuses the Commit as `Failed` at `commit:flush`, and a status says so in `drain` | [`flush.rs`](../../../../engine/crates/layerfs-vfs/src/requests/flush.rs), [`mutation.rs`](../../../../engine/crates/layerfs-nfs/src/procedures/mutation.rs), [`nfs/flush.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/flush.rs) |

An install of the Workspace's own captured root sends nothing: the tree the
mount shows is unchanged. The overlay is disposable and never synchronized to
stable media.

## Invariants

| Rule | Enforced by |
| --- | --- |
| The kernel decides access: `allow_other,default_permissions` (on `fuse-user` no `allow_other` unless the mount asked for it, `--allow-other`, #1207: only the owner's identity enters; with it, any identity under the mode bits); the library uid filter is off (`SessionACL::All`) | [`mount.rs`](../../../../engine/crates/layerfs-fuse/src/mount.rs), [`attach.rs`](../../../../engine/crates/layerfs-fuse/src/session/attach.rs) |
| Every inode shows the configured command uid and gid; a chown to anything else is `EPERM`; mode bits beyond `0o7777` and special files are refused | [`unsupported.rs`](../../../../engine/crates/layerfs-vfs/src/requests/unsupported.rs), [`create.rs`](../../../../engine/crates/layerfs-vfs/src/requests/create.rs) |
| Stable identity: one serial per inode for the mount's life, across rename, Commit and install; NFS handles are stable per mount and stale across mounts | [`attributes.rs`](../../../../engine/crates/layerfs-fuse/src/attributes.rs), [`handle.rs`](../../../../engine/crates/layerfs-nfs/src/protocol/handle.rs) |
| Exact request ownership: each received unit has one disposition; a failure is retained with its future and inputs, never replayed | [`requests.rs`](../../../../engine/crates/layerfs-fuse/src/dispatch/requests.rs), [`failure.rs`](../../../../engine/crates/layerfs-fuse/src/request/failure.rs) |
| Exact open and lookup ownership: a LOOKUP or READDIRPLUS entry counts one kernel reference in its deciding job and FORGET gives it back; while it lasts the file is in use, open or not. OPENDIR, and OPEN on a writeback mount or for NFS, record a descriptor in their deciding job, which RELEASEDIR and RELEASE give back; a stopped fence never refuses disposal | [`mount.rs`](../../../../engine/crates/layerfs-vfs/src/ports/mount.rs), [`references.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/references.rs) |
| A mutation takes effect at the commit of its one owner job; the reply is built from that job's values and a published mutation is never undone | [`coherence.rs`](../../../../engine/crates/layerfs-fuse/src/request/coherence.rs) |
| READDIR publishes exactly the accepted names as offsets before its reply | [`directory.rs`](../../../../engine/crates/layerfs-vfs/src/requests/directory.rs) |
| Kernel writeback is off by default: `FUSE_WRITEBACK_CACHE` is selected only for a mount attached with `writeback: true` (FUSE only; the NFS route and a kernel without it refuse `Unsupported`). Without it every `write(2)` is published before it returns; with it the kernel holds dirty pages until `close`, `fsync`, `msync` or the daemon's drain before a Commit or status | [`mount.rs`](../../../../engine/crates/layerfs-fuse/src/mount.rs), [`writeback.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/writeback.rs), [FUSE](fuse.md#writeback-mounts) |
| FUSE uses the pinned organization fork directly | [`layerfs-fuse/Cargo.toml`](../../../../engine/crates/layerfs-fuse/Cargo.toml), [`Cargo.lock`](../../../../Cargo.lock), checked by [`check_product_boundary.py`](../../../../tools/check_product_boundary.py); see [FUSE](fuse.md#fuser-git-dependency) |
| Filesystem access needs no Exec registration: any process that sees the mount is served the same way | [`mount.rs`](../../../../engine/crates/layerfs-vfs/src/ports/mount.rs) (no command crosses `RequestServices`), [engine guide](../../../../engine/AGENTS.md) |

## Limits and failures

| Limit or failure | Value or error | Source |
| --- | --- | --- |
| READ and WRITE window | `READ_WINDOW` 128 KiB, `WRITE_WINDOW` 256 KiB; FUSE negotiates `READ_WINDOW` as `max_write`; larger is `EINVAL` | [`types.rs`](../../../../engine/crates/layerfs-overlay/src/contract/types.rs), [`callbacks.rs`](../../../../engine/crates/layerfs-fuse/src/request/callbacks.rs) |
| FUSE input per request | `MAX_INPUT_BYTES` = `READ_WINDOW` + 510; more is `ENOTCONN` | [`disposition.rs`](../../../../engine/crates/layerfs-fuse/src/dispatch/disposition.rs) |
| Name length | 255 bytes; longer is `ENAMETOOLONG` / `NFS3ERR_NAMETOOLONG` | [`callbacks.rs`](../../../../engine/crates/layerfs-fuse/src/request/callbacks.rs), [`mutation.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/mutation.rs) |
| Symlink target | Shorter than one page (FUSE: negotiated page size; NFS: `LINK_PAGE` 4096); else `ENAMETOOLONG` | [`create.rs`](../../../../engine/crates/layerfs-vfs/src/requests/create.rs), [`mutation.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/mutation.rs) |
| Serial allocator contended | `EAGAIN` / `NFS3ERR_JUKEBOX`; nothing created | [`attributes.rs`](../../../../engine/crates/layerfs-fuse/src/attributes.rs), [`mutation.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/mutation.rs) |
| Overlay full | `ENOSPC` / `NFS3ERR_NOSPC`, only for a known rollback | [`mutation.rs`](../../../../engine/crates/layerfs-vfs/src/requests/mutation.rs) |
| Store full when a create needs new inode serials | `ENOSPC` / `NFS3ERR_NOSPC`, only for a known rollback; nothing created, the mount serves on. While its range lasts, a create succeeds | [`ports.rs`](../../../../engine/crates/layerfs-daemon/src/ports.rs) |
| Failed base read of one request | `EIO` for that request; the mount keeps serving; recorded in `FailedDemands` | [`terminal.rs`](../../../../engine/crates/layerfs-fuse/src/request/terminal.rs) |
| Forced teardown | Waiting requests answer `ENOTCONN` | [`terminal.rs`](../../../../engine/crates/layerfs-fuse/src/request/terminal.rs) |
| STATFS / FSSTAT | Fixed declared values (2^30 blocks and files), not capacity | [`inline.rs`](../../../../engine/crates/layerfs-fuse/src/request/inline.rs), [`program.rs`](../../../../engine/crates/layerfs-nfs/src/procedures/program.rs) |
| NFS record and WRITE | `RECORD_LIMIT` 2 MiB per RPC record; `WRITE_LIMIT` 1 MiB per WRITE call | [`rpc.rs`](../../../../engine/crates/layerfs-nfs/src/protocol/rpc.rs), [`mutation.rs`](../../../../engine/crates/layerfs-nfs/src/procedures/mutation.rs) |
| NFS connections | `CONNECTIONS_HELD` 16 per export; one more takes the place of the oldest that has not named the export, else is closed at once | [`server.rs`](../../../../engine/crates/layerfs-nfs/src/server.rs) |
| NFS synthetic kernel | 65,536 lookup references (default), 1,024 file and 256 directory descriptors | [`references.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/references.rs) |
| Application WAL SQLite database in an NFS Workspace (macOS) | First query fails `SQLITE_CANTOPEN` (14); convert to `journal_mode=DELETE` before import | [NFS](nfs.md) |
| FUSE route outside Linux | `attributes`, `mount`, `request` and `session` build on Linux only | [`lib.rs`](../../../../engine/crates/layerfs-fuse/src/lib.rs) |

## Demonstration

```text
 kernel_mount / kernel_coherence   (Linux, /dev/fuse, SYS_ADMIN)
   fixture Store + Branch -> daemon Service -> Mount -> Attach (real FUSE)
   -> ordinary fs calls by child commands (uid 65534), never registered
   -> Unmount (revoke, detach) -> checks
```

| Test or example | Command | Platform | Shows |
| --- | --- | --- | --- |
| [`mount.rs`](../../../../engine/crates/layerfs-daemon/tests/kernel/mount.rs) | `cargo +1.85.1 test --locked -p layerfs-daemon --test kernel mount -- --test-threads=1` | Linux, `/dev/fuse`, `SYS_ADMIN` | The complete root read through ordinary calls with exact modes, times, owners, listings, bytes and link targets; refusals; full drain; two Workspaces mounted independently |
| [`coherence.rs`](../../../../engine/crates/layerfs-daemon/tests/kernel/coherence.rs) | `cargo +1.85.1 test --locked -p layerfs-daemon --test kernel coherence -- --test-threads=1` | Linux, `/dev/fuse`, `SYS_ADMIN` | Shared-mapping stores are published; a LOOKUP racing create, unlink or rename never binds a stale inode; under concurrent append no size or read is behind a returned write and reads never shrink ([sizes in flight](fuse.md#sizes-while-a-write-is-in-flight)) |
| [`remove_dir_all.rs`](../../../../engine/crates/layerfs-daemon/tests/kernel/remove_dir_all.rs) | `cargo +1.85.1 test --locked -p layerfs-daemon --test kernel remove_dir_all -- --nocapture --test-threads=1` | Linux, `/dev/fuse` (`SYS_ADMIN` as root via direct mount, or `fusermount3` as an ordinary user) | High-concurrency `remove_dir_all` of a hardlink-heavy `node_modules/.pnpm` (3,500 packages, 32 removers): no request is retained, the doctor's `broken` stays null and the mount serves on (#1426) |
| [`fuse_user.rs`](../../../../engine/crates/layerfs-daemon/tests/standalone/fuse_user.rs) | `cargo +1.85.1 test --locked -p layerfs-daemon --test fuse_user -- --test-threads=1` | Linux, `/dev/fuse`, `fusermount3` (package `fuse3`); run as an ordinary user, or as root (the daemon and commands then run as `nobody`) | The real daemon on `fuse-user`: an explicit target adopted, served without `allow_other` (root is refused), committed and kept; an `allow_other` attach mounted with it (its mount row carries `allow_other`; run as root, root reads a file under the mode bits) when `/etc/fuse.conf` holds `user_allow_other`, else refused at `attach:allow-other` with its bind released and nothing mounted; the home's folder with writeback; a full target refused before any mount; a bound abort control on every Ready receipt, or a failed Attach with the mount removed and the bind released; another command identity refuses startup; a fake `fusermount3` first on the daemon's `PATH` that stalls is killed at `HELPER_WAIT` and the attach refused with nothing mounted; one that mounts but keeps the device has its mount found in the table and detached once |
| [`explicit_target.rs`](../../../../engine/crates/layerfs-daemon/tests/mounted/explicit_target.rs) | `cargo +1.85.1 test --locked -p layerfs-daemon --test mounted explicit_target -- --test-threads=1` | Linux, `/dev/fuse`, `SYS_ADMIN` | The direct route at an explicit target: a full one refused at `attach:target`, an empty one adopted, served through `allow_other` and kept after unmount; a held target refused to a second Workspace, sequential or racing, with nothing stacked, and freed by the unmount; a tmpfs mount point and a symbolic link refused; a target under a hung (unserved) FUSE mount stalls only its own attach while another attach and an unmount proceed |
| [`daemon.rs`](../../../../engine/crates/layerfs-nfs/tests/export/daemon.rs) `explicit_target` | `cargo +1.85.1 test --locked -p layerfs-nfs --test export explicit_target` | macOS, Linux (recording helpers) | The NFS route at an explicit target: refusals before any helper, adoption, and one Workspace holding a target (sequential, another spelling, racing; freed at unmount) |
| [`daemon.rs`](../../../../engine/crates/layerfs-nfs/tests/export/daemon.rs) `path` | `cargo +1.85.1 test --locked -p layerfs-nfs --test export path` | macOS, Linux (recording helpers) | Each NFS export is mounted by its own random path alone: MNT of `/` or of another export's path is refused, EXPORT lists nothing, and a failed mount helper's report hides the path |
| [`connections.rs`](../../../../engine/crates/layerfs-nfs/tests/export/connections.rs) | `cargo +1.85.1 test --locked -p layerfs-nfs --test export connections` | any (in-process loopback export, no kernel mount) | With every connection taken, a new one takes the place of the oldest that has not named the export (by its path or a handle), and is closed when every one has; a client is served on beside others that keep connecting, a closed connection frees its slot, and a full export stops promptly |
| [`dispatch.rs`](../../../../engine/crates/layerfs-fuse/tests/request/dispatch.rs) | `cargo +1.85.1 test --locked -p layerfs-fuse --test request dispatch` | any (no kernel) | A parked request resumes on its own thread and drain waits for it; a panic keeps its future and another mount stays usable |
| [`wait.rs`](../../../../engine/crates/layerfs-vfs/tests/kernel/wait.rs) | `cargo +1.85.1 test --locked -p layerfs-vfs --test kernel wait` | any | A ready future answers at its first poll; one that is not parks its thread and is polled again there |
| [`protocol.rs`](../../../../engine/crates/layerfs-nfs/tests/export/protocol.rs) | `cargo +1.85.1 test --locked -p layerfs-nfs --test export protocol` | any (no network) | XDR round trips and bounds, fragment joining and `RECORD_LIMIT`, `AUTH_UNIX` headers, handles stable per mount and stale after it |
| [`write.rs`](../../../../engine/crates/layerfs-nfs/tests/nfs_cases/write.rs) | `cargo +1.85.1 test --locked -p layerfs-nfs --test nfs_cases write::` | any (in-process loopback export, no kernel mount) | Every changing NFS procedure; tickets released only after the reply; silly renames and AppleDouble names |
| [`view.rs`](../../../../engine/crates/layerfs-nfs/tests/apple_double/view.rs) | `cargo +1.85.1 test --locked -p layerfs-nfs --test apple_double view` | any (in-process loopback export, no kernel mount) | A `._` file the Workspace holds is listed, read, written, replaced and removed as any other file and committed; a new companion still stays in export memory |
| [`refresh.rs`](../../../../engine/crates/layerfs-nfs/tests/export/refresh.rs) | `cargo +1.85.1 test --locked -p layerfs-nfs --test export refresh` | any (in-process loopback export, no kernel mount) | A refresh chmod changes nothing; a user chmod inside the mark window is applied and the refresh chmod after it does not undo it |

Run each under a wall timeout of at most 120 s, each kernel binary alone in a
container with `--device /dev/fuse --cap-add SYS_ADMIN --security-opt
apparmor=unconfined`, as the removed nightly CI lane did.

## Pages

| Page | What it covers |
| --- | --- |
| [FUSE](fuse.md) | Session startup, drain and forced stop, dispatch, requests and replies, mount syscalls, invalidation, and the authorized fuser 0.18.0 patches. |
| [NFS](nfs.md) | The loopback NFSv3 export: server, RPC/XDR, handles, directories, changes, refresh after install, AppleDouble files, mount options and application SQLite on NFS. |
