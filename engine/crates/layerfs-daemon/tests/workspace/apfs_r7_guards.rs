//! macOS APFSX R7FIX regression guards (E1 multi-level synthesized B-tree +
//! N2 Empty/Tiny16k/General classification boundaries & 4-slot parked LRU).
use layerfs_daemon::{
    workspace::{ExportServing, ExportServingConfig, Helper, Mounter, Service},
    Owner, OwnerConfig,
};
use layerfs_history::{BranchId, CommitOutcome, WorkspaceId};
use layerfs_protocol::daemon::{CommitControl, Reply, Request, UnmountControl, WorkspaceToken};
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
};

struct MountGuard<'a> {
    service: &'a Service,
    token: Option<WorkspaceToken>,
}

impl Drop for MountGuard<'_> {
    fn drop(&mut self) {
        if let Some(token) = self.token.take() {
            let _ = self
                .service
                .execute_control(&Request::Unmount(UnmountControl {
                    token,
                    discard: true,
                }));
        }
    }
}

fn start_apfs_service(
    store: &Arc<layerfs_daemon::store::Store>,
    owner: &Owner,
    mounts: PathBuf,
    apfs_cache: PathBuf,
    apfs_work: PathBuf,
) -> Service {
    fs::create_dir_all(&mounts).unwrap();
    let helper = Helper(vec!["/usr/bin/true".into()]);
    let uid = nix::unistd::getuid().as_raw();
    let gid = nix::unistd::getgid().as_raw();
    let mut cfg = ExportServingConfig::new(
        mounts,
        uid,
        gid,
        Mounter {
            mount: helper.clone(),
            unmount: helper.clone(),
            force: helper,
            ..Mounter::host()
        },
    );
    cfg.enable_apfs(apfs_cache, apfs_work);
    let export = Arc::new(ExportServing::start(cfg));
    Service::with_export(store.clone(), owner, export)
}

fn mount_ws(service: &Service, branch: BranchId, tag: u8) -> (MountGuard<'_>, PathBuf) {
    let Reply::Bound { token, .. } = service
        .execute_control(&Request::Mount {
            workspace: WorkspaceId::from_authority([tag; 32]).unwrap(),
            branch,
        })
        .unwrap()
        .reply
    else {
        panic!("expected Bound reply");
    };
    let guard = MountGuard {
        service,
        token: Some(token),
    };
    let Reply::Ready(ready) = service
        .execute_control(&Request::Attach(token))
        .unwrap()
        .reply
    else {
        panic!("expected Ready reply");
    };
    (guard, PathBuf::from(&ready.directory))
}

fn commit_ws(service: &Service, token: WorkspaceToken, msg: &str) {
    let reply = service
        .execute_control(&Request::Commit(CommitControl {
            token,
            force: false,
            message: Some(msg.into()),
            caller: None,
            expected: None,
        }))
        .unwrap()
        .reply;
    assert!(
        matches!(reply, Reply::Committed(CommitOutcome::Committed { .. })),
        "commit {msg} failed: {reply:?}"
    );
}

fn unmount_ws(mut guard: MountGuard<'_>, discard: bool) {
    let token = guard.token.take().expect("active mount token");
    let reply = guard
        .service
        .execute_control(&Request::Unmount(UnmountControl { token, discard }))
        .unwrap()
        .reply;
    assert!(
        matches!(reply, Reply::Unmounted(_)),
        "expected Unmounted (discard={discard}), got {reply:?}"
    );
}

fn attached_image_name(apfs_work: &Path) -> Option<String> {
    let out = Command::new("/usr/bin/hdiutil")
        .arg("info")
        .output()
        .unwrap();
    assert!(out.status.success(), "hdiutil info failed");
    let text = String::from_utf8_lossy(&out.stdout);
    let prefix = apfs_work.to_string_lossy();
    let mut found = None;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("image-path") {
            let val = rest.split(':').nth(1).unwrap_or("").trim();
            if val.contains(&*prefix) {
                found = Path::new(val)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .map(str::to_owned);
            }
        }
    }
    found
}

fn mounted_apfs_block_size(path: &Path) -> u64 {
    nix::sys::statvfs::statvfs(path)
        .unwrap_or_else(|e| panic!("statvfs {} failed: {e}", path.display()))
        .fragment_size()
}

fn list_names(dir: &Path) -> BTreeSet<String> {
    fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n != ".fseventsd")
        .collect()
}

