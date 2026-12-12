# Kernel routes

> **Status:** Current architecture guide for LayerFS 2.0.0; maintained with the source.

How the kernel reaches a mounted Workspace: route-neutral mount ports for FUSE and loopback NFSv3, plus the macOS native Case-Sensitive APFS (`APFSX`, DiskImages2) CoW route, with the cache-coherence rules each keeps.

| | |
| --- | --- |
| Layer | [Engine](../README.md) |
| Crates | `layerfs-vfs` (the mount ports, `ports/`), `layerfs-fuse`, `layerfs-nfs`, `layerfs-daemon` (`workspace/apfs/`) |
| Source | [`layerfs-vfs/src/ports`](../../../../engine/crates/layerfs-vfs/src/ports), [`layerfs-fuse/src`](../../../../engine/crates/layerfs-fuse/src), [`layerfs-nfs/src`](../../../../engine/crates/layerfs-nfs/src), [`workspace/apfs`](../../../../engine/crates/layerfs-daemon/src/workspace/apfs), [pinned fuser fork](fuse.md#fuser-git-dependency) |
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
`"nfs"` for the macOS `host` platform only (served in-kernel via the native
Case-Sensitive APFS sparse-raw CoW backend by default, or loopback NFSv3 when
`LAYERFS_MACOS_ROUTE=nfs` or `LAYERFS_NFS_*` helper overrides are set); `"fuse"`
for macOS docker, apple-container and lima and for Linux `host` and docker;
`null` (unsupported) for every other row, Windows included
([Control: Machines](../../control/machines/README.md)). A daemon launched for
host mode on Linux takes `fuse-user` instead: FUSE mounted for an ordinary
user through `fusermount3` ([FUSE](fuse.md#the-fuse-user-route-fusermountrs)).

### macOS native APFSX DiskImages2 route (`workspace/apfs/`)

On macOS `host`, `ExportServing` defaults to a native Case-Sensitive APFS
(`APFSX`) DiskImages2 CoW route when `/sbin/newfs_apfs`, `/sbin/mount_apfs`, and
`/usr/bin/hdiutil` are present and neither `LAYERFS_MACOS_ROUTE=nfs` nor any
`LAYERFS_NFS_*` helper override is configured:

- **In-process DiskImages2 attach & `mount(2)`/`MNT_UPDATE` (`image.rs`,
  `pool.rs`, `layerfs-os/process/darwin.rs`):** Virtual disk images attach
  in-process via `DiskImages2.framework` (`DIAttachParams`, `autoMount = NO`,
  `setOnDiskCache:NO` on all targets, plus `setBlockSize:4096` and
  `setCommandSize:4194304` for loopback HTTP targets; zero `hdiutil` subprocess)
  and resolve their synthesized `AppleAPFSVolume` BSD node through IOKit
  (`200 µs` initial polling, `~1–3 ms`), backed by macOS `diskimagesiod`
  shared-memory direct I/O instead of `CRawDiskImage` (`diskimages-helper`).
  Each Workspace mounts in-process via `libc::mount("apfs", ...)`
  (`mount_apfs_volume`, zero `/sbin/mount_apfs` subprocess) at the selected mount
  point (default or explicit `--path`) with `MNT_DONTBROWSE | MNT_AUTOMOUNTED |
  MNT_NOATIME | MNT_IGNORE_OWNERSHIP | MNT_ASYNC | MNT_UNION` (when the directory
  is verified empty, causing `fseventsd` and Spotlight to skip the volume with
  zero `.fseventsd` pollution) and — on freshly attached `General` volumes
  (`!is_parked && pooled_lease.is_none() && !is_tiny16k`) — holds a 12 ms
  `MNT_UNION` observation window before clearing `MNT_UNION` via in-process
  `MNT_UPDATE` so cold directory tree lookups immediately run at full non-union
  APFS speed; pooled empty slices, `Tiny16k` volumes, and warm parked volumes
  keep `MNT_UNION` for zero-sleep readiness and fast `unmount(2)` teardown.
- **16 KiB / 16 GiB sparse-raw templates, pre-staged Sandbox devices, warm
  parked clean volumes & synthetic APFSX (`pool.rs`, `synth.rs`, `synth_btree.rs`,
  `synth_template.rs`, `lazy_http.rs`, `service.rs`):**
  - **Pre-staged Sandbox block devices (`layerfs-sandbox` `process/instance/create.rs`,
    `pool.rs`, `image.rs`):** When `<machine>/apfs-cache/template-16k.raw`
    already exists and `LAYERFS_MACOS_ROUTE != nfs`, `Local::create_environment`
    pre-stages `<sandbox>/apfs-pre/pool-1.raw` (`pre-16k.meta`, attached 16 KiB
    pool container) and `<sandbox>/apfs-pre/ws-0.raw` (`pre-tiny16k.meta`,
    attached 16 KiB standalone workspace container) in parallel via
    `di2_attach(..., true)` so `DiskImages2` claims `DiskArbitration` ownership up
    front. When `<machine>/apfs-cache/roots/` holds a `.raw` root image, the
    same parallel step also clones and attaches the most recently used one
    (newest `<root>.manifest` mtime, which every mount of it refreshes) as
    `<sandbox>/apfs-pre/root.raw` (`pre-root.meta`: whole disk, volume, root
    hex), so the Sandbox's first mount of that cached root skips the
    clone-and-attach. That step also mounts the volume once at
    `apfs-pre/pre-root.mnt` and unmounts it (`first_mount`): the first
    `mount(2)` of a freshly attached device costs about 30 ms more than a
    remount, wherever its image came from. Only when both the unmount and the
    volume stamp taken just after mount and just before unmount agree does the
    meta stay; a volume that stayed mounted or changed is ejected and not
    offered. The daemon then mounts the claimed device as it mounts any
    freshly attached volume (a `MNT_UNION` window, then `MNT_UPDATE`). Initial Workspace mounts atomically claim the matching slot
    (`take_prestaged_16k` for `Empty`, `take_prestaged_tiny16k` for `Tiny16k`,
    `take_prestaged_root` for that cached root only); any unclaimed slots are
    ejected on `ApfsPool::drop`, `SIGTERM` (`shutdown_idle`), and
    `layerfs-sandbox` `macos/mounts.rs::detach`.
  - **Warm parked clean volume cache & `Arc<Manifest>` LRU (`pool.rs`,
    `image.rs`):** `ApfsCache` caches up to 16 parsed `Arc<Manifest>` entries in
    memory keyed by `(root_id, mtime)` so warm remounts and clean detach plans
    clone `Arc<Manifest>` in O(1). When a local non-lazy Workspace is cleanly
    unmounted, the daemon unmounts the APFS volume (`unmount(2)`) while keeping
    the block device attached in a bounded 4-volume LRU (`ParkedVolume`, also
    promoting into `apfs-cache/roots/` via `clonefile(2)` when needed) so
    same-daemon remounts skip `DIAttachParams`. All reuse, parking, pooling,
    promotion, and untouched `dirty_report` / `diff_summary` / `prepare_commit`
    fast paths share one O(1) volume-pristine gate (`is_pristine_clean`):
    `volume_mod_stamp` (`ATTR_VOL_INFO | ATTR_CMN_MODTIME`, `~15 µs`, coherent
    in-kernel on `MNT_ASYNC` volumes) must equal the mount-time stamp with zero
    prior committed or installed live mutations. `Service::close_bound()` and
    `ApfsPool::drop` eject every pooled, parked, and unclaimed pre-staged disk;
    the `SIGTERM` self-pipe handler (`register_term_cleanup`) ejects only idle
    unmounted parked/pre-staged volumes and containers (`active == 0`), leaving
    live mounted pooled containers for launcher cleanup consistently with
    non-pooled mounts.
  - **Empty and tiny flat roots (`0..=16` root entries, total regular-file
    size `<= 1 MiB`, no subdirectories):** Empty roots (`0` entries) are served
    from a 16 GiB / 16 KiB-block sparse-raw container pool (`template-16k.raw`
    formatted with `newfs_apfs -e -b 16384`, adopting `pre-16k.meta` when
    available, adding fresh APFS slices via `newfs_apfs -A -e` synchronously in
    `acquire_empty` when no pre-created slice is ready, pre-provisioning after
    retired slices once idle, and rotating off-path after 12 retired slices or
    `> 64 MiB` physical usage). Tiny flat non-empty roots (`1..=16` entries whose
    regular-file lengths sum to `<= 1 MiB`, no subdirectories) check the warm
    parked volume and `apfs-cache` caches first, and on cold mount adopt
    `pre-tiny16k.meta` (`ws-0.raw`) or clone `template-16k.raw` into an
    independent `ws-<ns>.raw` (never pooled).
  - **Cached warm roots** adopt the Sandbox's pre-staged `root.raw` when it
    is theirs, else clone `<machine>/apfs-cache/roots/<root>.raw` in O(1) via
    `clonefile(2)` (LRU 16 roots).
  - **Unseen multi-directory roots mount over NFSv3 first (`prime.rs`):**
    production startup enables it (`ApfsCache::enable_cold_nfs`; daemons
    built directly from `ExportServingConfig`, as the daemon tests are, keep
    the APFSX attach). A `General` root with no parked volume and no cached
    image whose recorded logical regular-file bytes (the bound node's history
    record, read on the Workspace's own reader) are at most
    `LOCAL_SYNTH_MAX_BYTES` takes the loopback NFSv3 export path of
    `export_admitted`, which reads nothing ahead, instead of synthesis plus a
    `DiskImages2` attach and probe. Once that mount is ready, one background
    thread per root (utility QoS) synthesizes the root's image into the
    daemon's own `apfs/prime-<root>.raw` and promotes it into
    `apfs-cache/roots/` exactly as a clean pristine unmount promotes; later
    mounts of the root, in any Sandbox of the machine, are warm APFSX. It
    reads through the Store's control reader (`BoundWorkspace::control_operation`),
    so it goes on after the Workspace unmounts, and it attaches no device: a
    background attach that a forced stop's `SIGKILL` interrupts could finish
    in `diskimagesiod` after the Sandbox's cleanup and stay attached. The
    NFSv3 Workspace keeps the whole NFS route for its lifetime (status,
    Commit and unmount dispatch on the export's backend). A priming that
    fails, or that a forced stop's `SIGKILL` cuts short, leaves no cache
    entry; a normal close (`close_bound`, before closing Workspaces) and the
    `SIGTERM` hook wait at most 3 s for running primings. An empty or tiny
    flat root with no parked volume and no cached image takes the same NFSv3
    path while `<machine>/apfs-cache/template-16k.raw` does not exist yet,
    and its background thread builds that template (the `newfs_apfs` build
    above, its temporary image in the daemon's own `apfs/`) instead of the
    mount or `sandbox create`: later empty and tiny mounts attach a copy, and
    the next Sandbox created on the machine pre-stages them.
  - **Cold non-empty roots** load the cached sparse blocks of 16 GiB single-CIB
    `template-16g.raw` (falling back to 64 GiB `template.raw` if capacity
    requires it) via `SEEK_DATA`/`SEEK_HOLE` (advancing the latest checkpoint
    — `NXSB` copies, checkpoint map, and ephemeral objects listed in it — `16`
    xids ahead of `template.xid` so kernel APFS skips walking the entire tree
    as recently changed state on mount), open a reusable pool of up to 4
    read-only SQLite `AuxStoreReader` connections once (`open_aux_pool`), and
    synthesize valid Fletcher-64-sealed multi-level `FSROOT`, `Volume OMAP`, and
    `EXTENTREF` B-trees directly from `BaseView` (`st_ino = 16 + serial`,
    `change_time = min(mtime, now - 2s)`, batched `file_lengths()` without
    reading payloads during B-tree construction). Trees `<= 160 MiB`
    (`LOCAL_SYNTH_MAX_BYTES`) clone `template-16g.raw` into `ws-<ns>.raw`, write
    metadata blocks and multi-reader data extents (direct `whole_file_bytes` slice
    copy or `RangeCursor`), and overlap in-process `di2_attach` with
    `prepare_serials` + `kernel_mount`, promoting into
    `<machine>/apfs-cache/roots/` on clean unmount. Trees `> 160 MiB` (e.g.
    1 GiB+ files/repos) attach with **zero eager file materialization** via a
    multithreaded loopback HTTP/1.1 Keep-Alive Range server (`lazy_http.rs`,
    bounded 128 MiB `16 × 8 MiB` single-flight window cache with proactive
    4-window `32 MiB` startup prefetch across up to 4 `AuxStoreReader` workers
    and zero-copy one/two-window vectored responses) paired with a local
    DiskImages2 CoW `.shadow` file (never promoted as a standalone base image).
  - Names outside the NFD-invariant UTF-8 / 62 GiB synthetic subset (such as
    NFD-decomposing precomposed Unicode or negative mtimes) fall back cleanly
    to pipelined batched POSIX extraction (`materialize.rs`).
- **Parallel `openat(2)` / `getattrlistbulk(2)` diff & direct Commit
  (`scan.rs`, `plan.rs`, `commit.rs`, `commit_large.rs`, `inspect.rs`,
  `serving.rs`, `service.rs`):**
  Untouched volumes short-circuit `status`, `dirty`, and `commit` in `~15 µs`
  via `is_pristine_clean` (`volume_mod_stamp`). Modified volumes walk
  directories via parallel work-stealing `openat(2)` + `getattrlistbulk(2)`
  (`scan_diff` / `scan_live`, up to 8 threads keeping open FDs bounded to tree
  depth and temporarily elevating restricted directories `orig | 0o500` before
  restoring modes and `mtime`s deepest-first). When zero manifest entries were
  removed, `scan_diff` allocates nothing for unchanged entries and
  `ManifestDelta` records deferred delta updates on `ApfsState` (`pending_deltas`,
  flushed into `Arc<Manifest>` on the next dirty/commit scan so single commits
  avoid cloning cached manifests). User-created `/.fseventsd` trees are left
  intact and tracked as normal entries. Both scans drop the volume's own
  `fseventsd` bookkeeping: a `/.fseventsd` **directory** whose entries are all
  its own **regular files** (`fseventsd-uuid`, `fseventsd-journal`, and its
  16-hex-digit log segments) are written by macOS `fseventsd` into every
  writable APFS volume it watches, shortly after the mount and whatever the
  mount flags are (a pre-staged device is attached before its first mount, so
  the host's disk arbitration knows the volume and the `MNT_UNION` window does
  not keep `fseventsd` away), so they are the volume's, not the tree's. Kind
  decides as much as the name: a regular file or symbolic link named
  `/.fseventsd`, a `/.fseventsd` holding anything else (the `F6` guard's
  `/.fseventsd/no_log`), and a directory or symbolic link below it stay
  changes like any other entry. `commit_large.rs` enables `F_RDAHEAD`
  and runs parallel multi-core Pass-1 BLAKE3 Merkle-subtree hashing (up to 8
  `pread` workers over aligned 4 MiB subtrees via `blake3::hazmat`) for Guard-F1
  `file_roots` deduplication followed on miss by pipelined Pass-2 streaming
  construction (`construct_stream_pipelined`, `4 × 4 MiB` readahead ring) so
  concurrent overwrites never pair a stale Pass-1 digest with new chunks. Small
  updates (`<= 256`
  items) run `update_filesystem` with in-memory ordering (`None`), while larger
  updates spill to `FileBacking`. Commit runs directly through
  `BoundWorkspace::commit_direct` without staging payloads through
  `overlay.sqlite`.
- **Teardown & crash cleanup:** Normal unmount calls `unmount(2)` directly
  (reversibly returning `Busy` on `EBUSY` while keeping any `LazyHttpServer`
  alive), and either returns a pooled slice / parks a verified-clean volume or
  ejects the disk before
  stopping `LazyHttpServer` (handing any in-flight worker joins to a background
  reaper after socket shutdown so `Unmount` replies without waiting on pack
  reads); forced unmount uses `MNT_FORCE` and a forced eject (never parking or
  promoting). Every eject, in the daemon (template builds included) and in
  `layerfs-sandbox` pre-staging and teardown, goes through `layerfs_os::process::eject_disk` / `detach_disk`
  ([`darwin_eject.rs`](../../../../engine/crates/layerfs-os/src/process/darwin_eject.rs)):
  `DKIOCEJECT` on `/dev/rdiskN` only once none of the disk's media (its APFS
  container and volumes, from the I/O Registry) is in the kernel mount table
  and `diskarbitrationd` records no volume path for them (waiting up to 2 s;
  `unmount(2)` returns before `diskarbitrationd` sees the unmount, and an
  eject inside that window makes it list a dangling volume and show "Disk Not
  Ejected Properly"). A disk with a mounted volume is refused `EBUSY` and left
  attached. Only when the eject fails while nothing of the disk is mounted
  does `hdiutil detach` ask `diskarbitrationd` to eject it; `-force` is kept
  for explicit forced teardown (forced unmount, startup reclaim of an ended
  daemon's images, Sandbox stop/delete after `umount -f`). Non-promoted detached workspace images
  (`.raw`, `.asif`, `.shadow`) are queued to an RAII `FileReaper` joined on
  `ApfsCache::drop` after `rmdir(mount_point)` completes synchronously.
  Mount-table checks use non-blocking `getfsstat(MNT_NOWAIT)`. Startup reclaim
  (`reclaim_work`) and `layerfs-sandbox` crash cleanup eject any leftover
  `apfs-pre/` and `apfs/` (`image-path` and `shadow-path`) devices before
  removing folders.

## What it does

### Ports (`ports.rs`)

| Item | What it is | Source |
| --- | --- | --- |
| `MountServices` | One mounted Workspace; `request(&Fence)` makes a fresh per-request scope with no provider I/O, no new cache and no whole-Workspace lock | [`mount.rs`](../../../../engine/crates/layerfs-vfs/src/ports/mount.rs) |
| `RequestServices` | What one kernel request may ask. Acquiring calls (`observe_visit`, `read_visit`, `mutate_visit`, `directory_visit`, `publish_cookies`, `base`, `recognize`, `reserve_serial`) are refused once the fence stops; disposal calls (`reply_attempted`, `close_file`, `close_directory`, `forget`) never are | [`mount.rs`](../../../../engine/crates/layerfs-vfs/src/ports/mount.rs) |
| `Fence` | One mount's terminal stop, set once by forced teardown and never cleared; it keeps the mount's `FailedDemands` (count, first and latest cause) | [`mount.rs`](../../../../engine/crates/layerfs-vfs/src/ports/mount.rs) |
| `BaseDemandFailed` | A Store read for one request failed; only `Fence::failed_demand` builds it, so every marker has its record | [`mount.rs`](../../../../engine/crates/layerfs-vfs/src/ports/mount.rs) |
| `ServiceReply<T>` | A value plus the completion receipt; the value drops first | [`mount.rs`](../../../../engine/crates/layerfs-vfs/src/ports/mount.rs) |
| `Mounted` | The daemon's implementation over a `BoundWorkspace`; it checks the fence on entry to and every poll of the owner-admission and Store-reader waits | [`ports.rs`](../../../../engine/crates/layerfs-daemon/src/ports.rs) |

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
| `KernelData` | READ, READLINK | [`read.rs`](../../../../engine/crates/layerfs-vfs/src/requests/read.rs) |
| `KernelMutation` | Every changing request; holds one `Publication` ticket until `replied` | [`mutation.rs`](../../../../engine/crates/layerfs-vfs/src/requests/mutation.rs) |
| `DirectoryStream` | READDIR; only accepted names become valid offsets | [`directory.rs`](../../../../engine/crates/layerfs-vfs/src/requests/directory.rs) |
| `create` | CREATE, MKNOD (regular only), MKDIR, SYMLINK; mode masked to `0o7777` | [`create.rs`](../../../../engine/crates/layerfs-vfs/src/requests/create.rs) |
| `write` | WRITE at the kernel's offset (at most `WRITE_WINDOW`); SETATTR of mode, size, mtime | [`write.rs`](../../../../engine/crates/layerfs-vfs/src/requests/write.rs) |
| `link`, `remove`, `rename` | Rename flag `0` replaces, `1` (no-replace) does not, any other is `Invalid` | [`rename.rs`](../../../../engine/crates/layerfs-vfs/src/requests/rename.rs) |
| `flush` | FLUSH, FSYNC, FSYNCDIR: `Synchronize::NotImplemented`; nothing is buffered in the daemon (on a writeback mount the kernel writes its dirty pages out before it would send them) | [`flush.rs`](../../../../engine/crates/layerfs-vfs/src/requests/flush.rs) |
| `unsupported` | xattrs, ACCESS, READDIRPLUS, locks, BMAP, IOCTL, POLL, LSEEK, FALLOCATE, COPY_FILE_RANGE: `Absent::NotImplemented`; FIFOs, sockets, devices and foreign uid/gid: `NotPermitted` | [`unsupported.rs`](../../../../engine/crates/layerfs-vfs/src/requests/unsupported.rs) |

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
| Entry and attribute lifetime | `TTL` 60 s; bounds how long the kernel answers alone, never makes an answer correct | `actimeo=60` and close-to-open | [`reply.rs`](../../../../engine/crates/layerfs-fuse/src/request/reply.rs), [`export.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/nfs/export.rs) |
| Page cache on open | `FOPEN_KEEP_CACHE` on, `FOPEN_DIRECT_IO` off | client cache | [`request/coherence.rs`](../../../../engine/crates/layerfs-fuse/src/request/coherence.rs) |
| WRITE count | Full count or an error, never short | Short only after a later window failed; earlier windows stay published | [`request/coherence.rs`](../../../../engine/crates/layerfs-fuse/src/request/coherence.rs), [`mutation.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/mutation.rs) |
| Hard links | Aliases share one serial, so one kernel inode | `fileid` is the serial | [`link.rs`](../../../../engine/crates/layerfs-vfs/src/requests/link.rs), [`attributes.rs`](../../../../engine/crates/layerfs-nfs/src/protocol/attributes.rs) |
| Ticket release | After the one reply attempt (fuser reports no send result) | After `write_record` returns | [`coherence.rs`](../../../../engine/crates/layerfs-fuse/src/request/coherence.rs), [`server.rs`](../../../../engine/crates/layerfs-nfs/src/server.rs) |
| After a Commit installs a root other than the one shown | `inval_inode` / `inval_entry` per stale serial or name before the answer | Mode-preserving SETATTR refresh through the client, after the answer and best effort (at most 4,096 inodes) | [`invalidate.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/fuse/invalidate.rs); [FUSE](fuse.md), [NFS](nfs.md) |
| Durability of a reply | `FLUSH`/`FSYNC`/`FSYNCDIR` answer `ENOSYS` once; the kernel then reports success and stops sending them | WRITE answers `FILE_SYNC`, meaning published; the daemon flushes the client before each Commit: the flush helper when set, else the export volume's own flush (`sync_volume_np(<dir>, SYNC_VOLUME_WAIT)` on macOS, `sync(2)` elsewhere); a failed flush refuses the Commit as `Failed` at `commit:flush` | [`flush.rs`](../../../../engine/crates/layerfs-vfs/src/requests/flush.rs), [`mutation.rs`](../../../../engine/crates/layerfs-nfs/src/procedures/mutation.rs) |

An install of the Workspace's own captured root sends nothing: the tree the
mount shows is unchanged. The overlay is disposable and never synchronized to
stable media.

## Invariants

| Rule | Enforced by |
| --- | --- |
| The kernel decides access: `allow_other,default_permissions` (on `fuse-user` no `allow_other`: only the owner's identity enters); the library uid filter is off (`SessionACL::All`) | [`mount.rs`](../../../../engine/crates/layerfs-fuse/src/mount.rs), [`attach.rs`](../../../../engine/crates/layerfs-fuse/src/session/attach.rs) |
| Every inode shows the configured command uid and gid; a chown to anything else is `EPERM`; mode bits beyond `0o7777` and special files are refused | [`unsupported.rs`](../../../../engine/crates/layerfs-vfs/src/requests/unsupported.rs), [`create.rs`](../../../../engine/crates/layerfs-vfs/src/requests/create.rs) |
| Stable identity: one serial per inode for the mount's life, across rename, Commit and install; NFS handles are stable per mount and stale across mounts | [`attributes.rs`](../../../../engine/crates/layerfs-fuse/src/attributes.rs), [`handle.rs`](../../../../engine/crates/layerfs-nfs/src/protocol/handle.rs) |
| Exact request ownership: each received unit has one disposition; a failure is retained with its future and inputs, never replayed | [`requests.rs`](../../../../engine/crates/layerfs-fuse/src/dispatch/requests.rs), [`failure.rs`](../../../../engine/crates/layerfs-fuse/src/request/failure.rs) |
| Exact open and lookup ownership: OPEN/OPENDIR record a descriptor in their deciding job, RELEASE/RELEASEDIR/FORGET give it back; a stopped fence never refuses disposal | [`mount.rs`](../../../../engine/crates/layerfs-vfs/src/ports/mount.rs), [`references.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/references.rs) |
| A mutation takes effect at the commit of its one owner job; the reply is built from that job's values and a published mutation is never undone | [`coherence.rs`](../../../../engine/crates/layerfs-fuse/src/request/coherence.rs) |
| READDIR publishes exactly the accepted names as offsets before its reply | [`directory.rs`](../../../../engine/crates/layerfs-vfs/src/requests/directory.rs) |
| Kernel writeback is off by default: `FUSE_WRITEBACK_CACHE` is selected only for a mount attached with `writeback: true` (FUSE only; the NFS route and a kernel without it refuse `Unsupported`). Without it every `write(2)` is published before it returns; with it the kernel holds dirty pages until `close`, `fsync`, `msync` or the daemon's drain before a Commit, a status and a normal unmount | [`mount.rs`](../../../../engine/crates/layerfs-fuse/src/mount.rs), [`writeback.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/writeback.rs), [FUSE](fuse.md#writeback-mounts) |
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
| Failed base read of one request | `EIO` for that request; the mount keeps serving; recorded in `FailedDemands` | [`terminal.rs`](../../../../engine/crates/layerfs-fuse/src/request/terminal.rs) |
| Forced teardown | Waiting requests answer `ENOTCONN` | [`terminal.rs`](../../../../engine/crates/layerfs-fuse/src/request/terminal.rs) |
| STATFS / FSSTAT | Fixed declared values (2^30 blocks and files), not capacity | [`inline.rs`](../../../../engine/crates/layerfs-fuse/src/request/inline.rs), [`program.rs`](../../../../engine/crates/layerfs-nfs/src/procedures/program.rs) |
| NFS record and WRITE | `RECORD_LIMIT` 2 MiB per RPC record; `WRITE_LIMIT` 1 MiB per WRITE call | [`rpc.rs`](../../../../engine/crates/layerfs-nfs/src/protocol/rpc.rs), [`mutation.rs`](../../../../engine/crates/layerfs-nfs/src/procedures/mutation.rs) |
| NFS synthetic kernel | 65,536 lookup references (default), 1,024 file and 256 directory descriptors | [`references.rs`](../../../../engine/crates/layerfs-nfs/src/kernel/references.rs) |
| Application WAL SQLite database in an NFS Workspace (macOS) | Supported natively on the default macOS APFSX route; on the loopback NFS fallback (`LAYERFS_MACOS_ROUTE=nfs`), first query fails `SQLITE_CANTOPEN` (14) — convert to `journal_mode=DELETE` before import | [NFS](nfs.md) |
| FUSE route outside Linux | `attributes`, `mount`, `request` and `session` build on Linux only | [`lib.rs`](../../../../engine/crates/layerfs-fuse/src/lib.rs) |

## Demonstration

```text
 kernel_mount / kernel_coherence   (Linux, /dev/fuse, SYS_ADMIN)
   fixture Store + Branch -> daemon Service -> Mount -> Attach (real FUSE)
   -> ordinary fs calls by child commands (uid 65534), never registered
   -> Unmount (detach, drain) -> checks
```

| Test or example | Command | Platform | Shows |
| --- | --- | --- | --- |
| [`mount.rs`](../../../../engine/crates/layerfs-daemon/tests/kernel/mount.rs) | `cargo +1.85.1 test --locked -p layerfs-daemon --test kernel mount -- --test-threads=1` | Linux, `/dev/fuse`, `SYS_ADMIN` | The complete root read through ordinary calls with exact modes, times, owners, listings, bytes and link targets; refusals; reversible Busy; full drain; two Workspaces mounted independently |
| [`coherence.rs`](../../../../engine/crates/layerfs-daemon/tests/kernel/coherence.rs) | `cargo +1.85.1 test --locked -p layerfs-daemon --test kernel coherence -- --test-threads=1` | Linux, `/dev/fuse`, `SYS_ADMIN` | Shared-mapping stores are published; a LOOKUP racing create, unlink or rename never binds a stale inode; under concurrent append no size or read is behind a returned write and reads never shrink ([sizes in flight](fuse.md#sizes-while-a-write-is-in-flight)) |
| [`fuse_user.rs`](../../../../engine/crates/layerfs-daemon/tests/standalone/fuse_user.rs) | `cargo +1.85.1 test --locked -p layerfs-daemon --test fuse_user -- --test-threads=1` | Linux, `/dev/fuse`, `fusermount3` (package `fuse3`); run as an ordinary user, or as root (the daemon and commands then run as `nobody`) | The real daemon on `fuse-user`: an explicit target adopted, served without `allow_other` (root is refused), committed and kept; the home's folder with writeback; a full target refused before any mount; forced unmount when the abort control is bound; another command identity refuses startup; a fake `fusermount3` first on the daemon's `PATH` that stalls is killed at `HELPER_WAIT` and the attach refused with nothing mounted; one that mounts but keeps the device has its mount found in the table and detached once |
| [`explicit_target.rs`](../../../../engine/crates/layerfs-daemon/tests/mounted/explicit_target.rs) | `cargo +1.85.1 test --locked -p layerfs-daemon --test mounted explicit_target -- --test-threads=1` | Linux, `/dev/fuse`, `SYS_ADMIN` | The direct route at an explicit target: a full one refused at `attach:target`, an empty one adopted, served through `allow_other` and kept after unmount; a held target refused to a second Workspace, sequential or racing, with nothing stacked, and freed by the unmount; a tmpfs mount point and a symbolic link refused; a target under a hung (unserved) FUSE mount stalls only its own attach while another attach and an unmount proceed |
| [`daemon.rs`](../../../../engine/crates/layerfs-nfs/tests/export/daemon.rs) `explicit_target` | `cargo +1.85.1 test --locked -p layerfs-nfs --test export explicit_target` | macOS, Linux (recording helpers) | The NFS route at an explicit target: refusals before any helper, adoption, and one Workspace holding a target (sequential, another spelling, racing; freed at unmount) |
| [`dispatch.rs`](../../../../engine/crates/layerfs-fuse/tests/request/dispatch.rs) | `cargo +1.85.1 test --locked -p layerfs-fuse --test request dispatch` | any (no kernel) | A parked request resumes on its own thread and drain waits for it; a panic keeps its future and another mount stays usable |
| [`protocol.rs`](../../../../engine/crates/layerfs-nfs/tests/export/protocol.rs) | `cargo +1.85.1 test --locked -p layerfs-nfs --test export protocol` | any (no network) | XDR round trips and bounds, fragment joining and `RECORD_LIMIT`, `AUTH_UNIX` headers, handles stable per mount and stale after it |
| [`write.rs`](../../../../engine/crates/layerfs-nfs/tests/standalone/write.rs) | `cargo +1.85.1 test --locked -p layerfs-nfs --test write` | any (in-process loopback export, no kernel mount) | Every changing NFS procedure; tickets released only after the reply; silly renames and AppleDouble names |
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
