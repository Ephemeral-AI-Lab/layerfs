//! macOS APFSX R12 regression guards:
//! 1. Pure-Rust blank APFSX template synthesizer (`synth_blank.rs`): all three
//!    container sizes pass `/sbin/fsck_apfs -n` with zero DiskImages2 attaches.
//! 2. Defect #5 SQLite WAL second mount under `enable_cold_nfs` + `/.Trashes`
//!    bookkeeping filtering (empty `/.Trashes`/`/.Trashes/<uid>` ignored while
//!    user files under `/.Trashes/` are committed) + `DiskEjector` zero-residue
//!    cleanup.
//! 3. `LazyBlockTracker`, `compact_intervals`, and `LazyScanOracle` soundness.
use layerfs_daemon::application::internals::apfs::{
    compact_intervals, enable_cold_nfs, write_blank_apfsx_template, DirOracleEntry,
    LazyBlockTracker, LazyDirOracleSpec,
};
use layerfs_daemon::{
    workspace::{ExportServing, ExportServingConfig, Helper, Mounter, Service},
    Owner,
};
use layerfs_history::{BranchId, CommitOutcome, WorkspaceId};
use layerfs_protocol::daemon::{CommitControl, Reply, Request, UnmountControl, WorkspaceToken};
use std::{
    collections::HashMap,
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
    cold_nfs: bool,
) -> Service {
    fs::create_dir_all(&mounts).unwrap();
    // Use `/usr/bin/false` for NFS mount when `cold_nfs` is enabled so any
    // unexpected fallback to NFSv3 fails immediately instead of silently no-oping.
    let mount_helper = if cold_nfs {
        Helper(vec!["/usr/bin/false".into()])
    } else {
        Helper(vec!["/usr/bin/true".into()])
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
    if cold_nfs {
        enable_cold_nfs(&mut cfg);
    }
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

#[test]
fn r12_pure_blank_templates_pass_fsck() {
    let f = crate::fixture::Fixture::new("apfs-r12-blank");
    let dir = f.host.directory.join("blank-tpl");
    fs::create_dir_all(&dir).unwrap();

    let cases = [
        ("tpl-16g-16k.raw", 16_384usize, 16u64 * 1024 * 1024 * 1024),
        ("tpl-16g-4k.raw", 4_096usize, 16u64 * 1024 * 1024 * 1024),
        ("tpl-64g-4k.raw", 4_096usize, 64u64 * 1024 * 1024 * 1024),
    ];
    for (name, bs, bytes) in cases {
        let p = dir.join(name);
        write_blank_apfsx_template(&p, bs, bytes)
            .unwrap_or_else(|e| panic!("write_blank_apfsx_template({name}): {e}"));
        assert!(
            attached_images_under(&dir).is_empty(),
            "pure-Rust blank synthesizer must not attach any DiskImages2 image"
        );
        run_fsck(&p);
    }
    f.cleanup();
}

#[test]
fn r12_wal_second_mount_stays_on_apfs_and_trashes_bookkeeping() {
    let f = crate::fixture::Fixture::new("apfs-r12-wal");
    let apfs_cache = f.host.directory.join("apfs-cache");
    let apfs_work = f.host.directory.join("apfs");
    let branch = BranchId::from_bytes(f.host.project.manifest.branch).unwrap();

    // 1. Seed a multi-directory root with a WAL SQLite database and simulated
    //    empty macOS `/.Trashes/501` bookkeeping on APFSX.
    let svc_seed = start_apfs_service(
        &f.installed.opened.store,
        &f.owner,
        f.host.directory.join("mounts1"),
        apfs_cache.clone(),
        apfs_work.clone(),
        false,
    );
    let (g1, p1) = mount_ws(&svc_seed, branch, 211);
    assert!(
        mount_fstype(&p1).contains("(apfs,"),
        "first mount must be apfs: {}",
        mount_fstype(&p1)
    );
    let sql1 = Command::new("/usr/bin/sqlite3")
        .arg("-bail")
        .arg(p1.join("app.db"))
        .arg("PRAGMA journal_mode=WAL; CREATE TABLE item(value); INSERT INTO item VALUES (7); SELECT value FROM item;")
        .output()
        .unwrap();
    assert!(
        sql1.status.success(),
        "first WAL query failed: {}",
        String::from_utf8_lossy(&sql1.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&sql1.stdout), "wal\n7\n");
    fs::create_dir_all(p1.join(".Trashes/501")).unwrap();
    fs::create_dir_all(p1.join("sub")).unwrap();
    fs::write(p1.join("sub/note.txt"), b"hello\n").unwrap();
    commit_ws(&svc_seed, g1.token.unwrap(), "wal-with-subdir");
    unmount_ws(g1, false);
    drop(svc_seed);

    // 2. Clear `apfs-cache/roots` and start a fresh daemon with `cold_nfs`
    //    enabled (and `/usr/bin/false` NFS mounter): `root_has_wal_files` must
    //    keep this cold multi-directory WAL root on APFSX.
    let _ = fs::remove_dir_all(apfs_cache.join("roots"));
    let svc = start_apfs_service(
        &f.installed.opened.store,
        &f.owner,
        f.host.directory.join("mounts2"),
        apfs_cache.clone(),
        apfs_work.clone(),
        true,
    );
    let (g2, p2) = mount_ws(&svc, branch, 212);
    assert!(
        mount_fstype(&p2).contains("(apfs,"),
        "second WAL mount must stay on apfs, got: {}",
        mount_fstype(&p2)
    );
    assert!(
        !p2.join(".Trashes/501").exists(),
        "empty /.Trashes/501 bookkeeping must not have been committed"
    );
    assert_eq!(fs::read(p2.join("sub/note.txt")).unwrap(), b"hello\n");
    let sql2 = Command::new("/usr/bin/sqlite3")
        .arg("-bail")
        .arg(p2.join("app.db"))
        .arg("PRAGMA journal_mode=WAL; SELECT value FROM item;")
        .output()
        .unwrap();
    assert!(
        sql2.status.success(),
        "second WAL query failed: {}",
        String::from_utf8_lossy(&sql2.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&sql2.stdout), "wal\n7\n");

    // 3. User file inside `/.Trashes/` IS real content and must commit.
    fs::create_dir_all(p2.join(".Trashes")).unwrap();
    fs::write(p2.join(".Trashes/keep.txt"), b"user-trash\n").unwrap();
    commit_ws(&svc, g2.token.unwrap(), "user-file-in-trashes");
    unmount_ws(g2, true);

    let (g3, p3) = mount_ws(&svc, branch, 213);
    assert_eq!(
        fs::read(p3.join(".Trashes/keep.txt")).unwrap(),
        b"user-trash\n"
    );
    unmount_ws(g3, true);

    // 4. Dropping the Service must drain DiskEjector leaving zero attached images.
    drop(svc);
    let left = attached_images_under(&f.host.directory);
    assert!(
        left.is_empty(),
        "DiskEjector left attached images after close: {left:?}"
    );
    f.cleanup();
}

#[test]
fn r12_lazy_oracle_bitset_compaction_and_pruning() {
    // 1. Atomic bitset across multiple 64-bit words.
    let tracker = Arc::new(LazyBlockTracker::new(200));
    assert!(!tracker.any_read_in(0, 199));
    tracker.mark_idx(63);
    assert!(tracker.any_read_in(0, 63));
    assert!(tracker.any_read_in(63, 64));
    assert!(!tracker.any_read_in(0, 62));
    assert!(!tracker.any_read_in(64, 199));
    tracker.mark_range(127, 130);
    assert!(tracker.any_read_in(120, 127));
    assert!(tracker.any_read_in(129, 199));
    assert!(!tracker.any_read_in(130, 199));
    tracker.mark_idx(999); // out of bounds is a safe no-op

    // 2. Interval compaction and overflow guard (> 64 disjoint ranges).
    let mut ranges = vec![(10, 12), (4, 5), (6, 9), (20, 20), (11, 15)];
    assert!(compact_intervals(&mut ranges));
    assert_eq!(ranges, vec![(4, 15), (20, 20)]);

    let mut too_many: Vec<(u32, u32)> = (0..70u32).map(|i| (i * 2, i * 2)).collect();
    assert!(!compact_intervals(&mut too_many));

    // 3. Oracle pruning & disable().
    let mut dirs = HashMap::new();
    dirs.insert(
        b"d_clean".to_vec(),
        DirOracleEntry {
            subtree_manifest_count: 100,
            meta_idx_ranges: vec![(10, 20), (140, 150)],
        },
    );
    dirs.insert(
        b"d_dirty".to_vec(),
        DirOracleEntry {
            subtree_manifest_count: 50,
            meta_idx_ranges: vec![(60, 70)],
        },
    );
    let oracle = LazyDirOracleSpec::new(dirs).bind(tracker.clone());
    let snap_before = oracle.snapshot();
    assert_eq!(oracle.untouched_descendant_count(b"d_clean"), Some(100));
    assert_eq!(oracle.untouched_descendant_count(b"d_dirty"), None);
    assert_eq!(oracle.untouched_descendant_count(b"d_unknown"), None);

    // Simulating a scan's own getattrlistbulk reading a block of `d_clean`
    // marks the live tracker (sound for future commits) without invalidating
    // the pre-scan snapshot taken before the walk began.
    tracker.mark_idx(145);
    assert_eq!(
        snap_before.untouched_descendant_count(b"d_clean"),
        Some(100)
    );
    assert_eq!(snap_before.untouched_descendant_count(b"d_dirty"), None);
    assert_eq!(oracle.untouched_descendant_count(b"d_clean"), None);

    // Fresh tracker for disable() test.
    let t2 = Arc::new(LazyBlockTracker::new(32));
    let mut d2 = HashMap::new();
    d2.insert(
        b"sub".to_vec(),
        DirOracleEntry {
            subtree_manifest_count: 10,
            meta_idx_ranges: vec![(1, 3)],
        },
    );
    let o2 = LazyDirOracleSpec::new(d2).bind(t2);
    assert_eq!(o2.untouched_descendant_count(b"sub"), Some(10));
    o2.disable();
    assert_eq!(o2.untouched_descendant_count(b"sub"), None);
}