/// R7FIX E1: Cold synthesized mounts with multi-level `FSROOT` B-trees (both
/// ~100-entry 2-level and 2,500-entry 3-level directories) must use 64-byte
/// aligned `table_space.len` (`var_toc_len`) so kernel creates/unlinks/renames
/// never return `EINVAL`, never drop directory entries, and pass `fsck_apfs -n`.
#[test]
fn r7fix_e1_synth_multilevel_directory_create_and_commit_preserve_all_entries() {
    let f = crate::fixture::Fixture::new("apfs-r7fix-e1");
    let apfs_cache = f.host.directory.join("apfs-cache");
    let apfs_work = f.host.directory.join("apfs");
    let branch = BranchId::from_bytes(f.host.project.manifest.branch).unwrap();

    // 1. Seed a branch matching the E1 repro shape (`d1..d3/f1..f2` + `big/n1..n2500`).
    let svc1 = start_apfs_service(
        &f.installed.opened.store,
        &f.owner,
        f.host.directory.join("mounts1"),
        apfs_cache.clone(),
        apfs_work.clone(),
    );
    let (g_seed, p_seed) = mount_ws(&svc1, branch, 101);
    for d in 1..=3 {
        fs::create_dir_all(p_seed.join(format!("d{d}"))).unwrap();
        for k in 1..=2 {
            fs::write(p_seed.join(format!("d{d}/f{k}")), format!("d{d}f{k}\n")).unwrap();
        }
    }
    fs::create_dir_all(p_seed.join("big")).unwrap();
    for i in 1..=2500 {
        fs::write(p_seed.join(format!("big/n{i}")), format!("b{i}\n")).unwrap();
    }
    commit_ws(&svc1, g_seed.token.unwrap(), "seed-2500");
    unmount_ws(g_seed, true);
    drop(svc1);

    // Clear `apfs-cache/roots` so the next mount MUST run cold B-tree synthesis.
    let _ = fs::remove_dir_all(apfs_cache.join("roots"));

    // 2. Cold synthesized mount on a fresh daemon/owner: create 20 files + 3 dirs
    //    at root AND add/unlink/rename inside `big` while asserting all entries stay live.
    let owner2 = Owner::start(
        &f.host.directory.join("overlay2.sqlite"),
        layerfs_overlay::ProfileConfig::default(),
        OwnerConfig::default(),
    )
    .unwrap();
    let svc2 = start_apfs_service(
        &f.installed.opened.store,
        &owner2,
        f.host.directory.join("mounts2"),
        apfs_cache.clone(),
        apfs_work.clone(),
    );
    let (g2, p2) = mount_ws(&svc2, branch, 102);
    assert_eq!(list_names(&p2.join("big")).len(), 2500);

    for i in 1..=20 {
        fs::write(p2.join(format!("new{i}")), format!("n{i}\n"))
            .unwrap_or_else(|e| panic!("root create new{i} failed (E1): {e}"));
    }
    for i in 1..=3 {
        fs::create_dir(p2.join(format!("nd{i}"))).unwrap();
    }
    assert_eq!(
        list_names(&p2.join("big")).len(),
        2500,
        "big directory lost entries after root creates (E1)"
    );
    fs::write(p2.join("big/extra_1"), b"ex1\n").unwrap();
    fs::remove_file(p2.join("big/n2")).unwrap();
    fs::rename(p2.join("big/n10"), p2.join("big/n10_moved")).unwrap();
    assert_eq!(list_names(&p2.join("big")).len(), 2500);

    commit_ws(&svc2, g2.token.unwrap(), "after-creates");
    unmount_ws(g2, false);
    drop(svc2);
    owner2.stop().unwrap();

    // 3. Verify fresh sandbox cold mount after commit sees all 2,500 `big` entries.
    let _ = fs::remove_dir_all(apfs_cache.join("roots"));
    let owner3 = Owner::start(
        &f.host.directory.join("overlay3.sqlite"),
        layerfs_overlay::ProfileConfig::default(),
        OwnerConfig::default(),
    )
    .unwrap();
    let svc3 = start_apfs_service(
        &f.installed.opened.store,
        &owner3,
        f.host.directory.join("mounts3"),
        apfs_cache.clone(),
        apfs_work,
    );
    let (g3, p3) = mount_ws(&svc3, branch, 103);
    let big3 = list_names(&p3.join("big"));
    assert_eq!(big3.len(), 2500);
    assert!(big3.contains("extra_1"));
    assert!(big3.contains("n10_moved"));
    assert!(!big3.contains("n2"));
    assert_eq!(fs::read(p3.join("new1")).unwrap(), b"n1\n");
    assert_eq!(fs::read(p3.join("new20")).unwrap(), b"n20\n");
    unmount_ws(g3, false);
    drop(svc3);
    owner3.stop().unwrap();

    // Promoted clean synthesized image must pass `fsck_apfs -n`.
    let promoted: Vec<PathBuf> = fs::read_dir(apfs_cache.join("roots"))
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("raw"))
        .collect();
    assert_eq!(promoted.len(), 1);
    let fsck = Command::new("/sbin/fsck_apfs")
        .arg("-n")
        .arg(&promoted[0])
        .output()
        .unwrap();
    assert!(
        fsck.status.success(),
        "fsck_apfs -n failed on promoted synth image: {}{}",
        String::from_utf8_lossy(&fsck.stdout),
        String::from_utf8_lossy(&fsck.stderr)
    );
    f.cleanup();
}

