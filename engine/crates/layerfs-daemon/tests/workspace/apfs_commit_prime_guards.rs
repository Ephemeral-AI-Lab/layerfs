//! macOS APFSX post-commit background priming and cold-NFS threshold guards (MACOPT-03).
use layerfs_content::ObjectId;
use layerfs_daemon::{
    application::internals::apfs::enable_cold_nfs,
    store::CommitOptions,
    workspace::{ExportServing, ExportServingConfig, Helper, Mounter, Service},
    Owner, OwnerConfig,
};
use layerfs_history::{
    BranchId, CommitOutcome, ForkRequest, ForkSource, HistoryName, LayerStackId, WorkspaceId,
};
use layerfs_persistence::{PersistenceConfig, SqlitePersistenceProfile};
use layerfs_protocol::daemon::{CommitControl, Reply, Request, UnmountControl, WorkspaceToken};
use layerfs_storage::ReservationBlocks;
use layerfs_store_service::{
    filesystem::change::mutation::Mutation,
    store::{open::open_store_observed, BindRequest},
};
use nix::fcntl::{Flock, FlockArg};
use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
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
    commit_store_files_with_mtime(store, owner, branch, tag, None, files);
}

fn commit_store_files_with_mtime(
    store: &Arc<layerfs_daemon::store::Store>,
    owner: &Owner,
    branch: BranchId,
    tag: u8,
    mtime_sec: Option<i64>,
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
    if let Some(sec) = mtime_sec {
        m.now = layerfs_vfs::Time {
            seconds: sec,
            nanoseconds: 0,
        };
    }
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

fn content_cache_key_hex(service: &Service, token: WorkspaceToken) -> String {
    let op = service.operation(token).unwrap();
    let base = op.workspace().base().unwrap();
    let mut stream = ObjectId::stream();
    stream.update(b"layerfs-apfs-content-v1\0");
    stream.update(&base.root().inode_table().to_bytes());
    stream.update(&base.root().root_inode().serial().to_le_bytes());
    let key = stream.finish();
    let mut hex = String::with_capacity(64);
    for byte in key.to_bytes() {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

fn branch_cache_key_hex(service: &Service, branch: BranchId, tag: u8) -> String {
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
    let hex = content_cache_key_hex(service, token);
    let _ = service
        .execute_control(&Request::Unmount(UnmountControl {
            token,
            discard: true,
        }))
        .unwrap();
    hex
}

fn lock_cache_root(apfs_cache: &Path, hex: &str) -> Flock<File> {
    let locks = apfs_cache.join("locks");
    fs::create_dir_all(&locks).unwrap();
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(locks.join(format!("{hex}.lock")))
        .unwrap();
    Flock::lock(file, FlockArg::LockExclusive).unwrap()
}

fn wait_for_path(path: &Path, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if path.exists() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}

fn prime_entries_in(work_dir: &Path) -> Vec<String> {
    fs::read_dir(work_dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|name| name.starts_with("prime-"))
        .collect()
}

fn prime_mounts_under(dir: &Path) -> Vec<String> {
    let real = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let needle = real.to_string_lossy();
    let out = Command::new("/sbin/mount").output().unwrap();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|line| line.contains(needle.as_ref()) && line.contains("prime-mnt-"))
        .map(str::to_owned)
        .collect()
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

#[test]
fn macopt03_remount_while_post_commit_prime_in_flight() {
    let f = crate::fixture::Fixture::new("apfs-macopt03-inflight");
    let apfs_cache = f.host.directory.join("apfs-cache");
    let roots = apfs_cache.join("roots");
    let branch_small = BranchId::from_bytes(f.host.project.manifest.branch).unwrap();
    let stack = LayerStackId::from_bytes(f.host.project.manifest.stack).unwrap();
    let base_layer = f
        .installed
        .opened
        .store
        .history()
        .branch(branch_small)
        .unwrap()
        .unwrap()
        .base_layer;
    let branch_large = BranchId::from_authority([70; 16]);
    f.installed
        .opened
        .store
        .history()
        .fork(&ForkRequest {
            stack,
            branch: branch_large,
            name: HistoryName::new("large-inflight").unwrap(),
            source: ForkSource::Layer(base_layer),
        })
        .unwrap();

    // Part A: small root remounted while post-commit priming is blocked on its promotion lock.
    commit_store_files(
        &f.installed.opened.store,
        &f.owner,
        branch_small,
        71,
        &[
            ("/README.md", b"small\n"),
            ("/d00/f00.txt", b"v1\n"),
            ("/d01/f00.txt", b"v1\n"),
        ],
    );
    let work1 = f.host.directory.join("apfs1");
    let svc1 = start_host_apfs_service(
        &f.installed.opened.store,
        &f.owner,
        f.host.directory.join("mounts1"),
        apfs_cache.clone(),
        work1.clone(),
    );
    let (g1, p1) = mount_ws(&svc1, branch_small, 72);
    assert!(mount_fstype(&p1).contains("(apfs,"));
    fs::write(p1.join("d01/f00.txt"), b"in-flight-small-v2\n").unwrap();
    let tok1 = g1.token.unwrap();
    commit_ws(&svc1, tok1, "small-inflight-edit");
    let hex_small = content_cache_key_hex(&svc1, tok1);
    let lock_small = lock_cache_root(&apfs_cache, &hex_small);
    assert!(
        !roots.join(format!("{hex_small}.manifest")).exists(),
        "promotion lock must be acquired before small root publishes"
    );
    unmount_ws(g1, false);

    assert!(
        wait_for_path(
            &work1.join(format!("prime-{hex_small}.raw")),
            Duration::from_secs(6)
        ),
        "expected small post-commit prime image in flight"
    );
    assert!(!roots.join(format!("{hex_small}.manifest")).exists());

    // Immediate remount in a fresh daemon while priming is still unfinished -> independent APFSX.
    let d2 = f.host.directory.join("daemon2");
    fs::create_dir_all(&d2).unwrap();
    let owner2 = Owner::start(
        &d2.join("overlay.sqlite"),
        layerfs_overlay::ProfileConfig::default(),
        OwnerConfig::default(),
    )
    .unwrap();
    let svc2 = start_host_apfs_service(
        &f.installed.opened.store,
        &owner2,
        f.host.directory.join("mounts2"),
        apfs_cache.clone(),
        f.host.directory.join("apfs2"),
    );
    let (g2, p2) = mount_ws(&svc2, branch_small, 73);
    assert!(
        mount_fstype(&p2).contains("(apfs,"),
        "small root remount during in-flight prime must mount independent APFSX, got: {}",
        mount_fstype(&p2)
    );
    assert_eq!(
        fs::read(p2.join("d01/f00.txt")).unwrap(),
        b"in-flight-small-v2\n"
    );
    check_sqlite_wal(&p2.join("inflight_small.db"), 21);
    assert!(
        !roots.join(format!("{hex_small}.manifest")).exists(),
        "cache manifest must remain unpublished while promotion lock is held"
    );
    unmount_ws(g2, true);

    drop(lock_small);
    let small_raw = roots.join(format!("{hex_small}.raw"));
    let small_man = roots.join(format!("{hex_small}.manifest"));
    assert!(
        wait_for_path(&small_man, Duration::from_secs(6)),
        "small post-commit prime must publish manifest once lock releases"
    );
    assert!(small_raw.is_file());
    run_fsck(&small_raw);
    assert!(
        prime_entries_in(&work1).is_empty(),
        "leftover prime-* files remained in work1: {:?}",
        prime_entries_in(&work1)
    );
    assert!(prime_mounts_under(&f.host.directory).is_empty());

    // Part B: large root (> 32 MiB) remounted while post-commit priming is blocked on its lock.
    let payload = vec![b'P'; 34 * 1024 * 1024];
    commit_store_files(
        &f.installed.opened.store,
        &f.owner,
        branch_large,
        74,
        &[
            ("/sub/payload.bin", &payload),
            ("/sub/note.txt", b"large-v1\n"),
            ("/meta/info.txt", b"large\n"),
        ],
    );
    drop(payload);
    let hex_large_v1 = branch_cache_key_hex(&svc1, branch_large, 75);
    let (gl1, pl1) = mount_ws(&svc1, branch_large, 76);
    assert!(
        mount_fstype(&pl1).contains("(nfs,"),
        "initial cold mount of large repo must route to NFS, got: {}",
        mount_fstype(&pl1)
    );
    assert!(
        wait_for_path(
            &roots.join(format!("{hex_large_v1}.manifest")),
            Duration::from_secs(10)
        ),
        "initial large root must finish priming"
    );
    unmount_ws(gl1, true);

    let (gl2, pl2) = mount_ws(&svc1, branch_large, 77);
    assert!(mount_fstype(&pl2).contains("(apfs,"));
    fs::write(pl2.join("sub/note.txt"), b"in-flight-large-v2\n").unwrap();
    let tok_l2 = gl2.token.unwrap();
    commit_ws(&svc1, tok_l2, "large-inflight-edit");
    let hex_large_v2 = content_cache_key_hex(&svc1, tok_l2);
    let lock_large = lock_cache_root(&apfs_cache, &hex_large_v2);
    assert!(
        !roots.join(format!("{hex_large_v2}.manifest")).exists(),
        "promotion lock must be acquired before large root publishes"
    );
    unmount_ws(gl2, false);

    assert!(
        wait_for_path(
            &work1.join(format!("prime-{hex_large_v2}.raw")),
            Duration::from_secs(10)
        ),
        "expected large post-commit prime image in flight"
    );
    assert!(!roots.join(format!("{hex_large_v2}.manifest")).exists());

    // Immediate remount while large post-commit priming is still unfinished -> NFS with v2 content.
    let (gl3, pl3) = mount_ws(&svc1, branch_large, 78);
    assert!(
        mount_fstype(&pl3).contains("(nfs,"),
        "large root remount during in-flight prime must route to NFS, got: {}",
        mount_fstype(&pl3)
    );
    assert!(
        attached_images_under(&f.host.directory).is_empty(),
        "NFS remount during in-flight prime must not attach an APFS image"
    );
    assert_eq!(
        fs::read(pl3.join("sub/note.txt")).unwrap(),
        b"in-flight-large-v2\n"
    );
    assert!(!roots.join(format!("{hex_large_v2}.manifest")).exists());
    unmount_ws(gl3, true);

    drop(lock_large);
    let large_raw = roots.join(format!("{hex_large_v2}.raw"));
    let large_man = roots.join(format!("{hex_large_v2}.manifest"));
    assert!(
        wait_for_path(&large_man, Duration::from_secs(10)),
        "large post-commit prime must publish manifest once lock releases"
    );
    assert!(large_raw.is_file());
    run_fsck(&large_raw);
    assert!(
        prime_entries_in(&work1).is_empty(),
        "leftover prime-* files remained in work1: {:?}",
        prime_entries_in(&work1)
    );
    assert!(prime_mounts_under(&f.host.directory).is_empty());

    // Remount after priming completes hits warm APFSX with v2 content & WAL.
    let (gl4, pl4) = mount_ws(&svc2, branch_large, 79);
    assert!(
        mount_fstype(&pl4).contains("(apfs,"),
        "remount after large post-commit prime completes must hit warm APFSX, got: {}",
        mount_fstype(&pl4)
    );
    assert_eq!(
        fs::read(pl4.join("sub/note.txt")).unwrap(),
        b"in-flight-large-v2\n"
    );
    check_sqlite_wal(&pl4.join("after_inflight_large.db"), 22);
    unmount_ws(gl4, true);

    drop(svc2);
    drop(svc1);
    owner2.stop().unwrap();
    assert!(prime_mounts_under(&f.host.directory).is_empty());
    assert!(attached_images_under(&f.host.directory).is_empty());
    f.cleanup();
}

const CRASH_CHILD_ENV: &str = "LAYERFS_TEST_MACOPT03_CRASH_CHILD";

struct ChildKillGuard(Option<Child>);

impl Drop for ChildKillGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

struct ReclaimGuard {
    mounts: PathBuf,
    cache: PathBuf,
    work: PathBuf,
}

impl Drop for ReclaimGuard {
    fn drop(&mut self) {
        if self.work.exists() {
            let uid = nix::unistd::getuid().as_raw();
            let gid = nix::unistd::getgid().as_raw();
            let mut cfg = ExportServingConfig::new(self.mounts.clone(), uid, gid, Mounter::host());
            cfg.enable_apfs(self.cache.clone(), self.work.clone());
            let export = ExportServing::start(cfg);
            let _ = export.reclaim();
        }
    }
}

fn run_crash_prime_child() {
    let store_path = PathBuf::from(std::env::var("LAYERFS_TEST_STORE").unwrap());
    let work_dir = PathBuf::from(std::env::var("LAYERFS_TEST_WORK").unwrap());
    let cache_dir = PathBuf::from(std::env::var("LAYERFS_TEST_CACHE").unwrap());
    let child_dir = PathBuf::from(std::env::var("LAYERFS_TEST_CHILD_DIR").unwrap());
    fs::create_dir_all(&child_dir).unwrap();

    let opened = open_store_observed(
        PersistenceConfig::sqlite(store_path).with_sqlite_profile(SqlitePersistenceProfile::Normal),
        b"kernel-install",
        [53; 32],
        64,
        64 * 1024 * 1024,
        ReservationBlocks::default(),
    )
    .unwrap();
    let owner = Owner::start(
        &child_dir.join("overlay.sqlite"),
        layerfs_overlay::ProfileConfig::default(),
        OwnerConfig::default(),
    )
    .unwrap();
    let svc = start_helper_apfs_service(
        &opened.store,
        &owner,
        child_dir.join("mounts"),
        cache_dir,
        work_dir,
        true,
    );
    let branch = BranchId::from_authority([55; 16]);
    let (_guard, _path) = mount_ws(&svc, branch, 85);

    // Stay alive until SIGKILLed by parent (bounded self-exit so an orphan never hangs).
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn macopt03_mid_prime_daemon_crash_reclaims_leftovers_and_ignores_incomplete_cache() {
    if std::env::var_os(CRASH_CHILD_ENV).is_some() {
        run_crash_prime_child();
        return;
    }

    let f = crate::fixture::Fixture::new("apfs-macopt03-crash");
    let apfs_cache = f.host.directory.join("apfs-cache");
    let roots = apfs_cache.join("roots");
    let apfs_work = f.host.directory.join("apfs-crash-work");
    let branch = BranchId::from_bytes(f.host.project.manifest.branch).unwrap();
    let stack = LayerStackId::from_bytes(f.host.project.manifest.stack).unwrap();
    let base_layer = f
        .installed
        .opened
        .store
        .history()
        .branch(branch)
        .unwrap()
        .unwrap()
        .base_layer;
    let branch_small = BranchId::from_authority([80; 16]);
    f.installed
        .opened
        .store
        .history()
        .fork(&ForkRequest {
            stack,
            branch: branch_small,
            name: HistoryName::new("small-exit").unwrap(),
            source: ForkSource::Layer(base_layer),
        })
        .unwrap();

    // Seed a negative-mtime > 32 MiB root so priming runs `materialize_prime`
    // (creating a real DiskImages2-attached `prime-*.raw` and mounted `prime-mnt-*`).
    let mut owned: Vec<(String, Vec<u8>)> = Vec::with_capacity(1002);
    owned.push(("/marks/bulk.bin".to_owned(), vec![0u8; 33 * 1024 * 1024]));
    owned.push(("/marks/note.txt".to_owned(), b"crash-v2\n".to_vec()));
    for i in 0..1000u32 {
        owned.push((format!("/marks/f{i:04}.txt"), format!("{i}\n").into_bytes()));
    }
    let refs: Vec<(&str, &[u8])> = owned
        .iter()
        .map(|(p, b)| (p.as_str(), b.as_slice()))
        .collect();
    commit_store_files_with_mtime(
        &f.installed.opened.store,
        &f.owner,
        branch,
        81,
        Some(-10),
        &refs,
    );
    drop(owned);

    let hex_large = branch_cache_key_hex(&f.service, branch, 82);
    let prime_mount = apfs_work.join(format!("prime-mnt-{hex_large}"));
    let prime_img = apfs_work.join(format!("prime-{hex_large}.raw"));

    // Guard drop order on panic: holder -> child (SIGKILL) -> reclaim_guard.
    let _reclaim_guard = ReclaimGuard {
        mounts: f.host.directory.join("mounts-panic-reclaim"),
        cache: apfs_cache.clone(),
        work: apfs_work.clone(),
    };
    let child_dir = f.host.directory.join("child-daemon");
    let spawned = Command::new(std::env::current_exe().unwrap())
        .env(CRASH_CHILD_ENV, "1")
        .env("LAYERFS_TEST_STORE", &f.host.project.manifest.locator)
        .env("LAYERFS_TEST_CACHE", &apfs_cache)
        .env("LAYERFS_TEST_WORK", &apfs_work)
        .env("LAYERFS_TEST_CHILD_DIR", &child_dir)
        .args([
            "--exact",
            "apfs_commit_prime_guards::macopt03_mid_prime_daemon_crash_reclaims_leftovers_and_ignores_incomplete_cache",
            "--nocapture",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut child = ChildKillGuard(Some(spawned));

    // Wait for the child's `materialize_prime` mount to become active and pin it open
    // so `SIGKILL` deterministically interrupts priming with a real mounted image.
    let deadline = Instant::now() + Duration::from_secs(10);
    let holder = loop {
        if prime_mount.is_dir() && mount_fstype(&prime_mount).contains("(apfs,") {
            if let Ok(file) = File::open(&prime_mount) {
                if mount_fstype(&prime_mount).contains("(apfs,") {
                    break file;
                }
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for child daemon materialize_prime mount at {}",
            prime_mount.display()
        );
        std::thread::sleep(Duration::from_millis(5));
    };
    assert!(
        !attached_images_under(&apfs_work).is_empty(),
        "expected child materialize_prime DiskImages2 attachment before SIGKILL"
    );

    // Crash the child daemon mid-prime with SIGKILL, then release our fd holder.
    if let Some(mut c) = child.0.take() {
        c.kill().unwrap();
        let status = c.wait().unwrap();
        assert!(!status.success(), "child must terminate by SIGKILL");
    }
    drop(holder);

    // Confirm real crashed leftovers exist before the new daemon starts.
    assert!(
        mount_fstype(&prime_mount).contains("(apfs,"),
        "SIGKILLed child must leave prime-mnt-* mounted prior to reclaim"
    );
    assert!(
        !attached_images_under(&apfs_work).is_empty(),
        "SIGKILLed child must leave prime-*.raw attached prior to reclaim"
    );
    assert!(prime_img.is_file());
    assert!(!roots.join(format!("{hex_large}.manifest")).exists());

    // Also plant an unpublished corrupt `.raw` + orphan `.promote.manifest` (no `.manifest`)
    // representing a crash right before atomic manifest publication.
    fs::create_dir_all(&roots).unwrap();
    fs::write(
        roots.join(format!("{hex_large}.raw")),
        b"corrupt-incomplete-cache-without-manifest",
    )
    .unwrap();
    fs::write(
        roots.join(format!("{hex_large}-99999-1.promote.manifest")),
        b"unpublished-manifest",
    )
    .unwrap();

    // Start the new daemon over the same `apfs_work` and run startup `reclaim()`.
    let mounts_new = f.host.directory.join("mounts-new");
    fs::create_dir_all(&mounts_new).unwrap();
    let uid = nix::unistd::getuid().as_raw();
    let gid = nix::unistd::getgid().as_raw();
    let mut cfg = ExportServingConfig::new(mounts_new, uid, gid, Mounter::host());
    cfg.enable_apfs(apfs_cache.clone(), apfs_work.clone());
    enable_cold_nfs(&mut cfg);
    let export_new = Arc::new(ExportServing::start(cfg));
    let reclaimed = export_new.reclaim();
    assert!(
        !reclaimed.is_empty(),
        "new daemon startup reclaim must report reclaimed apfs leftovers"
    );
    assert!(
        attached_images_under(&f.host.directory).is_empty(),
        "new daemon reclaim left attached DiskImages2 images: {:?}",
        attached_images_under(&f.host.directory)
    );
    assert!(
        mount_fstype(&prime_mount).is_empty(),
        "new daemon reclaim left prime-mnt-* mounted"
    );
    assert!(
        !apfs_work.exists(),
        "new daemon reclaim must remove stale apfs_work directory"
    );

    let svc_new = Service::with_export(f.installed.opened.store.clone(), &f.owner, export_new);

    // 1. Large root: incomplete `.raw` without `.manifest` must be ignored (cold NFS succeeds),
    //    then priming atomically overwrites it and publishes a valid manifest.
    let (g1, p1) = mount_ws(&svc_new, branch, 86);
    assert!(
        mount_fstype(&p1).contains("(nfs,"),
        "incomplete cache without manifest must not be mounted as APFSX, got: {}",
        mount_fstype(&p1)
    );
    assert_eq!(fs::read(p1.join("marks/note.txt")).unwrap(), b"crash-v2\n");
    assert!(
        wait_for_path(
            &roots.join(format!("{hex_large}.manifest")),
            Duration::from_secs(15)
        ),
        "new daemon must cleanly re-prime and publish manifest over corrupt orphan .raw"
    );
    run_fsck(&roots.join(format!("{hex_large}.raw")));
    unmount_ws(g1, true);

    let (g2, p2) = mount_ws(&svc_new, branch, 87);
    assert!(
        mount_fstype(&p2).contains("(apfs,"),
        "remount after recovery priming must land on warm APFSX, got: {}",
        mount_fstype(&p2)
    );
    assert_eq!(fs::read(p2.join("marks/note.txt")).unwrap(), b"crash-v2\n");
    check_sqlite_wal(&p2.join("recovered_large.db"), 33);
    unmount_ws(g2, true);

    // 2. Normal daemon exit during pending quiet window + small root incomplete `.raw` without manifest.
    commit_store_files(
        &f.installed.opened.store,
        &f.owner,
        branch_small,
        88,
        &[("/sub/a.txt", b"small-v1\n"), ("/other/b.txt", b"b\n")],
    );
    let work_exit = f.host.directory.join("apfs-exit");
    let svc_exit = start_host_apfs_service(
        &f.installed.opened.store,
        &f.owner,
        f.host.directory.join("mounts-exit"),
        apfs_cache.clone(),
        work_exit.clone(),
    );
    let (ge, pe) = mount_ws(&svc_exit, branch_small, 89);
    fs::write(pe.join("sub/a.txt"), b"small-v2\n").unwrap();
    let tok_e = ge.token.unwrap();
    commit_ws(&svc_exit, tok_e, "small-exit-commit");
    let hex_small = content_cache_key_hex(&svc_exit, tok_e);
    unmount_ws(ge, false);
    drop(svc_exit);
    assert!(
        prime_entries_in(&work_exit).is_empty(),
        "normal daemon exit must leave zero prime-* leftovers: {:?}",
        prime_entries_in(&work_exit)
    );

    // Plant corrupt truncated `.raw` without `.manifest` for the small root; new daemon must
    // ignore it, mount fresh APFSX with correct content, and overwrite cleanly on unmount.
    let _ = fs::remove_file(roots.join(format!("{hex_small}.manifest")));
    fs::write(
        roots.join(format!("{hex_small}.raw")),
        b"corrupt-small-raw-without-manifest",
    )
    .unwrap();

    let (gs1, ps1) = mount_ws(&svc_new, branch_small, 90);
    assert!(
        mount_fstype(&ps1).contains("(apfs,"),
        "small root with unpublished corrupt .raw must still mount fresh APFSX, got: {}",
        mount_fstype(&ps1)
    );
    assert_eq!(fs::read(ps1.join("sub/a.txt")).unwrap(), b"small-v2\n");
    unmount_ws(gs1, false);
    assert!(roots.join(format!("{hex_small}.manifest")).is_file());
    run_fsck(&roots.join(format!("{hex_small}.raw")));

    let (gs2, ps2) = mount_ws(&svc_new, branch_small, 91);
    assert!(mount_fstype(&ps2).contains("(apfs,"));
    assert_eq!(fs::read(ps2.join("sub/a.txt")).unwrap(), b"small-v2\n");
    check_sqlite_wal(&ps2.join("recovered_small.db"), 34);
    unmount_ws(gs2, true);

    drop(svc_new);
    assert!(prime_mounts_under(&f.host.directory).is_empty());
    assert!(attached_images_under(&f.host.directory).is_empty());
    f.cleanup();
}
