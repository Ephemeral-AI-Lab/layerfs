//! macOS APFSX post-commit background priming and cold-NFS threshold guards (MACOPT-03).
use layerfs_daemon::{
    application::internals::apfs::enable_cold_nfs,
    store::CommitOptions,
    workspace::{ExportServing, ExportServingConfig, Helper, Mounter, Service},
    Owner, OwnerConfig,
};
use layerfs_history::{BranchId, CommitOutcome, WorkspaceId};
use layerfs_protocol::daemon::{CommitControl, Reply, Request, UnmountControl, WorkspaceToken};
use layerfs_store_service::{filesystem::change::mutation::Mutation, store::BindRequest};
use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    time::{Duration, Instant},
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

fn start_host_apfs_service(
    store: &Arc<layerfs_daemon::store::Store>,
    owner: &Owner,
    mounts: PathBuf,
    apfs_cache: PathBuf,
    apfs_work: PathBuf,
) -> Service {
    fs::create_dir_all(&mounts).unwrap();
    let uid = nix::unistd::getuid().as_raw();
    let gid = nix::unistd::getgid().as_raw();
    let mut cfg = ExportServingConfig::new(mounts, uid, gid, Mounter::host());
    cfg.enable_apfs(apfs_cache, apfs_work);
    enable_cold_nfs(&mut cfg);
    Service::with_export(store.clone(), owner, Arc::new(ExportServing::start(cfg)))
}

fn start_helper_apfs_service(
    store: &Arc<layerfs_daemon::store::Store>,
    owner: &Owner,
    mounts: PathBuf,
    apfs_cache: PathBuf,
    apfs_work: PathBuf,
    nfs_mount_ok: bool,
) -> Service {
    fs::create_dir_all(&mounts).unwrap();
    let mount_helper = if nfs_mount_ok {
        Helper(vec!["/usr/bin/true".into()])
    } else {
        Helper(vec!["/usr/bin/false".into()])
    };
    let noop = Helper(vec!["/usr/bin/true".into()]);
    let uid = nix::unistd::getuid().as_raw();
    let gid = nix::unistd::getgid().as_raw();
    let mut cfg = ExportServingConfig::new(
        mounts,
        uid,
        gid,
        Mounter {
            mount: mount_helper,
            unmount: noop.clone(),
            force: noop,
            ..Mounter::host()
        },
    );
    cfg.enable_apfs(apfs_cache, apfs_work);
    enable_cold_nfs(&mut cfg);
    Service::with_export(store.clone(), owner, Arc::new(ExportServing::start(cfg)))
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
    let token = guard.token.expect("active mount token");
    let reply = guard
        .service
        .execute_control(&Request::Unmount(UnmountControl { token, discard }))
        .unwrap()
        .reply;
    assert!(
        matches!(reply, Reply::Unmounted(_)),
        "expected Unmounted (discard={discard}), got {reply:?}"
    );
    guard.token = None;
}

fn commit_store_files(
    store: &Arc<layerfs_daemon::store::Store>,
    owner: &Owner,
    branch: BranchId,
    tag: u8,
    files: &[(&str, &[u8])],
) {
    let bound = store
        .bind(
            owner.client(),
            BindRequest {
                branch,
                workspace: WorkspaceId::from_authority([tag; 32]).unwrap(),
            },
        )
        .unwrap()
        .workspace;
    let mut m = Mutation::new(&bound).unwrap();
    for &(path, bytes) in files {
        m.write(path, bytes, None).unwrap();
    }
    m.finish().unwrap();
    let outcome = bound
        .commit_captured(&CommitOptions {
            message: Some("seed-direct".to_owned()),
            ..Default::default()
        })
        .unwrap();
    assert!(
        matches!(outcome.history, Some(CommitOutcome::Committed { .. })),
        "direct store commit failed: {:?}",
        outcome.history
    );
    bound.close().unwrap();
}

fn mount_fstype(dir: &Path) -> String {
    let real = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let out = Command::new("/sbin/mount").output().unwrap();
    let needle = format!(" on {} (", real.display());
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find(|line| line.contains(&needle))
        .unwrap_or_default()
        .to_owned()
}