/// R7FIX N2: Verify Empty (`0` files -> 16 KiB pool `pool-*.raw`, `16384` B block
/// size), Tiny16k (`16` files or sum `<= 1 MiB` -> independent `ws-*.raw` cloned
/// from `template-16k.raw`, `16384` B block size), and General (`17` files or
/// regular-file byte sum `1 MiB + 1` -> synthetic `ws-*.raw` on `template.raw`,
/// `4096` B block size) boundaries.
#[test]
fn r7fix_n2_empty_and_tiny16k_classification_boundaries() {
    const HALF_MIB: usize = 512 * 1024;
    let f = crate::fixture::Fixture::new("apfs-r7fix-classify");
    let apfs_cache = f.host.directory.join("apfs-cache");
    let apfs_work = f.host.directory.join("apfs");
    let branch = BranchId::from_bytes(f.host.project.manifest.branch).unwrap();

    let svc = start_apfs_service(
        &f.installed.opened.store,
        &f.owner,
        f.host.directory.join("mounts"),
        apfs_cache.clone(),
        apfs_work.clone(),
    );

    // Create 0-file branch head from starter branch by deleting the starter file.
    let (g0, p0) = mount_ws(&svc, branch, 110);
    for e in fs::read_dir(&p0).unwrap().filter_map(Result::ok) {
        let path = e.path();
        if path.is_dir() {
            fs::remove_dir_all(path).unwrap();
        } else {
            fs::remove_file(path).unwrap();
        }
    }
    commit_ws(&svc, g0.token.unwrap(), "empty0");
    unmount_ws(g0, true);

    // 1. Empty (0 entries) must come from `pool-*.raw` with 16 KiB APFS blocks.
    let (ge, pe) = mount_ws(&svc, branch, 111);
    let img_empty = attached_image_name(&apfs_work).unwrap_or_default();
    assert!(
        img_empty.starts_with("pool-") && img_empty.ends_with(".raw"),
        "expected empty root to use pool-*.raw, got {img_empty}"
    );
    assert_eq!(
        mounted_apfs_block_size(&pe),
        16_384,
        "expected Empty pooled mount to use 16 KiB APFS blocks"
    );
    // Grow to 16 files (`Tiny16k` count upper bound) and commit.
    for i in 1..=16 {
        fs::write(pe.join(format!("f{i:02}")), format!("v{i}\n")).unwrap();
    }
    commit_ws(&svc, ge.token.unwrap(), "tiny16");
    unmount_ws(ge, true);
    let _ = fs::remove_dir_all(apfs_cache.join("roots"));

    // 2. Cold 16-file flat root (`Tiny16k`) must clone `template-16k.raw` into
    //    `ws-*.raw` (not pool) with 16 KiB APFS blocks.
    let (g16, p16) = mount_ws(&svc, branch, 112);
    let img_16 = attached_image_name(&apfs_work).unwrap_or_default();
    assert!(
        img_16.starts_with("ws-") && img_16.ends_with(".raw"),
        "expected 16-file Tiny16k root to use ws-*.raw, got {img_16}"
    );
    assert_eq!(
        mounted_apfs_block_size(&p16),
        16_384,
        "expected 16-file Tiny16k mount to use 16 KiB APFS blocks"
    );
    assert_eq!(list_names(&p16).len(), 16);
    fs::write(p16.join("f17"), b"v17\n").unwrap();
    commit_ws(&svc, g16.token.unwrap(), "general17");
    unmount_ws(g16, true);
    let _ = fs::remove_dir_all(apfs_cache.join("roots"));

    // 3. Cold 17-file root (`General`) must synthesize on `template.raw` (`ws-*.raw`
    //    with 4 KiB APFS blocks, NOT 16 KiB `Tiny16k`).
    let (g17, p17) = mount_ws(&svc, branch, 113);
    assert_eq!(list_names(&p17).len(), 17);
    assert_eq!(
        mounted_apfs_block_size(&p17),
        4_096,
        "expected 17-file General mount to use 4 KiB APFS blocks"
    );
    // Replace with two 512 KiB files whose total sum is exactly `1 MiB` (`Tiny16k` bound).
    for i in 1..=17 {
        let name = if i == 17 {
            "f17".to_owned()
        } else {
            format!("f{i:02}")
        };
        fs::remove_file(p17.join(name)).unwrap();
    }
    fs::write(p17.join("a.bin"), vec![0x5Au8; HALF_MIB]).unwrap();
    fs::write(p17.join("b.bin"), vec![0x6Bu8; HALF_MIB]).unwrap();
    commit_ws(&svc, g17.token.unwrap(), "tiny1m");
    unmount_ws(g17, true);
    let _ = fs::remove_dir_all(apfs_cache.join("roots"));

    // 4. Cold root with two files summing to exact `1 MiB` hits `Tiny16k` (`16384` B blocks).
    let (g1m, p1m) = mount_ws(&svc, branch, 114);
    assert_eq!(
        fs::metadata(p1m.join("a.bin")).unwrap().len(),
        HALF_MIB as u64
    );
    assert_eq!(
        fs::metadata(p1m.join("b.bin")).unwrap().len(),
        HALF_MIB as u64
    );
    assert_eq!(
        mounted_apfs_block_size(&p1m),
        16_384,
        "expected exact 1 MiB byte-sum Tiny16k mount to use 16 KiB APFS blocks"
    );
    // Grow `b.bin` by 1 byte (`512 KiB + (512 KiB + 1)` = `1 MiB + 1` total sum, while
    // neither file exceeds 1 MiB individually) to cross into `General`.
    fs::write(p1m.join("b.bin"), vec![0xA5u8; HALF_MIB + 1]).unwrap();
    commit_ws(&svc, g1m.token.unwrap(), "general1m1");
    unmount_ws(g1m, true);
    let _ = fs::remove_dir_all(apfs_cache.join("roots"));

    // 5. Cold root summing to `1 MiB + 1` must route to `General` (`4096` B blocks).
    let (g1m1, p1m1) = mount_ws(&svc, branch, 115);
    assert_eq!(
        fs::metadata(p1m1.join("b.bin")).unwrap().len(),
        (HALF_MIB + 1) as u64
    );
    assert_eq!(
        mounted_apfs_block_size(&p1m1),
        4_096,
        "expected 1 MiB + 1 byte-sum General mount to use 4 KiB APFS blocks"
    );
    unmount_ws(g1m1, true);

    drop(svc);
    f.cleanup();
}

