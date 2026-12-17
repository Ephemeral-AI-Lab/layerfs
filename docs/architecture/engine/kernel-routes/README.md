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
Case-Sensitive APFS sparse-raw CoW backend by default on macOS `>= 27` when
`di2_support()` passes, or loopback NFSv3 on macOS `< 27` (`version_below_27`),
when `kern.osproductversion` cannot be read or parsed (`version_unknown`), when
`di2_support()` is unsupported (`di2_unsupported`), or when
`LAYERFS_MACOS_ROUTE=nfs` or `LAYERFS_NFS_*` helper overrides are set); `"fuse"`
for macOS docker, apple-container and lima and for Linux `host` and docker;
`null` (unsupported) for every other row, Windows included
([Control: Machines](../../control/machines/README.md)). A daemon launched for
host mode on Linux takes `fuse-user` instead: FUSE mounted for an ordinary
user through `fusermount3` ([FUSE](fuse.md#the-fuse-user-route-fusermountrs)).

### macOS native APFSX DiskImages2 route (`workspace/apfs/`)

On macOS `host`, the shared route gate
([`macos_route.rs`](../../../../engine/crates/layerfs-os/src/macos_route.rs))
selects between APFSX (`apfs`) and loopback NFSv3 (`nfs`) for the daemon
(`assemble_export`), Sandbox pre-staging
(`prestage_apfs_devices`), `launch_options` forwarding, and `doctor`
(`machine.macos_route`):

- **`LAYERFS_NFS_MOUNT` / `LAYERFS_NFS_UNMOUNT` / `LAYERFS_NFS_FORCE` /
  `LAYERFS_NFS_FLUSH`:** when any non-empty helper override is set, selects
  `nfs` (`nfs_helper_env`; combining it with `LAYERFS_MACOS_ROUTE=apfs` is
  refused as `InvalidInput`).
- **`LAYERFS_MACOS_ROUTE`:** `auto` (default), `apfs`, or `nfs`
  (case-insensitive; any other non-empty value fails with `InvalidInput`;
  `boot.rs::launch_options` forwards `LAYERFS_MACOS_ROUTE` and
  `LAYERFS_NFS_*` to the managed daemon).
  - **`auto`:** chooses `apfs` (`auto_supported`) only when macOS product major
    version (`sysctl` `kern.osproductversion`, cached once per process) is
    `>= 27` and `di2_support()` reports `Supported`; otherwise falls back to
    `nfs` (`version_below_27`, `version_unknown`, or `di2_unsupported`). When
    `auto` falls back to `nfs` because macOS is `< 27` (`version_below_27`)
    or `kern.osproductversion` cannot be read or parsed (`version_unknown`),
    `ExportServingConfig::nfs_direct` is `false` so mounts and unmounts use
    `/sbin/mount_nfs` and `/sbin/umount` subprocesses rather than
    `workspace/nfs/direct.rs`'s in-process XDR call; manual `nfs` or
    `di2_support()` fallback on macOS `>= 27` keeps `direct.rs` enabled.
  - **`apfs`:** forces APFSX (`pinned_apfs`) on any macOS version (for testing
    older systems), failing explicitly when `di2_support()` is unsupported
    (`Unsupported`) or when attach/mount fails without falling back to NFSv3.
  - **`nfs`:** forces loopback NFSv3 (`pinned_nfs`) and skips `apfs-pre/`
    pre-staging.

When APFSX is selected (`serving.rs::assemble_export`), `ExportServing` enables:

- **In-process DiskImages2 attach & `mount(2)`/`MNT_UPDATE` (`image.rs`,
  `pool.rs`, `layerfs-os/process/darwin_di2.rs`, `darwin.rs`):** Virtual disk
  images attach in-process via `DiskImages2.framework` (`DIAttachParams`,
  `autoMount = NO`, `setOnDiskCache:NO` on all targets, plus `setBlockSize:4096`
  and `setCommandSize:4194304` for loopback HTTP targets; zero `hdiutil`
  subprocess) after a cached one-time check (`di2_support` /
  `DI2_REQUIRED_CLASSES`) verifies every required class (`DiskImages2`,
  `DIAttachParams`, `DIDeviceHandle`, Foundation helpers) and selector via
  `class_respondsToSelector` so missing private methods return a structured
  error instead of throwing `NSInvalidArgumentException` (`SIGABRT`), and
  resolve their synthesized `AppleAPFSVolume` BSD node through IOKit
  (`200 µs` initial polling, `~1–3 ms`), backed by macOS `diskimagesiod`
  shared-memory direct I/O instead of `CRawDiskImage` (`diskimages-helper`).
  Each Workspace mounts in-process via `libc::mount("apfs", ...)`
  (`mount_apfs_volume`, zero `/sbin/mount_apfs` subprocess) at the selected mount
  point (default or explicit `--path`) with `MNT_DONTBROWSE | MNT_NOATIME |
  MNT_IGNORE_OWNERSHIP | MNT_ASYNC | MNT_UNION` (omitting `MNT_AUTOMOUNTED`,
  which leaves stale `FileIDTree` entries in `coreservicesd` across
  unmount/eject and aborts on `dev_t` reuse; when the directory is verified
  empty, `MNT_UNION` causes `fseventsd` and Spotlight to skip the volume with
  zero `.fseventsd` pollution) and — on freshly attached `General` volumes
  (`!is_parked && pooled_lease.is_none() && !is_tiny16k`) — returns as soon as
  `mount(2)` succeeds while a cancellable per-export `UnionClearer` thread
  holds the 12 ms `MNT_UNION` observation window off the mount critical path
  and clears `MNT_UNION` via in-process `MNT_UPDATE` (`clear_apfs_union_at`,
  preserving `volume_mod_stamp`, always paused and joined before `unmount(2)` or
  error unwind, resumed if `unmount(2)` leaves the mount live via `Busy` or
  non-detached `Failed`, and completed synchronously on thread-spawn failure)
  so cold directory tree lookups run at full
  non-union APFS speed; pooled empty slices, `Tiny16k` volumes, and warm parked
  volumes keep `MNT_UNION` for fast `unmount(2)` teardown.
- **16 KiB / 64 GiB sparse-raw templates, pre-staged Sandbox devices, warm
  parked clean volumes & synthetic APFSX (`synth_blank.rs`, `pool.rs`,
  `synth.rs`, `synth_walk.rs`, `synth_btree.rs`, `synth_template.rs`,
  `lazy_http.rs`, `oracle.rs`, `ejector.rs`, `service.rs`):**
  - **Pure-Rust blank APFSX templates (`synth_blank.rs`, `image.rs`):** Blank
    Case-Sensitive APFS (`APFSX`) sparse raw templates (`template-16k.raw`:
    64 GiB / 16 KiB blocks, atomically upgrading older 16 GiB files on disk;
    `template.raw`: 64 GiB / 4 KiB blocks) are synthesized directly in Rust
    with fresh random UUIDs and valid Fletcher-64 checksums in `< 1 ms` and
    published atomically via `rename(2)`, with zero `DiskImages2` attach, zero
    `/sbin/newfs_apfs` subprocesses, and zero `diskarbitrationd` ejects.
  - **Pre-staged Sandbox block devices (`layerfs-sandbox` `process/instance/create.rs`,
    `pool.rs`, `image.rs`, `service.rs`):** When `<machine>/apfs-cache/template-16k.raw`
    already exists with virtual capacity `>= 64 GiB` (legacy `< 64 GiB`
    templates are skipped so they cannot bypass the daemon's 64 GiB upgrade)
    and the shared macOS route gate selects `apfs`, `Local::create_environment` pre-stages
    one unified 16 KiB device `<sandbox>/apfs-pre/pool-1.raw` (`pre-16k.meta`,
    attached via `di2_attach(..., true)`) so `DiskImages2` claims
    `DiskArbitration` ownership up front while keeping pre-staged attachments
    `<= 2`. When `<machine>/apfs-cache/roots/` holds a `.raw` root
    image, the same parallel step also clones and attaches the most recently
    used one (newest `<root>.manifest` mtime, which every mount of it refreshes)
    as `<sandbox>/apfs-pre/root.raw` (`pre-root.meta`: whole disk, volume,
    content-key hex), so the Sandbox's first mount of that cached root skips the
    clone-and-attach. The volume is attached, never mounted, at create: a
    mount and unmount there (`first_mount`, removed 2026-12-14) took about
    35 ms of every create that pre-stages a root, claimed or not, while saving
    only about 2–4 ms inside the claiming `mount(2)` itself (the larger bimodal
    spread in uninstrumented mounts came from cold-daemon startup CPU
    scheduling rather than `mount(2)`). The daemon mounts the claimed device
    with `MNT_UNION` and clears `MNT_UNION` asynchronously after the 12 ms
    `fseventsd` window via `UnionClearer`. Initial
    Workspace mounts atomically claim the matching slot (`take_prestaged_16k`
    for `Empty` and `Tiny16k`, rejecting and
    ejecting any pre-staged 16 KiB image smaller than `64 GiB`;
    `take_prestaged_root` for that cached root only); when a mount does not
    claim `pre-root.meta` (cached miss, cold/General miss, `Empty`/`Tiny16k`,
    or `ColdNfs`), `try_attach_apfs` / `attach_apfs` promptly ejects and
    unlinks `pre-root.meta` / `root.raw` (`discard_prestaged_root`, overlapped
    in `attach_apfs`'s attach scope), and any remaining unclaimed slots are
    ejected on `ApfsPool::drop`, `SIGTERM` (`shutdown(true)`), and
    `layerfs-sandbox` `macos/mounts.rs::detach`.
  - **Content-keyed warm cache, parked clean volumes & `Arc<Manifest>` LRU
    (`pool.rs`, `image.rs`):** Cached root images, parked volumes, pre-staged
    roots, and `Arc<Manifest>` entries (16-entry LRU) are keyed by
    `content_cache_key(base)` (`BLAKE3("layerfs-apfs-content-v1\0" ||
    inode_table || root_serial)`), so branches forked to identical content share
    one cached image. When a local non-lazy Workspace is cleanly
    unmounted, the daemon unmounts the APFS volume (`unmount(2)`) while keeping
    the block device attached in a bounded 4-volume LRU (`ParkedVolume`, also
    promoting into `apfs-cache/roots/` via `clonefile(2)` when needed) so
    same-daemon remounts skip `DIAttachParams`. All reuse, parking, pooling,
    promotion, and untouched `dirty_report` / `diff_summary` / `prepare_commit`
    fast paths share one O(1) volume-pristine gate (`is_pristine_clean`):
    `volume_mod_stamp` (`ATTR_VOL_INFO | ATTR_CMN_MODTIME`, `~15 µs`, coherent
    in-kernel on `MNT_ASYNC` volumes) must equal the mount-time stamp with zero
    prior committed or installed live mutations. `Service::close_bound()` and
    `ApfsPool::drop` eject every pooled, parked, and unclaimed pre-staged disk
    and drain `DiskEjector`; the `SIGTERM` self-pipe handler
    (`register_term_cleanup`) ejects only idle unmounted parked/pre-staged
    volumes and containers (`active == 0`) and drains `DiskEjector`, leaving
    live mounted pooled containers for launcher cleanup consistently with
    non-pooled mounts.
  - **Empty and tiny flat roots (`0..=16` root entries, total regular-file
    size `<= 1 MiB`, no subdirectories):** Empty roots (`0` entries) are served
    from a 64 GiB / 16 KiB-block sparse-raw container pool (`template-16k.raw`,
    adopting `pre-16k.meta` when available, adding fresh APFS slices via
    `newfs_apfs -A -e` in `acquire_empty` when no ready slice is available, and
    rotating off-path after 12 retired slices or `> 64 MiB` physical usage).
    Tiny flat non-empty roots (`1..=16` entries whose regular-file lengths sum
    to `<= 1 MiB`, no subdirectories) check the warm parked volume and
    `apfs-cache` caches first, and on cold mount adopt `pre-16k.meta` or clone
    `template-16k.raw` into an independent `ws-<ns>.raw` (never pooled).
  - **Cached warm roots** adopt the Sandbox's pre-staged `root.raw` when its
    content key matches (and eject it via `discard_prestaged_root` otherwise),
    else clone `<machine>/apfs-cache/roots/<key>.raw` in O(1) via
    `clonefile(2)` (LRU 16 roots).
  - **Cold-NFS threshold and post-commit background priming (`prime.rs`,
    `route/dispatch.rs`, `service.rs`):** production startup enables it
    (`ApfsCache::enable_cold_nfs`; daemons built directly from
    `ExportServingConfig`, as the daemon tests are, keep the APFSX attach).
    Unseen small and medium roots (`<= 4096` inodes from `inode_table`'s
    `subtree_count()` and `<= 32 MiB` recorded `base_logical`) mount directly on
    APFSX on first mount instead of taking cold NFSv3; if direct synthesis finds
    an APFS-incompatible root (`SynthUnsupported::ApfsIncompatible`), it records
    the content key in the bounded per-daemon `failed` set (`MAX_FAILED_ROOTS = 64`)
    before any disk attach or kernel mount and routes that mount (and later
    remounts of the same key) directly to NFSv3 without re-walking. Larger
    unseen `General` roots (`> 4096` inodes or `> 32 MiB`, or when either bound
    is unavailable) with no parked volume, no cached image, no in-memory primed
    lazy backing, no `wal-roots/` marker (recorded on APFS Commit / install
    whenever the `Manifest` holds a SQLite/WAL regular file at root or in any
    subdirectory; tracked in `wal_roots.rs` as a 256-entry LRU in memory and
    `wal-roots/` on disk that pins currently mounted APFS Workspace content keys
    against eviction, evicts only dropped entries per overflow Commit via
    directory-stamp sync without scanning `wal-roots/` on every Commit, and
    verifies marker existence on disk in `has_wal_root`), and no detected
    SQLite/WAL regular files (scanned across every continuation page of the
    top-level root directory in `classify_flat_root`, verifying
    `InodeKind::RegularFile` for `-wal`, `-shm`, `.db`, `.sqlite`, `.sqlite3`,
    and walking subdirectories only when the inode table's `subtree_count() <= 4096`
    so large unseen repositories avoid full-tree scans on mount) take the
    loopback NFSv3 export path of `export_admitted` (reusing the root serial
    already read), which reads nothing ahead, instead of synthesis plus a
    `DiskImages2` attach and probe. Once that mount is ready — and also after
    any settled `CommitOutcome::Committed` in `Service::commit_with`
    (`ApfsCache::prime_after_commit`, keeping the dirty live volume unpromoted
    so host-only xattrs/ACLs never enter `apfs-cache/roots/`) — a single-lane
    low-QoS debounced background worker (`PRIME_READERS = 2`,
    `PRIME_QUIET_WINDOW = 150 ms` on every post-commit enqueue and on first mount
    sight in a daemon, `0 ms` if the same content key is mounted again in the
    same daemon) synthesizes `General` roots cleanly from the committed Store
    once the quiet window elapses without a superseding mount or commit
    (`Empty` and `Tiny16k` roots skip priming so they keep their fast 16 KiB
    routes): roots up to `LOCAL_SYNTH_MAX_BYTES` (`160 MiB`) are written to
    `apfs/prime-<key>.raw` and promoted into `apfs-cache/roots/`, while larger
    roots (`> 160 MiB`) are stored in a 1-entry in-memory `PrimedLazy` cache
    (`Arc<LazyImageBacking>`, `Arc<Manifest>`, `Option<Arc<LazyDirOracleSpec>>`)
    on `ApfsCache` so a sustained or subsequent mount in the same daemon
    attaches APFSX Lazy HTTP with zero upfront synthesis. Short one-shot
    `Exec`/`Commit` calls and tight commit bursts supersede pending unstarted
    jobs and pay zero wasted background contention.
    Priming reads through the Store's control reader
    (`BoundWorkspace::control_operation`) and attaches no device when
    `synthesize_root` succeeds; `base_logical` is carried on the queued job so
    priming keeps its size-tier decisions even if the committing Workspace
    unmounts before the quiet window elapses. Synthesis uses 64 GiB
    `template.raw` directly and separates capacity overflow
    (`SynthOutcome::NeedsLargerTemplate` above 64 GiB) from feature limits
    (`SynthOutcome::Unsupported`) without a second template retry: small
    materializable roots (`<= 160 MiB`, such as
    negative mtimes) fall back in the background worker to POSIX
    `materialize_root` onto a temporary cloned template and promote the
    resulting clean image into `apfs-cache/roots/` (if non-forced detach hits
    `Busy`/fails, `Primer` retains ownership of the mount, disk device, and
    temporary image and reaps them non-forced on later prime/drain/drop,
    `close_bound`, or `SIGTERM`), while APFS-incompatible or
    oversized un-synthesizable roots are recorded in the bounded per-daemon
    `failed` set (`MAX_FAILED_ROOTS = 64`) so subsequent remounts do not
    re-walk them. A priming that fails, or that a forced stop's `SIGKILL` cuts
    short, leaves no cache entry; a normal close (`close_bound`, before closing
    Workspaces) and the `SIGTERM` hook cancel any unstarted debounced prime
    immediately and wait at most 3 s (`EXIT_WAIT`) for an already-running
    priming.
  - **Cold non-empty roots** ensure 64 GiB `template.raw` exists on disk and
    build a matching blank `ApfsTemplate` layout in RAM (`ApfsTemplate::from_capacity`,
    advancing the checkpoint `16` xids ahead of `XID_INIT` so kernel APFS skips
    walking the entire tree as recently changed state on mount), open a reusable
    pool of up to 8 read-only SQLite `AuxStoreReader` connections (`open_aux_pool`),
    walk the base tree with parallel BFS frontier waves (`synth_walk.rs`) and
    batched `file_lengths`, and synthesize valid Fletcher-64-sealed multi-level
    `FSROOT`, `Volume OMAP`, and `EXTENTREF` B-trees using a flat byte arena
    (`KvArena` + inline `sort_key` in `synth_btree.rs`, `st_ino = 16 + serial`,
    `change_time = min(mtime, now - 2s)`), allocating file data extents in BFS
    lexicographic order for Git repositories (top-level `.git/`) and DFS APFS
    `readdir` hash order (`order_files_for_apfs_readdir`) for plain directory
    trees so kernel read-ahead streams sequentially over HTTP. Trees `<= 160 MiB`
    (`LOCAL_SYNTH_MAX_BYTES`) write a fresh sparse `ws-<ns>.raw` directly with
    metadata blocks and multi-reader data extents (direct `whole_file_bytes` slice
    copy or `RangeCursor`), and overlap in-process `di2_attach` with
    `prepare_serials` + `kernel_mount`, promoting into
    `<machine>/apfs-cache/roots/` on clean unmount. Trees `> 160 MiB` (e.g.
    100k-file repos or 1 GiB+ files) serve synthesized metadata blocks and file
    extents with **zero eager materialization** over a loopback HTTP/1.1 Keep-Alive
    Range server (`lazy_http.rs`) backed by a unified 128 MiB single-flight
    `WindowCache` (`8 MiB` windows, fast whole-file reads for small files) paired
    with a local DiskImages2 CoW `.shadow` file (never promoted as a standalone
    base image).
  - Filename hashing (`apfs_utf8_name_hash` in `synth_btree.rs`) takes an
    ASCII fast path and applies standard Unicode NFD (`unicode-normalization`)
    over UTF-32LE codepoints for all valid APFSX UTF-8 names (`<= 255` bytes,
    excluding NUL, `/`, and Unicode noncharacters), preserving the stored
    UTF-8 bytes on disk and rejecting directories with canonically equivalent
    sibling names (`has_canonical_drec_collision`). Entries outside the
    synthetic subset (such as negative mtimes, hardlinked symlinks, oversized
    symlink targets, or metadata capacity limits) return
    `SynthOutcome::Unsupported` without retrying the 64 GiB template and fall
    back cleanly to batched POSIX extraction (`materialize.rs`).
- **Parallel `openat(2)` / `getattrlistbulk(2)` diff, Lazy Block-Access Oracle
  & direct Commit (`oracle.rs`, `scan.rs`, `plan.rs`, `commit.rs`,
  `inspect.rs`, `reconcile.rs`, `serving.rs`, `service.rs`):**
  Untouched volumes short-circuit `status`, `dirty`, and `commit` in `~15 µs`
  via `is_pristine_clean` (`volume_mod_stamp`). Modified lazy HTTP mounts pass
  a sound `LazyScanOracle` (`oracle.rs`) bound to `LazyHttpServer`'s lock-free
  `AtomicU64` `LazyBlockTracker`: each scan snapshots the bitset before opening
  the root directory (`LazyOracleSnapshot`) and uses an oracle-first
  `read_dir` (`d_type`) root pass so untouched top-level directories are pruned
  before any `stat`/`getattrlistbulk` INODE fetch (keeping them unread across
  subsequent commits as well), and any directory whose `FSROOT` leaf blocks
  covering itself and all reachable descendants/hardlinks were never served
  over HTTP is proven untouched and skipped with zero syscalls and zero HTTP
  block faults (and on `HasRemovals` copied directly from `Manifest::entries` in RAM).
  A merged install (`apply_installed`, `reconcile.rs`) patches only the paths
  `root_changes` reports between the shown and installed roots (directories
  kept in place, files rewritten in place or hard-linked by serial, restricted
  directories opened `| 0o700` and restored deepest-first), so every other
  inode, open descriptor and the oracle survive. What each path holds on disk
  is the `Manifest`'s inode there with its shown value, never `root_changes`'
  left side, which names one representative path per changed inode. Only the
  full-reset fallback, taken before any change when the `Manifest` does not
  describe the shown root at a changed path, clears the tree and permanently
  disables the oracle. A failed patch is reported and marks
  the mount out of sync: later Commits are refused until it is mounted again.
  Remaining directories are
  walked via parallel work-stealing `openat(2)` + `getattrlistbulk(2)`
  (`scan_diff_with_oracle` / `scan_live_with_oracle`, keeping `root_fd` open
  for top-level `openat`, running single-threaded for tiny trees `< 256` entries,
  capping at 4 threads `< 20_000` entries and 8 threads above while temporarily
  elevating restricted directories `orig | 0o500` before restoring modes and
  `mtime`s deepest-first). When zero manifest entries were
  removed, `scan_diff` allocates nothing for unchanged entries and
  `ManifestDelta` records deferred delta updates on `ApfsState` (`pending_deltas`,
  flushed into `Arc<Manifest>` on the next dirty/commit scan so single commits
  avoid cloning cached manifests). Both scans drop the volume's own
  `fseventsd` bookkeeping (a `/.fseventsd` **directory** whose entries are all
  its own **regular files** — `fseventsd-uuid`, `fseventsd-journal`, and
  16-hex-digit log segments) and empty macOS volume-management `/.Trashes`
  bookkeeping (an empty `/.Trashes` directory or numeric `/.Trashes/<uid>`
  subdirectories absent from the base manifest). Kind and content decide: a
  regular file or symbolic link named `/.fseventsd` or `/.Trashes`, a
  `/.fseventsd` holding anything else (such as `/.fseventsd/no_log`), or any
  user file/symlink/non-UID entry under `/.Trashes/` stays a change like any
  other entry. `commit.rs` enables `F_RDAHEAD` and runs two-pass large-file
  construction: Pass-1 (`hash_file_pass1`, for files `> 2 MiB`) hashes 2 MiB
  chunks in parallel via `read_at` across up to 6 `std::thread::scope` workers
  using `blake3::hazmat` (`set_input_offset`, `finalize_non_root`, binary-tree
  `merge_subtrees_*`) for Guard-F1 `file_roots` deduplication (falling back to
  sequential `hash_file_inline` only when concurrent length change or short
  read occurs; smaller files run `hash_file_inline`), followed on miss by Pass-2
  overlapped streaming construction (`construct_stream_overlapped` for files
  `>= 2 MiB`, overlapping a scoped reader/BLAKE3-hashing thread over a `3 × 2 MiB`
  ring channel with `construct_stream`, or inline `BufReader` + `HashingReader`
  below 2 MiB) so concurrent overwrites never pair a stale Pass-1 digest with
  new chunks. On macOS, `layerfs-content` predecessor-free streaming
  construction (`build_streaming_with_predecessor` in
  [`build.rs`](../../../../core/crates/layerfs-content/src/file/mapping/build.rs))
  also parallelizes chunk encoding/hashing across 64-chunk waves (`>= 8` chunks,
  up to 6 `std::thread::scope` threads) while preserving sequential order and
  object IDs. `commit.rs` runs `update_filesystem` with `LazyFileBacking`,
  keeping updates that stay within the 4,096-row pending map in memory with zero
  scratch directory I/O and lazily creating/cleaning `ord-*` run storage when
  changes or zero-count subtree releases spill. Commit runs directly through
  `BoundWorkspace::commit_direct` without staging payloads through
  `overlay.sqlite`.
- **Teardown, asynchronous confirmed `DiskEjector` & crash cleanup (`ejector.rs`):**
  Normal unmount calls `unmount(2)` directly
  (reversibly returning `Busy` on `EBUSY` while keeping any `LazyHttpServer`
  alive), and either returns a pooled slice / parks a verified-clean volume or
  synchronously removes the mount point and enqueues the unmounted device (plus
  any `LazyHttpServer` and `.raw`/`.shadow` file) to the daemon's `DiskEjector`
  worker (`ejector.rs`), which runs confirmed `eject_disk` (waiting for
  `diskarbitrationd` confirmation so zero dangling volumes occur), then stops
  `LazyHttpServer`, then unlinks the image file; retired pool containers and
  evicted parked volumes also eject through `DiskEjector`. `DiskEjector::drain()`
  runs before every new `di2_attach` (bounding concurrent attached images), on
  `Service::close_bound()`, on `SIGTERM` cleanup, and on `ApfsCache::drop`.
  Forced unmount uses `MNT_FORCE` and a synchronous forced eject (never parking
  or promoting). Every eject, in the daemon and in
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
  (`.raw`, `.shadow`) are unlinked by `DiskEjector` after `rmdir(mount_point)` completes
  synchronously.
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
| Inode number | Root is inode 1; any other serial is serial + 1 | `fileid`: the same number, so a git index written through one route matches the other | [`inode.rs`](../../../../engine/crates/layerfs-vfs/src/operations/kernel/inode.rs) |
| Hard links | Aliases share one serial, so one kernel inode | Aliases share one serial, so one `fileid` | [`link.rs`](../../../../engine/crates/layerfs-vfs/src/requests/link.rs), [`attributes.rs`](../../../../engine/crates/layerfs-nfs/src/protocol/attributes.rs) |
| Ticket release | After the one reply attempt (fuser reports no send result) | After `write_record` returns | [`coherence.rs`](../../../../engine/crates/layerfs-fuse/src/request/coherence.rs), [`server.rs`](../../../../engine/crates/layerfs-nfs/src/server.rs) |
| After a Commit installs a root other than the one shown | `inval_inode` / `inval_entry` per stale serial or name before the answer | Mode-preserving SETATTR refresh through the client, after the answer and best effort (at most 4,096 inodes) | [`invalidate.rs`](../../../../engine/crates/layerfs-daemon/src/workspace/fuse/invalidate.rs); [FUSE](fuse.md), [NFS](nfs.md) |
| Durability of a reply | `FLUSH`/`FSYNC`/`FSYNCDIR` answer `ENOSYS` once; the kernel then reports success and stops sending them | WRITE answers `FILE_SYNC`, meaning published; the daemon flushes the client before each Commit: the flush helper when set, else the export volume's own flush (`sync_volume_np(<dir>, SYNC_VOLUME_WAIT)` on macOS, `sync(2)` elsewhere); a failed flush refuses the Commit as `Failed` at `commit:flush` | [`flush.rs`](../../../../engine/crates/layerfs-vfs/src/requests/flush.rs), [`mutation.rs`](../../../../engine/crates/layerfs-nfs/src/procedures/mutation.rs) |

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
| Application WAL SQLite database in an NFS Workspace (macOS) | Supported natively on the macOS APFSX route; on the loopback NFS route (`LAYERFS_MACOS_ROUTE=nfs` or automatic fallback on macOS `< 27`, `version_unknown`, or unsupported `DiskImages2`), first query fails `SQLITE_CANTOPEN` (14) — convert to `journal_mode=DELETE` before import | [NFS](nfs.md) |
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
| [`fuse_user.rs`](../../../../engine/crates/layerfs-daemon/tests/standalone/fuse_user.rs) | `cargo +1.85.1 test --locked -p layerfs-daemon --test fuse_user -- --test-threads=1` | Linux, `/dev/fuse`, `fusermount3` (package `fuse3`); run as an ordinary user, or as root (the daemon and commands then run as `nobody`) | The real daemon on `fuse-user`: an explicit target adopted, served without `allow_other` (root is refused), committed and kept; an `allow_other` attach mounted with it (its mount row carries `allow_other`; run as root, root reads a file under the mode bits) when `/etc/fuse.conf` holds `user_allow_other`, else refused at `attach:allow-other` with its bind released and nothing mounted; the home's folder with writeback; a full target refused before any mount; forced unmount when the abort control is bound; another command identity refuses startup; a fake `fusermount3` first on the daemon's `PATH` that stalls is killed at `HELPER_WAIT` and the attach refused with nothing mounted; one that mounts but keeps the device has its mount found in the table and detached once |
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