fn attached_images_under(root: &Path) -> Vec<String> {
    let out = Command::new("/usr/bin/hdiutil")
        .arg("info")
        .output()
        .unwrap();
    let needle = root.to_string_lossy();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|line| line.starts_with("image-path") && line.contains(needle.as_ref()))
        .map(str::to_owned)
        .collect()
}

fn cached_raw_files(roots_dir: &Path) -> Vec<PathBuf> {
    fs::read_dir(roots_dir)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.extension().and_then(|s| s.to_str()) == Some("raw")
                && p.with_extension("manifest").is_file()
        })
        .collect()
}

fn wait_for_new_cached_raw(
    roots_dir: &Path,
    exclude: &HashSet<PathBuf>,
    limit: Duration,
) -> Option<PathBuf> {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        for raw in cached_raw_files(roots_dir) {
            if !exclude.contains(&raw) {
                return Some(raw);
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    None
}

fn run_ok(cmd: &str, args: &[&str]) {
    let out = Command::new(cmd).args(args).output().unwrap();
    assert!(
        out.status.success(),
        "{cmd} {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn run_fsck(img: &Path) {
    let out = Command::new("/sbin/fsck_apfs")
        .arg("-n")
        .arg(img)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "fsck_apfs -n failed on {}: {}{}",
        img.display(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn xattr_list(path: &Path) -> String {
    let out = Command::new("/usr/bin/xattr")
        .arg("-l")
        .arg(path)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "xattr -l {} failed: {}",
        path.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn has_hidden_flag(path: &Path) -> bool {
    let out = Command::new("/bin/ls")
        .arg("-ldO")
        .arg(path)
        .output()
        .unwrap();
    assert!(out.status.success(), "ls -ldO failed");
    String::from_utf8_lossy(&out.stdout).contains("hidden")
}

fn check_sqlite_wal(db_path: &Path, val: i32) {
    let query = format!(
        "PRAGMA journal_mode=WAL; CREATE TABLE t(v); INSERT INTO t VALUES ({val}); SELECT v FROM t;"
    );
    let out = Command::new("/usr/bin/sqlite3")
        .arg("-bail")
        .arg(db_path)
        .arg(&query)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "sqlite3 WAL failed at {}: stdout={:?} stderr={:?}",
        db_path.display(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("wal\n{val}\n"),
        "expected WAL journal mode at {}",
        db_path.display()
    );
}

#[test]
fn macopt03_small_repo_first_mount_and_post_commit_remount_stay_apfs_with_wal() {
    let f = crate::fixture::Fixture::new("apfs-macopt03-small");
    let apfs_cache = f.host.directory.join("apfs-cache");
    let branch = BranchId::from_bytes(f.host.project.manifest.branch).unwrap();

    // Seed a small multi-directory DB-free repo (100 files across 10 subdirs).
    let mut owned: Vec<(String, Vec<u8>)> = Vec::with_capacity(101);
    owned.push(("/README.md".to_owned(), b"small repo\n".to_vec()));
    for d in 0..10u32 {
        for k in 0..10u32 {
            owned.push((
                format!("/d{d:02}/f{k:02}.txt"),
                format!("seed-{d:02}-{k:02}\n").into_bytes(),
            ));
        }
    }
    let refs: Vec<(&str, &[u8])> = owned
        .iter()
        .map(|(p, b)| (p.as_str(), b.as_slice()))
        .collect();
    commit_store_files(&f.installed.opened.store, &f.owner, branch, 51, &refs);

    let svc1 = start_host_apfs_service(
        &f.installed.opened.store,
        &f.owner,
        f.host.directory.join("mounts1"),
        apfs_cache.clone(),
        f.host.directory.join("apfs1"),
    );

    // 1. Cold first mount of a small multi-directory DB-free repo must land on APFSX.
    let (g1, p1) = mount_ws(&svc1, branch, 52);
    let fstype1 = mount_fstype(&p1);
    assert!(
        fstype1.contains("(apfs,"),
        "small DB-free repo first mount must land on APFSX, got: {fstype1}"
    );
    check_sqlite_wal(&p1.join("probe.db"), 7);
    for suffix in ["probe.db", "probe.db-wal", "probe.db-shm"] {
        let _ = fs::remove_file(p1.join(suffix));
    }

    // 2. Mutate host-only xattr/ACL/flag on `d00`, edit 1 file, commit, and unmount.
    let d00 = p1.join("d00");
    run_ok(
        "/usr/bin/xattr",
        &["-w", "user.macopt03_leak", "secret", d00.to_str().unwrap()],
    );
    run_ok(
        "/bin/chmod",
        &["+a", "everyone deny add_file", d00.to_str().unwrap()],
    );
    run_ok("/usr/bin/chflags", &["hidden", d00.to_str().unwrap()]);
    fs::write(p1.join("d01/f00.txt"), b"edited-line\n").unwrap();
    commit_ws(&svc1, g1.token.unwrap(), "edit-one-line");
    unmount_ws(g1, false);

    // 3. Background post-commit priming must promote a clean Store-synthesized image.
    let promoted = wait_for_new_cached_raw(
        &apfs_cache.join("roots"),
        &HashSet::new(),
        Duration::from_secs(6),
    )
    .expect("post-commit background prime must promote cached APFSX image");
    run_fsck(&promoted);

    // 4. Fresh daemon sharing `apfs-cache` remounts on warm APFSX with clean metadata & WAL.
    let daemon2_dir = f.host.directory.join("daemon2");
    fs::create_dir_all(&daemon2_dir).unwrap();
    let owner2 = Owner::start(
        &daemon2_dir.join("overlay.sqlite"),
        layerfs_overlay::ProfileConfig::default(),
        OwnerConfig::default(),
    )
    .unwrap();
    let svc2 = start_host_apfs_service(
        &f.installed.opened.store,
        &owner2,
        f.host.directory.join("mounts2"),
        apfs_cache,
        f.host.directory.join("apfs2"),
    );
    let (g2, p2) = mount_ws(&svc2, branch, 53);
    let fstype2 = mount_fstype(&p2);
    assert!(
        fstype2.contains("(apfs,"),
        "post-commit remount must stay on APFSX, got: {fstype2}"
    );
    assert_eq!(fs::read(p2.join("d01/f00.txt")).unwrap(), b"edited-line\n");
    let d00_2 = p2.join("d00");
    assert!(
        !xattr_list(&d00_2).contains("user.macopt03_leak"),
        "post-commit primed cache leaked host xattr"
    );
    assert!(
        !has_hidden_flag(&d00_2),
        "post-commit primed cache leaked UF_HIDDEN flag"
    );
    fs::write(d00_2.join("fresh.txt"), b"ok\n")
        .expect("post-commit primed cache leaked deny add_file ACL");
    check_sqlite_wal(&p2.join("after_commit.db"), 9);
    unmount_ws(g2, true);

    drop(svc2);
    drop(svc1);
    owner2.stop().unwrap();
    assert!(attached_images_under(&f.host.directory).is_empty());
    f.cleanup();
}

#[test]
fn macopt03_large_repo_cold_nfs_then_post_commit_remount_stays_apfs() {
    let f = crate::fixture::Fixture::new("apfs-macopt03-large");
    let apfs_cache = f.host.directory.join("apfs-cache");
    let branch = BranchId::from_bytes(f.host.project.manifest.branch).unwrap();

    // Seed a DB-free multi-directory repo > 32 MiB (34 MiB payload).
    let payload = vec![b'Z'; 34 * 1024 * 1024];
    commit_store_files(
        &f.installed.opened.store,
        &f.owner,
        branch,
        54,
        &[
            ("/sub/payload.bin", &payload),
            ("/sub/note.txt", b"v1\n"),
            ("/meta/info.txt", b"large\n"),
        ],
    );
    drop(payload);

    let svc = start_helper_apfs_service(
        &f.installed.opened.store,
        &f.owner,
        f.host.directory.join("mounts1"),
        apfs_cache.clone(),
        f.host.directory.join("apfs1"),
        true,
    );

    // 1. Cold unseen > 32 MiB repo must route to fast cold NFS and prime in background.
    let (g1, p1) = mount_ws(&svc, branch, 55);
    assert!(
        !mount_fstype(&p1).contains("(apfs,"),
        "large unseen repo first mount must route to cold NFS, got: {}",
        mount_fstype(&p1)
    );
    assert!(
        attached_images_under(&f.host.directory).is_empty(),
        "large unseen repo cold NFS mount must not attach an APFS image"
    );
    let first_raw = wait_for_new_cached_raw(
        &apfs_cache.join("roots"),
        &HashSet::new(),
        Duration::from_secs(10),
    )
    .expect("large unseen repo cold NFS mount must prime cached APFSX image");
    unmount_ws(g1, true);

    // 2. Second mount hits warm APFSX; mutate host xattr/ACL + 1 line, commit, unmount.
    let (g2, p2) = mount_ws(&svc, branch, 56);
    assert!(
        mount_fstype(&p2).contains("(apfs,"),
        "warm mount after priming must land on APFSX, got: {}",
        mount_fstype(&p2)
    );
    let sub2 = p2.join("sub");
    run_ok(
        "/usr/bin/xattr",
        &["-w", "user.large_leak", "secret", sub2.to_str().unwrap()],
    );
    run_ok(
        "/bin/chmod",
        &["+a", "everyone deny add_file", sub2.to_str().unwrap()],
    );
    fs::write(sub2.join("note.txt"), b"v2\n").unwrap();
    commit_ws(&svc, g2.token.unwrap(), "edit-large-1-line");
    unmount_ws(g2, false);

    // 3. Post-commit background priming must promote the new commit cleanly.
    let mut existing = HashSet::new();
    existing.insert(first_raw);
    let second_raw = wait_for_new_cached_raw(
        &apfs_cache.join("roots"),
        &existing,
        Duration::from_secs(10),
    )
    .expect("post-commit prime must promote new cached APFSX image for large repo");
    assert!(second_raw.is_file());

    // 4. Remounting after commit must stay on APFSX (no drop back to cold NFS), with WAL & zero leak.
    let (g3, p3) = mount_ws(&svc, branch, 57);
    assert!(
        mount_fstype(&p3).contains("(apfs,"),
        "post-commit remount of large repo must stay on APFSX, got: {}",
        mount_fstype(&p3)
    );
    let sub3 = p3.join("sub");
    assert_eq!(fs::read(sub3.join("note.txt")).unwrap(), b"v2\n");
    assert!(
        !xattr_list(&sub3).contains("user.large_leak"),
        "post-commit prime leaked host xattr on large repo"
    );
    fs::write(sub3.join("clean.txt"), b"ok\n")
        .expect("post-commit prime leaked deny ACL on large repo");
    check_sqlite_wal(&p3.join("large_wal.db"), 11);
    unmount_ws(g3, true);

    drop(svc);
    assert!(attached_images_under(&f.host.directory).is_empty());
    f.cleanup();
}

#[test]
fn macopt03_rapid_commit_burst_debounces_to_single_primed_root() {
    let f = crate::fixture::Fixture::new("apfs-macopt03-debounce");
    let apfs_cache = f.host.directory.join("apfs-cache");
    let branch = BranchId::from_bytes(f.host.project.manifest.branch).unwrap();

    commit_store_files(
        &f.installed.opened.store,
        &f.owner,
        branch,
        58,
        &[("/sub/note.txt", b"v0\n"), ("/other/a.txt", b"a\n")],
    );

    let svc = start_host_apfs_service(
        &f.installed.opened.store,
        &f.owner,
        f.host.directory.join("mounts1"),
        apfs_cache.clone(),
        f.host.directory.join("apfs1"),
    );

    let (g1, p1) = mount_ws(&svc, branch, 59);
    assert!(mount_fstype(&p1).contains("(apfs,"));
    let _ = fs::remove_dir_all(apfs_cache.join("roots"));

    // Rapid burst of 10 consecutive commits (each well within PRIME_QUIET_WINDOW).
    for i in 1..=10u32 {
        fs::write(p1.join("sub/note.txt"), format!("burst-{i}\n")).unwrap();
        commit_ws(&svc, g1.token.unwrap(), &format!("burst-{i}"));
    }

    let promoted = wait_for_new_cached_raw(
        &apfs_cache.join("roots"),
        &HashSet::new(),
        Duration::from_secs(6),
    )
    .expect("final commit in burst must be primed into apfs-cache");
    std::thread::sleep(Duration::from_millis(300));
    let all_cached = cached_raw_files(&apfs_cache.join("roots"));
    assert_eq!(
        all_cached.len(),
        1,
        "rapid commit burst must debounce to 1 primed root, got {}: {all_cached:?}",
        all_cached.len()
    );
    assert_eq!(all_cached[0], promoted);
    unmount_ws(g1, true);

    // Fresh daemon must hit that single primed root and observe the final burst commit.
    let daemon2_dir = f.host.directory.join("daemon2");
    fs::create_dir_all(&daemon2_dir).unwrap();
    let owner2 = Owner::start(
        &daemon2_dir.join("overlay.sqlite"),
        layerfs_overlay::ProfileConfig::default(),
        OwnerConfig::default(),
    )
    .unwrap();
    let svc2 = start_host_apfs_service(
        &f.installed.opened.store,
        &owner2,
        f.host.directory.join("mounts2"),
        apfs_cache,
        f.host.directory.join("apfs2"),
    );
    let (g2, p2) = mount_ws(&svc2, branch, 60);
    assert!(mount_fstype(&p2).contains("(apfs,"));
    assert_eq!(fs::read(p2.join("sub/note.txt")).unwrap(), b"burst-10\n");
    unmount_ws(g2, true);

    drop(svc2);
    drop(svc);
    owner2.stop().unwrap();
    assert!(attached_images_under(&f.host.directory).is_empty());
    f.cleanup();
}

#[test]
fn macopt03_large_inode_count_first_mount_uses_cold_nfs() {
    let f = crate::fixture::Fixture::new("apfs-macopt03-inodes");
    let apfs_cache = f.host.directory.join("apfs-cache");
    let branch = BranchId::from_bytes(f.host.project.manifest.branch).unwrap();

    // Seed > 4,096 inodes with tiny total logical bytes (< 1 MiB) and no WAL files.
    let mut owned: Vec<(String, Vec<u8>)> = Vec::with_capacity(4200);
    for d in 0..42u32 {
        for k in 0..100u32 {
            owned.push((format!("/d{d:02}/f{k:03}.txt"), b"x\n".to_vec()));
        }
    }
    let refs: Vec<(&str, &[u8])> = owned
        .iter()
        .map(|(p, b)| (p.as_str(), b.as_slice()))
        .collect();
    commit_store_files(&f.installed.opened.store, &f.owner, branch, 61, &refs);

    let svc = start_helper_apfs_service(
        &f.installed.opened.store,
        &f.owner,
        f.host.directory.join("mounts1"),
        apfs_cache,
        f.host.directory.join("apfs1"),
        false,
    );
    let Reply::Bound { token, .. } = svc
        .execute_control(&Request::Mount {
            workspace: WorkspaceId::from_authority([62; 32]).unwrap(),
            branch,
        })
        .unwrap()
        .reply
    else {
        panic!("expected Bound reply");
    };
    let _guard = MountGuard {
        service: &svc,
        token: Some(token),
    };
    let attach = svc.execute_control(&Request::Attach(token));
    assert!(
        attach.is_err(),
        "unseen repo with > 4096 inodes must take cold NFS (not APFSX), got: {attach:?}"
    );
    assert!(
        attached_images_under(&f.host.directory).is_empty(),
        "cold NFS mount of > 4096 inode repo must not attach an APFS image"
    );
    drop(_guard);
    drop(svc);
    f.cleanup();
}
