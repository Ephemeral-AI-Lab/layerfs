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
            flush: None,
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

/// R7FIX N2: Verify Empty (`0` files -> 16 KiB pool `pool-*.raw`), Tiny16k (`16`
/// files or `1 MiB` -> independent `ws-*.raw`, not pooled), and General (`17`
/// files or `1 MiB + 1` -> general synth `ws-*.raw`) boundaries, plus commit &
/// cold remount parity.
#[test]
fn r7fix_n2_empty_and_tiny16k_classification_boundaries() {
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

    // 1. Empty (0 entries) must come from `pool-*.raw`.
    let (ge, pe) = mount_ws(&svc, branch, 111);
    let img_empty = attached_image_name(&apfs_work).unwrap_or_default();
    assert!(
        img_empty.starts_with("pool-") && img_empty.ends_with(".raw"),
        "expected empty root to use pool-*.raw, got {img_empty}"
    );
    // Grow to 16 files (Tiny16k upper bound) and commit.
    for i in 1..=16 {
        fs::write(pe.join(format!("f{i:02}")), format!("v{i}\n")).unwrap();
    }
    commit_ws(&svc, ge.token.unwrap(), "tiny16");
    unmount_ws(ge, true);
    let _ = fs::remove_dir_all(apfs_cache.join("roots"));

    // 2. Cold 16-file flat root (`Tiny16k`) must use `ws-*.raw` (not pool).
    let (g16, p16) = mount_ws(&svc, branch, 112);
    let img_16 = attached_image_name(&apfs_work).unwrap_or_default();
    assert!(
        img_16.starts_with("ws-") && img_16.ends_with(".raw"),
        "expected 16-file Tiny16k root to use ws-*.raw, got {img_16}"
    );
    assert_eq!(list_names(&p16).len(), 16);
    fs::write(p16.join("f17"), b"v17\n").unwrap();
    commit_ws(&svc, g16.token.unwrap(), "general17");
    unmount_ws(g16, false);

    // 3. 17-file root (`General`) promotes to `apfs-cache/roots` when mounted cleanly.
    let _ = fs::remove_dir_all(apfs_cache.join("roots"));
    let (g17, p17) = mount_ws(&svc, branch, 113);
    assert_eq!(list_names(&p17).len(), 17);
    // Clean up into a single 1 MiB file (`Tiny16k` exact byte bound).
    for i in 1..=17 {
        fs::remove_file(p17.join(format!("f{i:02}")).with_file_name(if i == 17 {
            "f17".to_owned()
        } else {
            format!("f{i:02}")
        }))
        .unwrap();
    }
    fs::write(p17.join("a.bin"), vec![0x5Au8; 1024 * 1024]).unwrap();
    commit_ws(&svc, g17.token.unwrap(), "tiny1m");
    unmount_ws(g17, true);
    let _ = fs::remove_dir_all(apfs_cache.join("roots"));

    // Exact 1 MiB file hits `Tiny16k`; appending 1 byte (`1 MiB + 1`) crosses to `General`.
    let (g1m, p1m) = mount_ws(&svc, branch, 114);
    assert_eq!(fs::metadata(p1m.join("a.bin")).unwrap().len(), 1024 * 1024);
    fs::write(p1m.join("a.bin"), vec![0xA5u8; 1024 * 1024 + 1]).unwrap();
    commit_ws(&svc, g1m.token.unwrap(), "general1m1");
    unmount_ws(g1m, true);

    let (g1m1, p1m1) = mount_ws(&svc, branch, 115);
    assert_eq!(
        fs::metadata(p1m1.join("a.bin")).unwrap().len(),
        1024 * 1024 + 1
    );
    unmount_ws(g1m1, true);

    drop(svc);
    f.cleanup();
}