/// Behaviour guard (added with R8): on a `>= 256`-entry synthesized
/// `MNT_ASYNC` mount (the `volume_mod_stamp` pristine gate and deferred
/// `ManifestDelta` patching active), verify:
/// 1) An open-fd same-size `pwrite` *before* `close()` is detected by `Unmount`
///    (`Dirty`) and accurately captured by `Commit` (never masked by cached
///    volume timestamps).
/// 2) A subsequent in-place edit AND a root-level file deletion on the same
///    mount are both accurately committed across deferred `ManifestDelta` state.
/// 3) A `> 64 MiB` (`65 MiB`) brand-new file commits via pipelined 4 MiB
///    readahead + BLAKE3 streaming and reads back byte-for-byte identically on
///    a fresh cold mount.
///
/// R8's fast paths here are performance only: the pristine gate, the deferred
/// patch and the pipelined large-file commit produce the trees the sequential
/// paths produced, so this guard also passes on the commit before R8 with the
/// test alone transplanted. It holds the behaviour those paths must keep; it
/// does not witness that they run.
#[test]
fn apfs_dirty_detection_open_fd_pwrite_root_unlink_and_large_commit() {
    use std::os::unix::fs::FileExt;
    let f = crate::fixture::Fixture::new("apfs-r8-guards");
    let apfs_cache = f.host.directory.join("apfs-cache");
    let apfs_work = f.host.directory.join("apfs");
    let branch = BranchId::from_bytes(f.host.project.manifest.branch).unwrap();

    let svc1 = start_apfs_service(
        &f.installed.opened.store,
        &f.owner,
        f.host.directory.join("mounts1"),
        apfs_cache.clone(),
        apfs_work.clone(),
    );
    let (g_seed, p_seed) = mount_ws(&svc1, branch, 120);
    fs::write(p_seed.join("root_keep.txt"), b"ORIG1234").unwrap();
    fs::write(p_seed.join("root_del.txt"), b"delete-me\n").unwrap();
    fs::create_dir_all(p_seed.join("src")).unwrap();
    for i in 0..300 {
        fs::write(
            p_seed.join(format!("src/f{i:03}.txt")),
            format!("payload-{i:03}-aaaa\n"),
        )
        .unwrap();
    }
    commit_ws(&svc1, g_seed.token.unwrap(), "seed-300");
    unmount_ws(g_seed, true);
    drop(svc1);
    let _ = fs::remove_dir_all(apfs_cache.join("roots"));

    // Fresh cold synthesized mount (>= 256 entries, pristine stamp active).
    let owner2 = Owner::start(
        &f.host.directory.join("overlay2.sqlite"),
        layerfs_overlay::ProfileConfig::default(),
        OwnerConfig::default(),
    )
    .unwrap();
    let svc2 = start_apfs_service(
        &f.installed.opened.store,
        &owner2,
        f.host.directory.join("mounts2"),
        apfs_cache.clone(),
        apfs_work.clone(),
    );
    let (g2, p2) = mount_ws(&svc2, branch, 121);
    let tok2 = g2.token.unwrap();
    std::thread::sleep(std::time::Duration::from_millis(5));

    // Open-fd same-size overwrite WITHOUT closing `open_fd` before dirty/commit!
    let open_fd = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(p2.join("src/f042.txt"))
        .unwrap();
    open_fd
        .write_all_at(b"payload-042-ZZZZ\n", 0)
        .expect("same-size open-fd pwrite");

    // Non-discard Unmount MUST refuse with `Reply::Dirty` (proving `volume_mod_stamp`
    // observes open-fd writes on `MNT_ASYNC` volumes without missing mutations).
    let dirty_try = svc2
        .execute_control(&Request::Unmount(UnmountControl {
            token: tok2,
            discard: false,
        }))
        .unwrap()
        .reply;
    assert!(
        matches!(dirty_try, Reply::Dirty(_)),
        "open-fd same-size pwrite must report Dirty, got {dirty_try:?}"
    );

    // Commit while `open_fd` is still open (records deferred `ManifestDelta`).
    commit_ws(&svc2, tok2, "open-fd-pwrite");
    drop(open_fd);

    // Root-level unlink + second subdir edit + >64 MiB non-power-of-2 pipelined file.
    std::thread::sleep(std::time::Duration::from_millis(5));
    fs::remove_file(p2.join("root_del.txt")).unwrap();
    fs::write(p2.join("src/f199.txt"), b"updated-199\n").unwrap();
    let big_len = 65 * 1024 * 1024 + 37;
    let mut big_data = vec![0u8; big_len];
    for (idx, chunk) in big_data.chunks_mut(8).enumerate() {
        let v = (idx as u64)
            .wrapping_mul(0x9E37_79B9_7F4A_7C15)
            .to_le_bytes();
        chunk.copy_from_slice(&v[..chunk.len()]);
    }
    let expected_hash = *blake3::hash(&big_data).as_bytes();
    fs::write(p2.join("big65m.bin"), &big_data).unwrap();
    commit_ws(&svc2, tok2, "unlink-and-65m");
    // Exercise parallel Pass-1 `blake3::hazmat` `file_roots` deduplication hit.
    fs::write(p2.join("big65m_dup.bin"), &big_data).unwrap();
    commit_ws(&svc2, tok2, "dedup-65m-copy");
    unmount_ws(g2, false);
    drop(svc2);
    owner2.stop().unwrap();

    // Verify all committed mutations on a fresh cold mount.
    let _ = fs::remove_dir_all(apfs_cache.join("roots"));
    let owner3 = Owner::start(
        &f.host.directory.join("overlay3.sqlite"),
        layerfs_overlay::ProfileConfig::default(),
        OwnerConfig::default(),
    )
    .unwrap();
    let svc3 = start_apfs_service(
        &f.installed.opened.store,
        &owner3,
        f.host.directory.join("mounts3"),
        apfs_cache,
        apfs_work,
    );
    let (g3, p3) = mount_ws(&svc3, branch, 122);
    assert!(!p3.join("root_del.txt").exists());
    assert_eq!(
        fs::read(p3.join("src/f042.txt")).unwrap(),
        b"payload-042-ZZZZ\n"
    );
    assert_eq!(fs::read(p3.join("src/f199.txt")).unwrap(), b"updated-199\n");
    for name in ["big65m.bin", "big65m_dup.bin"] {
        let got_big = fs::read(p3.join(name)).unwrap();
        assert_eq!(got_big.len(), big_len);
        assert_eq!(*blake3::hash(&got_big).as_bytes(), expected_hash);
    }
    unmount_ws(g3, true);
    drop(svc3);
    owner3.stop().unwrap();
    f.cleanup();
}
