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
use layerfs_daemon::telemetry::Recording;
use layerfs_daemon::{
    workspace::{ExportServing, ExportServingConfig, Helper, Mounter, Service},
    Owner,
};
use layerfs_history::{
    BranchId, CommitId, CommitOutcome, ForkRequest, ForkSource, HistoryName, LayerStackId,
    WorkspaceId,
};
use layerfs_os::process::{detach_disk, di2_attach, mount_apfs_volume, unmount_path};
use layerfs_protocol::daemon::{CommitControl, Reply, Request, UnmountControl, WorkspaceToken};
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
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
    start_apfs_service_with_helper(
        store, owner, mounts, apfs_cache, apfs_work, cold_nfs, !cold_nfs,
    )
}

fn start_apfs_service_with_helper(
    store: &Arc<layerfs_daemon::store::Store>,
    owner: &Owner,
    mounts: PathBuf,
    apfs_cache: PathBuf,
    apfs_work: PathBuf,
    cold_nfs: bool,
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

fn commit_ws_id(service: &Service, token: WorkspaceToken, msg: &str) -> CommitId {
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
    match reply {
        Reply::Committed(CommitOutcome::Committed { record, .. }) => record.id,
        other => panic!("commit {msg} failed: {other:?}"),
    }
}

fn commit_ws(service: &Service, token: WorkspaceToken, msg: &str) {
    let _ = commit_ws_id(service, token, msg);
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

fn assert_no_attached_images(root: &Path) {
    let left = attached_images_under(root);
    assert!(
        left.is_empty(),
        "attached DiskImages2 images remained under {}: {left:?}",
        root.display()
    );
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

struct RawAttachGuard {
    mount_point: Option<PathBuf>,
    whole_dev: Option<String>,
}

impl Drop for RawAttachGuard {
    fn drop(&mut self) {
        if let Some(mnt) = self.mount_point.take() {
            let _ = unmount_path(&mnt, false);
        }
        if let Some(dev) = self.whole_dev.take() {
            let _ = detach_disk(&dev, false, Duration::from_secs(8));
        }
    }
}

#[test]
fn r12_pure_blank_templates_pass_fsck() {
    let f = crate::fixture::Fixture::new("apfs-r12-blank");
    let dir = f.host.directory.join("blank-tpl");
    fs::create_dir_all(&dir).unwrap();

    let cases = [
        ("tpl-16g-16k.raw", 16_384usize, 16u64 * 1024 * 1024 * 1024),
        ("tpl-16g-4k.raw", 4_096usize, 16u64 * 1024 * 1024 * 1024),
        ("tpl-64g-16k.raw", 16_384usize, 64u64 * 1024 * 1024 * 1024),
        ("tpl-64g-4k.raw", 4_096usize, 64u64 * 1024 * 1024 * 1024),
    ];
    let done = Arc::new(AtomicBool::new(false));
    let observed = Arc::new(Mutex::new(Vec::<String>::new()));
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<()>(0);
    let done_bg = Arc::clone(&done);
    let obs_bg = Arc::clone(&observed);
    let dir_bg = dir.clone();
    let watcher = std::thread::spawn(move || {
        let _ = attached_images_under(&dir_bg);
        let _ = ready_tx.send(());
        loop {
            let imgs = attached_images_under(&dir_bg);
            if !imgs.is_empty() {
                obs_bg.lock().unwrap().extend(imgs);
            }
            if done_bg.load(Ordering::Acquire) {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    });
    ready_rx.recv().unwrap();

    for (name, bs, bytes) in cases {
        let p = dir.join(name);
        write_blank_apfsx_template(&p, bs, bytes)
            .unwrap_or_else(|e| panic!("write_blank_apfsx_template({name}): {e}"));
        run_fsck(&p);
    }
    done.store(true, Ordering::Release);
    watcher.join().unwrap();

    let during = observed.lock().unwrap().clone();
    assert!(
        during.is_empty(),
        "observed attached DiskImages2 images during blank template generation: {during:?}"
    );
    assert_no_attached_images(&dir);
    f.cleanup();
}

#[test]
fn r12_blank_templates_real_attach_write_remount_read() {
    let f = crate::fixture::Fixture::new("apfs-r12-vol");
    let dir = f.host.directory.join("vol-check");
    fs::create_dir_all(&dir).unwrap();

    let big_block: Vec<u8> = (0..(1024 * 1024))
        .map(|i| ((i * 31) & 0xff) as u8)
        .collect();
    let cases = [
        ("16k", 16_384usize, 16u64 * 1024 * 1024 * 1024),
        ("4k", 4_096usize, 16u64 * 1024 * 1024 * 1024),
        ("64g", 4_096usize, 64u64 * 1024 * 1024 * 1024),
    ];

    for (label, bs, bytes) in cases {
        let img = dir.join(format!("rw-{label}.raw"));
        let mnt = dir.join(format!("mnt-{label}"));
        fs::create_dir_all(&mnt).unwrap();

        write_blank_apfsx_template(&img, bs, bytes)
            .unwrap_or_else(|e| panic!("write_blank_apfsx_template({label}): {e}"));

        // Phase 1: attach, mount, write 1000 files + 64 MiB + case-sensitive pair, delete 334, unmount & detach.
        let (whole, vol_opt) = di2_attach(img.to_str().unwrap(), None, true)
            .unwrap_or_else(|e| panic!("di2_attach({label}) write phase: {e}"));
        let vol = vol_opt.unwrap_or_else(|| panic!("no APFS volume for {label} ({whole})"));
        let mut guard = RawAttachGuard {
            mount_point: None,
            whole_dev: Some(whole.clone()),
        };
        mount_apfs_volume(&vol, &mnt, true, true)
            .unwrap_or_else(|e| panic!("mount_apfs_volume({label}) write phase: {e}"));
        guard.mount_point = Some(mnt.clone());

        for d in 0..10usize {
            let sub = mnt.join(format!("d{d}"));
            fs::create_dir_all(&sub).unwrap();
            for i in 0..100usize {
                let idx = d * 100 + i;
                fs::write(
                    sub.join(format!("f{i}")),
                    format!("payload-{label}-{idx}\n"),
                )
                .unwrap();
            }
        }
        fs::write(mnt.join("Case.txt"), b"UPPER\n").unwrap();
        fs::write(mnt.join("case.txt"), b"lower\n").unwrap();
        {
            use std::io::Write;
            let mut big = fs::File::create(mnt.join("big64m.bin")).unwrap();
            for _ in 0..64 {
                big.write_all(&big_block).unwrap();
            }
        }
        for d in 0..10usize {
            for i in 0..100usize {
                let idx = d * 100 + i;
                if idx % 3 == 0 {
                    fs::remove_file(mnt.join(format!("d{d}/f{i}"))).unwrap();
                }
            }
        }
        unmount_path(&mnt, false).unwrap_or_else(|e| panic!("unmount({label}) write: {e}"));
        guard.mount_point = None;
        detach_disk(&whole, false, Duration::from_secs(8))
            .unwrap_or_else(|e| panic!("detach({label}) write: {e}"));
        guard.whole_dev = None;

        // Phase 2: remount and verify persisted files, deletions, case-sensitivity, and 64 MiB payload.
        let (whole2, vol_opt2) = di2_attach(img.to_str().unwrap(), None, true)
            .unwrap_or_else(|e| panic!("di2_attach({label}) read phase: {e}"));
        let vol2 = vol_opt2.unwrap_or_else(|| panic!("no APFS volume on remount {label}"));
        let mut guard2 = RawAttachGuard {
            mount_point: None,
            whole_dev: Some(whole2.clone()),
        };
        mount_apfs_volume(&vol2, &mnt, true, true)
            .unwrap_or_else(|e| panic!("mount_apfs_volume({label}) read phase: {e}"));
        guard2.mount_point = Some(mnt.clone());

        let mut present = 0usize;
        let mut removed = 0usize;
        for d in 0..10usize {
            for i in 0..100usize {
                let idx = d * 100 + i;
                let p = mnt.join(format!("d{d}/f{i}"));
                if idx % 3 == 0 {
                    assert!(!p.exists(), "{label}: deleted file {idx} reappeared");
                    removed += 1;
                } else {
                    assert_eq!(
                        fs::read_to_string(&p).unwrap(),
                        format!("payload-{label}-{idx}\n")
                    );
                    present += 1;
                }
            }
        }
        assert_eq!((present, removed), (666, 334));
        assert_eq!(fs::read(mnt.join("Case.txt")).unwrap(), b"UPPER\n");
        assert_eq!(fs::read(mnt.join("case.txt")).unwrap(), b"lower\n");
        {
            use std::io::Read;
            let mut big = fs::File::open(mnt.join("big64m.bin")).unwrap();
            let mut buf = vec![0u8; 1024 * 1024];
            for chunk in 0..64 {
                big.read_exact(&mut buf).unwrap();
                assert_eq!(
                    buf, big_block,
                    "{label}: big64m.bin mismatch at MiB {chunk}"
                );
            }
            assert_eq!(big.read(&mut [0u8; 1]).unwrap(), 0);
        }

        unmount_path(&mnt, false).unwrap_or_else(|e| panic!("unmount({label}) read: {e}"));
        guard2.mount_point = None;
        detach_disk(&whole2, false, Duration::from_secs(8))
            .unwrap_or_else(|e| panic!("detach({label}) read: {e}"));
        guard2.whole_dev = None;
        run_fsck(&img);
        let _ = fs::remove_file(&img);
    }

    assert_no_attached_images(&dir);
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
fn r12_directory_named_assets_db_routes_cold_nfs() {
    let f = crate::fixture::Fixture::new("apfs-r12-assets-dir");
    let apfs_cache = f.host.directory.join("apfs-cache");
    let apfs_work = f.host.directory.join("apfs");
    let branch = BranchId::from_bytes(f.host.project.manifest.branch).unwrap();

    let svc_seed = start_apfs_service(
        &f.installed.opened.store,
        &f.owner,
        f.host.directory.join("mounts1"),
        apfs_cache.clone(),
        apfs_work.clone(),
        false,
    );
    let (g1, p1) = mount_ws(&svc_seed, branch, 214);
    fs::create_dir_all(p1.join("assets.db")).unwrap();
    fs::write(p1.join("assets.db/data.txt"), b"dir-not-sqlite\n").unwrap();
    fs::create_dir_all(p1.join("d0")).unwrap();
    fs::write(p1.join("d0/f0"), b"hello\n").unwrap();
    fs::write(p1.join("d0/payload.bin"), vec![0u8; 33 * 1024 * 1024]).unwrap();
    commit_ws(&svc_seed, g1.token.unwrap(), "dir-named-assets-db");
    unmount_ws(g1, true);
    drop(svc_seed);

    let _ = fs::remove_dir_all(apfs_cache.join("roots"));
    let svc_cold = start_apfs_service(
        &f.installed.opened.store,
        &f.owner,
        f.host.directory.join("mounts2"),
        apfs_cache.clone(),
        apfs_work.clone(),
        true,
    );
    let Reply::Bound { token, .. } = svc_cold
        .execute_control(&Request::Mount {
            workspace: WorkspaceId::from_authority([215; 32]).unwrap(),
            branch,
        })
        .unwrap()
        .reply
    else {
        panic!("expected Bound reply");
    };
    let _guard = MountGuard {
        service: &svc_cold,
        token: Some(token),
    };
    let attach_reply = svc_cold.execute_control(&Request::Attach(token));
    assert!(
        attach_reply.is_err(),
        "cold tree with directory /assets.db must take cold NFS (not APFS), got: {attach_reply:?}"
    );
    let left = attached_images_under(&f.host.directory);
    assert!(
        left.is_empty(),
        "directory /assets.db must not attach an APFS DiskImages2 image: {left:?}"
    );
    drop(_guard);
    drop(svc_cold);
    assert_no_attached_images(&f.host.directory);
    f.cleanup();
}

#[test]
fn r12_late_wal_past_first_64_root_entries_stays_on_apfs() {
    let f = crate::fixture::Fixture::new("apfs-r12-late-wal");
    let apfs_cache = f.host.directory.join("apfs-cache");
    let apfs_work = f.host.directory.join("apfs");
    let branch = BranchId::from_bytes(f.host.project.manifest.branch).unwrap();

    let svc_seed = start_apfs_service(
        &f.installed.opened.store,
        &f.owner,
        f.host.directory.join("mounts1"),
        apfs_cache.clone(),
        apfs_work.clone(),
        false,
    );
    let (g1, p1) = mount_ws(&svc_seed, branch, 216);
    for i in 1..=80usize {
        fs::create_dir(p1.join(format!("a{i:02}"))).unwrap();
    }
    let sql1 = Command::new("/usr/bin/sqlite3")
        .arg("-bail")
        .arg(p1.join("z.db"))
        .arg("PRAGMA journal_mode=WAL; CREATE TABLE item(value); INSERT INTO item VALUES (7); SELECT value FROM item;")
        .output()
        .unwrap();
    assert!(
        sql1.status.success(),
        "seed WAL failed: {}",
        String::from_utf8_lossy(&sql1.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&sql1.stdout), "wal\n7\n");
    commit_ws(&svc_seed, g1.token.unwrap(), "late-wal");
    unmount_ws(g1, true);
    drop(svc_seed);

    let _ = fs::remove_dir_all(apfs_cache.join("roots"));
    let svc_cold = start_apfs_service(
        &f.installed.opened.store,
        &f.owner,
        f.host.directory.join("mounts2"),
        apfs_cache.clone(),
        apfs_work.clone(),
        true,
    );
    let (g2, p2) = mount_ws(&svc_cold, branch, 217);
    assert!(
        mount_fstype(&p2).contains("(apfs,"),
        "late top-level z.db past 80 dirs must stay on apfs, got: {}",
        mount_fstype(&p2)
    );
    let sql2 = Command::new("/usr/bin/sqlite3")
        .arg("-bail")
        .arg(p2.join("z.db"))
        .arg("PRAGMA journal_mode=WAL; SELECT value FROM item;")
        .output()
        .unwrap();
    assert!(
        sql2.status.success(),
        "remount WAL query failed: {}",
        String::from_utf8_lossy(&sql2.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&sql2.stdout), "wal\n7\n");
    unmount_ws(g2, true);
    drop(svc_cold);
    assert_no_attached_images(&f.host.directory);
    f.cleanup();
}

#[test]
fn r12_subdir_wal_new_commit_first_mount_stays_on_apfs() {
    let f = crate::fixture::Fixture::new("apfs-r12-subdir-wal");
    let apfs_cache = f.host.directory.join("apfs-cache");
    let apfs_work = f.host.directory.join("apfs");
    let branch = BranchId::from_bytes(f.host.project.manifest.branch).unwrap();

    let svc_seed = start_apfs_service(
        &f.installed.opened.store,
        &f.owner,
        f.host.directory.join("mounts1"),
        apfs_cache.clone(),
        apfs_work.clone(),
        false,
    );
    let (g1, p1) = mount_ws(&svc_seed, branch, 218);
    assert!(
        mount_fstype(&p1).contains("(apfs,"),
        "seed mount must be apfs: {}",
        mount_fstype(&p1)
    );
    fs::create_dir_all(p1.join("stab_c30")).unwrap();
    fs::create_dir_all(p1.join("sub")).unwrap();
    fs::write(p1.join("sub/note.txt"), b"hello\n").unwrap();
    let sql1 = Command::new("/usr/bin/sqlite3")
        .arg("-bail")
        .arg(p1.join("stab_c30/wal.db"))
        .arg("PRAGMA journal_mode=WAL; CREATE TABLE kv(k INTEGER PRIMARY KEY, v INTEGER); INSERT INTO kv VALUES (1, 400), (2, 600); SELECT count(*), coalesce(sum(v), 0) FROM kv;")
        .output()
        .unwrap();
    assert!(
        sql1.status.success(),
        "seed subdir WAL failed: {}",
        String::from_utf8_lossy(&sql1.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&sql1.stdout), "wal\n2|1000\n");
    commit_ws(&svc_seed, g1.token.unwrap(), "subdir-wal");
    unmount_ws(g1, false);
    drop(svc_seed);

    let _ = fs::remove_dir_all(apfs_cache.join("roots"));
    let mounts2 = f.host.directory.join("mounts2");
    fs::create_dir_all(&mounts2).unwrap();
    let uid = nix::unistd::getuid().as_raw();
    let gid = nix::unistd::getgid().as_raw();
    let mut cfg = ExportServingConfig::new(mounts2, uid, gid, Mounter::host());
    cfg.enable_apfs(apfs_cache, apfs_work);
    enable_cold_nfs(&mut cfg);
    let svc_cold = Service::with_export(
        f.installed.opened.store.clone(),
        &f.owner,
        Arc::new(ExportServing::start(cfg)),
    );

    let (g2, p2) = mount_ws(&svc_cold, branch, 219);
    let sql2 = Command::new("/usr/bin/sqlite3")
        .arg("-bail")
        .arg(p2.join("stab_c30/wal.db"))
        .arg("PRAGMA journal_mode=WAL; SELECT count(*), coalesce(sum(v), 0) FROM kv;")
        .output()
        .unwrap();
    let fstype = mount_fstype(&p2);
    assert!(
        sql2.status.success(),
        "first mount of new commit with subdir WAL failed on {fstype}: stdout={:?} stderr={:?}",
        String::from_utf8_lossy(&sql2.stdout),
        String::from_utf8_lossy(&sql2.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&sql2.stdout), "wal\n2|1000\n");
    assert!(
        fstype.contains("(apfs,"),
        "first mount of new commit with subdir WAL must stay on apfs, got: {fstype}"
    );
    unmount_ws(g2, true);
    drop(svc_cold);
    assert_no_attached_images(&f.host.directory);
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

#[test]
fn r12_large_unseen_root_cold_nfs_then_primed_lazy_apfs() {
    use std::io::{Read, Write};

    let f = crate::fixture::Fixture::new("apfs-r12-large-cold-nfs");
    let apfs_cache = f.host.directory.join("apfs-cache");
    let apfs_work = f.host.directory.join("apfs");
    let branch = BranchId::from_bytes(f.host.project.manifest.branch).unwrap();

    // Seed a multi-directory root > LOCAL_SYNTH_MAX_BYTES (180 MiB > 160 MiB).
    let svc_seed = start_apfs_service(
        &f.installed.opened.store,
        &f.owner,
        f.host.directory.join("mounts1"),
        apfs_cache.clone(),
        apfs_work.clone(),
        false,
    );
    let (g1, p1) = mount_ws(&svc_seed, branch, 220);
    fs::create_dir_all(p1.join("sub")).unwrap();
    for (name, byte) in [("big0.bin", b'A'), ("big1.bin", b'B'), ("big2.bin", b'C')] {
        let chunk = vec![byte; 1024 * 1024];
        let mut out = fs::File::create(p1.join("sub").join(name)).unwrap();
        for _ in 0..60 {
            out.write_all(&chunk).unwrap();
        }
    }
    fs::write(p1.join("sub/note.txt"), b"hello-large\n").unwrap();
    commit_ws(&svc_seed, g1.token.unwrap(), "seed-180mib");
    unmount_ws(g1, true);
    drop(svc_seed);

    let _ = fs::remove_dir_all(apfs_cache.join("roots"));

    // 1. Cold unseen > 160 MiB root must route to cold NFS with zero APFS attach.
    let svc_fail_nfs = start_apfs_service(
        &f.installed.opened.store,
        &f.owner,
        f.host.directory.join("mounts2"),
        apfs_cache.clone(),
        apfs_work.clone(),
        true,
    );
    let Reply::Bound { token, .. } = svc_fail_nfs
        .execute_control(&Request::Mount {
            workspace: WorkspaceId::from_authority([221; 32]).unwrap(),
            branch,
        })
        .unwrap()
        .reply
    else {
        panic!("expected Bound reply");
    };
    let _guard = MountGuard {
        service: &svc_fail_nfs,
        token: Some(token),
    };
    let attach_reply = svc_fail_nfs.execute_control(&Request::Attach(token));
    assert!(
        attach_reply.is_err(),
        "cold unseen > 160 MiB root must take cold NFS (not APFSX), got: {attach_reply:?}"
    );
    assert!(
        attached_images_under(&f.host.directory).is_empty(),
        "cold unseen > 160 MiB root must not attach an APFS DiskImages2 image"
    );
    drop(_guard);
    drop(svc_fail_nfs);

    // 2. Sustained cold mount primes PrimedLazy in background; 2nd mount in the
    //    same daemon attaches APFSX Lazy HTTP and reads payloads cleanly.
    let svc_prime = start_apfs_service_with_helper(
        &f.installed.opened.store,
        &f.owner,
        f.host.directory.join("mounts3"),
        apfs_cache,
        apfs_work,
        true,
        true,
    );
    let (g_nfs, p_nfs) = mount_ws(&svc_prime, branch, 222);
    assert!(
        !mount_fstype(&p_nfs).contains("(apfs,"),
        "first sustained mount of unseen > 160 MiB root must stay on cold NFS, got: {}",
        mount_fstype(&p_nfs)
    );
    assert!(
        attached_images_under(&f.host.directory).is_empty(),
        "first sustained mount of unseen > 160 MiB root must not attach an APFS image"
    );
    std::thread::sleep(Duration::from_millis(800));

    let (g_apfs, p_apfs) = mount_ws(&svc_prime, branch, 223);
    assert!(
        mount_fstype(&p_apfs).contains("(apfs,"),
        "second mount after priming must attach APFSX Lazy HTTP, got: {}",
        mount_fstype(&p_apfs)
    );
    assert_eq!(
        fs::read(p_apfs.join("sub/note.txt")).unwrap(),
        b"hello-large\n"
    );
    for (name, byte) in [("big0.bin", b'A'), ("big1.bin", b'B'), ("big2.bin", b'C')] {
        let path = p_apfs.join("sub").join(name);
        assert_eq!(fs::metadata(&path).unwrap().len(), 60 * 1024 * 1024);
        let mut head = [0u8; 4096];
        fs::File::open(&path)
            .unwrap()
            .read_exact(&mut head)
            .unwrap();
        assert!(head.iter().all(|&b| b == byte), "{name} head mismatch");
    }
    unmount_ws(g_apfs, true);
    unmount_ws(g_nfs, true);
    drop(svc_prime);
    assert_no_attached_images(&f.host.directory);
    f.cleanup();
}

fn timing_root_names(rec: Recording) -> Vec<String> {
    rec.finish()
        .iter()
        .filter_map(|r| r.root().map(|n| n.name().to_owned()))
        .collect()
}

fn count_manifest_has_wal_scans(rec: Recording) -> usize {
    timing_root_names(rec)
        .iter()
        .filter(|name| name.as_str() == "apfs.manifest_has_wal")
        .count()
}

fn count_wal_roots_syncs(rec: Recording) -> usize {
    timing_root_names(rec)
        .iter()
        .filter(|name| name.as_str() == "apfs.wal_roots_sync")
        .count()
}

fn wal_root_names(dir: &Path) -> HashSet<String> {
    fs::read_dir(dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .collect()
}

#[test]
fn r12_subdir_wal_incremental_commits_skip_full_manifest_scan() {
    let f = crate::fixture::Fixture::new("apfs-r12-wal-inc");
    let apfs_cache = f.host.directory.join("apfs-cache");
    let apfs_work = f.host.directory.join("apfs");
    let branch = BranchId::from_bytes(f.host.project.manifest.branch).unwrap();
    let svc_seed = start_apfs_service(
        &f.installed.opened.store,
        &f.owner,
        f.host.directory.join("mounts1"),
        apfs_cache.clone(),
        apfs_work.clone(),
        false,
    );
    let (g1, p1) = mount_ws(&svc_seed, branch, 224);
    fs::create_dir_all(p1.join("sub")).unwrap();
    fs::write(p1.join("sub/note.txt"), b"plain\n").unwrap();
    let rec0 = Recording::start();
    commit_ws(&svc_seed, g1.token.unwrap(), "seed-plain");
    assert_eq!(count_manifest_has_wal_scans(rec0), 1);

    fs::create_dir_all(p1.join("stab_c30")).unwrap();
    let sql1 = Command::new("/usr/bin/sqlite3")
        .arg("-bail")
        .arg(p1.join("stab_c30/wal.db"))
        .arg("PRAGMA journal_mode=WAL; CREATE TABLE kv(k INT PRIMARY KEY, v INT); INSERT INTO kv VALUES (1, 7);")
        .output()
        .unwrap();
    assert!(
        sql1.status.success(),
        "{}",
        String::from_utf8_lossy(&sql1.stderr)
    );
    commit_ws(&svc_seed, g1.token.unwrap(), "add-wal");
    let rec_inc = Recording::start();
    for i in 0..10 {
        fs::write(p1.join("sub/note.txt"), format!("tick-{i}\n")).unwrap();
        commit_ws(&svc_seed, g1.token.unwrap(), "inc");
    }
    assert_eq!(count_manifest_has_wal_scans(rec_inc), 0);
    unmount_ws(g1, false);
    drop(svc_seed);

    let _ = fs::remove_dir_all(apfs_cache.join("roots"));
    let svc_cold = start_apfs_service(
        &f.installed.opened.store,
        &f.owner,
        f.host.directory.join("mounts2"),
        apfs_cache.clone(),
        apfs_work,
        true,
    );
    let (g2, p2) = mount_ws(&svc_cold, branch, 225);
    assert!(mount_fstype(&p2).contains("(apfs,"));
    let sql2 = Command::new("/usr/bin/sqlite3")
        .arg("-bail")
        .arg(p2.join("stab_c30/wal.db"))
        .arg("PRAGMA journal_mode=WAL; SELECT count(*), sum(v) FROM kv;")
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&sql2.stdout), "wal\n1|7\n");
    let rec_rm = Recording::start();
    fs::remove_dir_all(p2.join("stab_c30")).unwrap();
    commit_ws(&svc_cold, g2.token.unwrap(), "rm-wal");
    assert_eq!(count_manifest_has_wal_scans(rec_rm), 1);
    let before = wal_root_names(&apfs_cache.join("wal-roots"));
    let rec_after = Recording::start();
    fs::write(p2.join("sub/note.txt"), b"no-wal\n").unwrap();
    commit_ws(&svc_cold, g2.token.unwrap(), "post-rm");
    assert_eq!(count_manifest_has_wal_scans(rec_after), 0);
    assert_eq!(wal_root_names(&apfs_cache.join("wal-roots")), before);
    unmount_ws(g2, true);
    drop(svc_cold);
    f.cleanup();
}

#[test]
fn r12_wal_roots_bounded_lru_and_cache_consistency() {
    let f = crate::fixture::Fixture::new("apfs-r12-wal-lru");
    let apfs_cache = f.host.directory.join("apfs-cache");
    let apfs_work = f.host.directory.join("apfs");
    let wal_dir = apfs_cache.join("wal-roots");
    let branch = BranchId::from_bytes(f.host.project.manifest.branch).unwrap();
    let stack = LayerStackId::from_bytes(f.host.project.manifest.stack).unwrap();
    let svc_seed = start_apfs_service(
        &f.installed.opened.store,
        &f.owner,
        f.host.directory.join("mounts0"),
        apfs_cache.clone(),
        apfs_work.clone(),
        false,
    );
    let (g0, p0) = mount_ws(&svc_seed, branch, 226);
    fs::create_dir_all(p0.join("stab_c30")).unwrap();
    fs::create_dir_all(p0.join("sub")).unwrap();
    fs::write(p0.join("sub/note.txt"), b"v1\n").unwrap();
    let sql = Command::new("/usr/bin/sqlite3")
        .arg("-bail")
        .arg(p0.join("stab_c30/wal.db"))
        .arg("PRAGMA journal_mode=WAL; CREATE TABLE kv(k INT PRIMARY KEY); INSERT INTO kv VALUES (1);")
        .output()
        .unwrap();
    assert!(
        sql.status.success(),
        "{}",
        String::from_utf8_lossy(&sql.stderr)
    );
    commit_ws(&svc_seed, g0.token.unwrap(), "c1");
    unmount_ws(g0, true);
    drop(svc_seed);
    let _ = fs::remove_dir_all(apfs_cache.join("roots"));

    let s1 = wal_root_names(&wal_dir);
    assert_eq!(s1.len(), 1);
    let k1 = s1.iter().next().unwrap().clone();

    let svc = start_apfs_service_with_helper(
        &f.installed.opened.store,
        &f.owner,
        f.host.directory.join("mounts1"),
        apfs_cache.clone(),
        apfs_work,
        true,
        true,
    );
    let (g1, p1) = mount_ws(&svc, branch, 231);
    assert!(mount_fstype(&p1).contains("(apfs,"));
    fs::write(p1.join("sub/note.txt"), b"v2\n").unwrap();
    let c2 = commit_ws_id(&svc, g1.token.unwrap(), "c2");
    let s2 = wal_root_names(&wal_dir);
    let k2 = s2.difference(&s1).next().unwrap().clone();
    let b_keep = BranchId::from_authority([227; 16]);
    f.installed
        .opened
        .store
        .history()
        .fork(&ForkRequest {
            stack,
            branch: b_keep,
            name: HistoryName::new("keep-wal").unwrap(),
            source: ForkSource::Commit { branch, commit: c2 },
        })
        .unwrap();
    for i in 3..=256 {
        fs::write(p1.join("sub/note.txt"), format!("v{i}\n")).unwrap();
        commit_ws(&svc, g1.token.unwrap(), "fill");
    }
    assert_eq!(wal_root_names(&wal_dir).len(), 256);
    unmount_ws(g1, true);
    let _ = fs::remove_dir_all(apfs_cache.join("roots"));

    let (g_keep, p_keep) = mount_ws(&svc, b_keep, 228);
    assert!(mount_fstype(&p_keep).contains("(apfs,"));
    unmount_ws(g_keep, true);

    let (g2, p2) = mount_ws(&svc, branch, 229);
    for i in 257..=258 {
        fs::write(p2.join("sub/note.txt"), format!("v{i}\n")).unwrap();
        commit_ws(&svc, g2.token.unwrap(), "overflow");
    }
    unmount_ws(g2, true);
    let final_names = wal_root_names(&wal_dir);
    assert_eq!(final_names.len(), 256);
    assert!(
        !final_names.contains(&k1),
        "oldest untouched marker k1 must evict"
    );
    assert!(
        final_names.contains(&k2),
        "recently mounted marker k2 must stay"
    );

    let _ = fs::remove_dir_all(&wal_dir);
    let _ = fs::remove_dir_all(apfs_cache.join("roots"));
    let (g_cleared, p_cleared) = mount_ws(&svc, b_keep, 230);
    assert!(mount_fstype(&p_cleared).contains("(apfs,"));
    assert!(wal_root_names(&wal_dir).is_empty());
    unmount_ws(g_cleared, true);
    drop(svc);
    f.cleanup();
}

#[test]
fn r12_active_wal_root_survives_overflow() {
    let f = crate::fixture::Fixture::new("apfs-r12-wal-active-lru");
    let apfs_cache = f.host.directory.join("apfs-cache");
    let apfs_work = f.host.directory.join("apfs");
    let wal_dir = apfs_cache.join("wal-roots");
    let branch = BranchId::from_bytes(f.host.project.manifest.branch).unwrap();
    let stack = LayerStackId::from_bytes(f.host.project.manifest.stack).unwrap();
    let svc_seed = start_apfs_service(
        &f.installed.opened.store,
        &f.owner,
        f.host.directory.join("mounts0"),
        apfs_cache.clone(),
        apfs_work.clone(),
        false,
    );
    let (g0, p0) = mount_ws(&svc_seed, branch, 234);
    fs::create_dir_all(p0.join("stab_c30")).unwrap();
    fs::create_dir_all(p0.join("sub")).unwrap();
    fs::write(p0.join("sub/note.txt"), b"v1\n").unwrap();
    let sql = Command::new("/usr/bin/sqlite3")
        .arg("-bail")
        .arg(p0.join("stab_c30/wal.db"))
        .arg("PRAGMA journal_mode=WAL; CREATE TABLE kv(k INT PRIMARY KEY); INSERT INTO kv VALUES (1);")
        .output()
        .unwrap();
    assert!(
        sql.status.success(),
        "{}",
        String::from_utf8_lossy(&sql.stderr)
    );
    commit_ws(&svc_seed, g0.token.unwrap(), "c1");
    unmount_ws(g0, true);
    drop(svc_seed);
    let _ = fs::remove_dir_all(apfs_cache.join("roots"));

    let s1 = wal_root_names(&wal_dir);
    assert_eq!(s1.len(), 1);
    let svc = start_apfs_service_with_helper(
        &f.installed.opened.store,
        &f.owner,
        f.host.directory.join("mounts1"),
        apfs_cache.clone(),
        apfs_work,
        true,
        true,
    );
    let (g1, p1) = mount_ws(&svc, branch, 235);
    assert!(mount_fstype(&p1).contains("(apfs,"));
    fs::write(p1.join("sub/note.txt"), b"v2\n").unwrap();
    let c2 = commit_ws_id(&svc, g1.token.unwrap(), "c2");
    let s2 = wal_root_names(&wal_dir);
    let k2 = s2.difference(&s1).next().unwrap().clone();
    let b_keep = BranchId::from_authority([236; 16]);
    f.installed
        .opened
        .store
        .history()
        .fork(&ForkRequest {
            stack,
            branch: b_keep,
            name: HistoryName::new("active-wal").unwrap(),
            source: ForkSource::Commit { branch, commit: c2 },
        })
        .unwrap();
    for i in 3..=256 {
        fs::write(p1.join("sub/note.txt"), format!("v{i}\n")).unwrap();
        commit_ws(&svc, g1.token.unwrap(), "fill");
    }
    assert_eq!(wal_root_names(&wal_dir).len(), 256);
    unmount_ws(g1, true);
    let _ = fs::remove_dir_all(apfs_cache.join("roots"));

    let (g_keep, p_keep) = mount_ws(&svc, b_keep, 237);
    assert!(mount_fstype(&p_keep).contains("(apfs,"));
    let (g2, p2) = mount_ws(&svc, branch, 238);
    let mut overflow_syncs = 0usize;
    for i in 257..=512 {
        fs::write(p2.join("sub/note.txt"), format!("v{i}\n")).unwrap();
        let rec = Recording::start();
        commit_ws(&svc, g2.token.unwrap(), "overflow-active");
        overflow_syncs += count_wal_roots_syncs(rec);
    }
    unmount_ws(g2, true);
    let final_names = wal_root_names(&wal_dir);
    assert!(
        final_names.contains(&k2),
        "the still-mounted WAL root must remain marked; marker count={}",
        final_names.len()
    );
    assert_eq!(final_names.len(), 256);
    assert_eq!(
        overflow_syncs, 0,
        "steady-state WAL overflow commits must not rescan wal-roots/"
    );
    unmount_ws(g_keep, true);
    let _ = fs::remove_dir_all(apfs_cache.join("roots"));

    let (g_re, p_re) = mount_ws(&svc, b_keep, 239);
    assert!(mount_fstype(&p_re).contains("(apfs,"));
    let sql_re = Command::new("/usr/bin/sqlite3")
        .arg("-bail")
        .arg(p_re.join("stab_c30/wal.db"))
        .arg("PRAGMA journal_mode=WAL; SELECT count(*) FROM kv;")
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&sql_re.stdout), "wal\n1\n");
    unmount_ws(g_re, true);

    let victim = final_names
        .iter()
        .find(|name| *name != &k2)
        .unwrap()
        .clone();
    fs::remove_file(wal_dir.join(&victim)).unwrap();
    assert_eq!(wal_root_names(&wal_dir).len(), 255);
    let (g3, p3) = mount_ws(&svc, branch, 240);
    fs::write(p3.join("sub/note.txt"), b"v513\n").unwrap();
    let rec_resync = Recording::start();
    commit_ws(&svc, g3.token.unwrap(), "post-external-rm-1");
    assert_eq!(count_wal_roots_syncs(rec_resync), 1);
    assert_eq!(wal_root_names(&wal_dir).len(), 256);
    fs::write(p3.join("sub/note.txt"), b"v514\n").unwrap();
    let rec_steady = Recording::start();
    commit_ws(&svc, g3.token.unwrap(), "post-external-rm-2");
    assert_eq!(count_wal_roots_syncs(rec_steady), 0);
    assert_eq!(wal_root_names(&wal_dir).len(), 256);
    unmount_ws(g3, true);
    drop(svc);
    f.cleanup();
}

#[test]
fn r12_subdir_first_delta_scans_manifest_outside_state_lock() {
    use std::os::unix::fs::PermissionsExt;

    let f = crate::fixture::Fixture::new("apfs-r12-wal-init-unlock");
    let apfs_cache = f.host.directory.join("apfs-cache");
    let apfs_work = f.host.directory.join("apfs");
    let branch = BranchId::from_bytes(f.host.project.manifest.branch).unwrap();
    let svc = start_apfs_service(
        &f.installed.opened.store,
        &f.owner,
        f.host.directory.join("mounts"),
        apfs_cache,
        apfs_work,
        false,
    );

    let (g0, p0) = mount_ws(&svc, branch, 241);
    fs::create_dir_all(p0.join("sub")).unwrap();
    fs::write(p0.join("sub/note.txt"), b"v0\n").unwrap();
    commit_ws(&svc, g0.token.unwrap(), "seed");
    unmount_ws(g0, true);

    let (g1, p1) = mount_ws(&svc, branch, 242);
    fs::write(p1.join("sub/note.txt"), b"v1\n").unwrap();
    let rec1 = Recording::start();
    commit_ws(&svc, g1.token.unwrap(), "first-subdir-delta");
    let roots1 = timing_root_names(rec1);
    let scan1 = roots1
        .iter()
        .position(|n| n == "apfs.manifest_has_wal")
        .unwrap_or_else(|| panic!("expected init manifest scan, got {roots1:?}"));
    let commit1 = roots1
        .iter()
        .position(|n| n == "commit")
        .unwrap_or_else(|| panic!("expected commit timing root, got {roots1:?}"));
    assert!(
        scan1 < commit1,
        "first subdir Delta must scan manifest outside state lock before commit_direct; roots={roots1:?}"
    );
    assert_eq!(
        roots1
            .iter()
            .filter(|n| n.as_str() == "apfs.manifest_has_wal")
            .count(),
        1
    );
    unmount_ws(g1, true);

    let (g2, p2) = mount_ws(&svc, branch, 243);
    let secret = p2.join("unreadable.txt");
    fs::write(&secret, b"secret\n").unwrap();
    fs::set_permissions(&secret, fs::Permissions::from_mode(0o200)).unwrap();
    let rec2 = Recording::start();
    commit_ws(&svc, g2.token.unwrap(), "first-toggled-delta");
    let roots2 = timing_root_names(rec2);
    let scan2 = roots2
        .iter()
        .position(|n| n == "apfs.manifest_has_wal")
        .unwrap_or_else(|| panic!("expected init manifest scan, got {roots2:?}"));
    let commit2 = roots2
        .iter()
        .position(|n| n == "commit")
        .unwrap_or_else(|| panic!("expected commit timing root, got {roots2:?}"));
    assert!(
        scan2 < commit2,
        "first toggled-file Delta must scan manifest outside state lock before commit_direct; roots={roots2:?}"
    );
    assert_eq!(
        roots2
            .iter()
            .filter(|n| n.as_str() == "apfs.manifest_has_wal")
            .count(),
        1
    );
    unmount_ws(g2, true);

    let (g3, p3) = mount_ws(&svc, branch, 244);
    fs::create_dir_all(p3.join("stab_c30")).unwrap();
    let sql = Command::new("/usr/bin/sqlite3")
        .arg("-bail")
        .arg(p3.join("stab_c30/wal.db"))
        .arg("PRAGMA journal_mode=WAL; CREATE TABLE kv(k INT PRIMARY KEY); INSERT INTO kv VALUES (1);")
        .output()
        .unwrap();
    assert!(
        sql.status.success(),
        "{}",
        String::from_utf8_lossy(&sql.stderr)
    );
    let rec3 = Recording::start();
    commit_ws(&svc, g3.token.unwrap(), "first-wal-delta");
    let roots3 = timing_root_names(rec3);
    assert_eq!(
        roots3
            .iter()
            .filter(|n| n.as_str() == "apfs.manifest_has_wal")
            .count(),
        0,
        "first Delta that itself adds WAL must skip full manifest scan; roots={roots3:?}"
    );
    unmount_ws(g3, true);
    drop(svc);
    f.cleanup();
}

#[test]
fn macopt05_default_virtual_capacity_64g_and_sparse_footprint() {
    use std::os::unix::fs::MetadataExt;
    use std::time::Instant;

    const GIB: u64 = 1024 * 1024 * 1024;
    const MIN_64G_BYTES: u64 = 60 * GIB;
    const MAX_SPARSE_DELTA_BYTES: u64 = 4 * 1024 * 1024;

    let f = crate::fixture::Fixture::new("apfs-macopt05-vsize");
    let apfs_cache = f.host.directory.join("apfs-cache");
    let apfs_work = f.host.directory.join("apfs");
    let branch = BranchId::from_bytes(f.host.project.manifest.branch).unwrap();

    // 1. Blank 16 GiB vs 64 GiB templates in this process: 64 GiB / 16 KiB passes
    //    `fsck_apfs -n` and physical metadata overhead stays <= 4 MiB.
    let tpl_16g_16k = f.host.directory.join("tpl-16g-16k.raw");
    let tpl_64g_16k = f.host.directory.join("tpl-64g-16k.raw");
    let tpl_16g_4k = f.host.directory.join("tpl-16g-4k.raw");
    let tpl_64g_4k = f.host.directory.join("tpl-64g-4k.raw");
    write_blank_apfsx_template(&tpl_16g_16k, 16_384, 16 * GIB).unwrap();
    write_blank_apfsx_template(&tpl_64g_16k, 16_384, 64 * GIB).unwrap();
    write_blank_apfsx_template(&tpl_16g_4k, 4_096, 16 * GIB).unwrap();
    write_blank_apfsx_template(&tpl_64g_4k, 4_096, 64 * GIB).unwrap();
    run_fsck(&tpl_64g_16k);
    let tpl_16g_16k_phys = fs::metadata(&tpl_16g_16k).unwrap().blocks() * 512;
    let tpl_64g_16k_phys = fs::metadata(&tpl_64g_16k).unwrap().blocks() * 512;
    let tpl_16g_4k_phys = fs::metadata(&tpl_16g_4k).unwrap().blocks() * 512;
    let tpl_64g_4k_phys = fs::metadata(&tpl_64g_4k).unwrap().blocks() * 512;
    let tpl_16k_delta = tpl_64g_16k_phys.saturating_sub(tpl_16g_16k_phys);
    let tpl_4k_delta = tpl_64g_4k_phys.saturating_sub(tpl_16g_4k_phys);
    assert!(
        tpl_16k_delta <= MAX_SPARSE_DELTA_BYTES,
        "64 GiB / 16 KiB blank template delta {tpl_16k_delta} B exceeded 4 MiB \
         (16g={tpl_16g_16k_phys}, 64g={tpl_64g_16k_phys})"
    );
    assert!(
        tpl_4k_delta <= MAX_SPARSE_DELTA_BYTES,
        "64 GiB / 4 KiB blank template delta {tpl_4k_delta} B exceeded 4 MiB \
         (16g={tpl_16g_4k_phys}, 64g={tpl_64g_4k_phys})"
    );

    let attach_16g_baseline = |label: &str, populate: &dyn Fn(&Path)| -> u64 {
        let img = f.host.directory.join(format!("ref-{label}-16g.raw"));
        let mnt = f.host.directory.join(format!("ref-mnt-{label}"));
        fs::create_dir_all(&mnt).unwrap();
        let _ = fs::remove_file(&img);
        layerfs_os::process::clonefile(&tpl_16g_16k, &img).unwrap();
        let (whole, vol_opt) = di2_attach(img.to_str().unwrap(), None, true).unwrap();
        let vol = vol_opt.unwrap_or_else(|| panic!("no APFS volume for 16g baseline {label}"));
        let mut guard = RawAttachGuard {
            mount_point: None,
            whole_dev: Some(whole.clone()),
        };
        mount_apfs_volume(&vol, &mnt, true, true).unwrap();
        guard.mount_point = Some(mnt.clone());
        populate(&mnt);
        unmount_path(&mnt, false).unwrap();
        guard.mount_point = None;
        detach_disk(&whole, false, Duration::from_secs(8)).unwrap();
        guard.whole_dev = None;
        let phys = fs::metadata(&img).unwrap().blocks() * 512;
        let _ = fs::remove_file(&img);
        phys
    };
    let empty_16g_phys = attach_16g_baseline("empty", &|_| {});
    let tiny_16g_phys = attach_16g_baseline("tiny", &|mnt| {
        fs::write(mnt.join("a.txt"), b"tiny-a\n").unwrap();
        fs::write(mnt.join("b.txt"), b"tiny-b\n").unwrap();
    });

    let svc = start_apfs_service(
        &f.installed.opened.store,
        &f.owner,
        f.host.directory.join("mounts"),
        apfs_cache.clone(),
        apfs_work.clone(),
        false,
    );

    let vol_total_bytes = |mnt: &Path| -> u64 {
        let st = nix::sys::statvfs::statvfs(mnt).unwrap();
        u64::from(st.blocks()).saturating_mul(st.fragment_size())
    };
    let raw_phys_sum = |dir: &Path| -> u64 {
        fs::read_dir(dir)
            .ok()
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("raw"))
            .map(|e| e.metadata().map(|m| m.blocks() * 512).unwrap_or(0))
            .sum()
    };

    // 2. Empty root (0 entries -> 16 KiB pool).
    let (g_seed, p_seed) = mount_ws(&svc, branch, 245);
    for e in fs::read_dir(&p_seed).unwrap().filter_map(Result::ok) {
        let path = e.path();
        if path.is_dir() {
            fs::remove_dir_all(path).unwrap();
        } else {
            fs::remove_file(path).unwrap();
        }
    }
    commit_ws(&svc, g_seed.token.unwrap(), "empty");
    unmount_ws(g_seed, true);

    let t_empty = Instant::now();
    let (ge, pe) = mount_ws(&svc, branch, 246);
    let empty_attach_ms = t_empty.elapsed().as_secs_f64() * 1000.0;
    let empty_bytes = vol_total_bytes(&pe);
    let empty_phys = raw_phys_sum(&apfs_work);
    fs::write(pe.join("a.txt"), b"tiny-a\n").unwrap();
    fs::write(pe.join("b.txt"), b"tiny-b\n").unwrap();
    commit_ws(&svc, ge.token.unwrap(), "tiny2");
    unmount_ws(ge, true);

    // 3. Tiny16k root (2 flat files, <= 1 MiB -> template-16k.raw) on a clean
    //    `apfs_work` so `pool-1.raw` from Empty does not inflate `tiny_phys`.
    drop(svc);
    let _ = fs::remove_dir_all(apfs_cache.join("roots"));
    let _ = fs::remove_dir_all(&apfs_work);
    let svc_tiny = start_apfs_service(
        &f.installed.opened.store,
        &f.owner,
        f.host.directory.join("mounts-tiny"),
        apfs_cache.clone(),
        apfs_work.clone(),
        false,
    );
    let t_tiny = Instant::now();
    let (gt, pt) = mount_ws(&svc_tiny, branch, 247);
    let tiny_attach_ms = t_tiny.elapsed().as_secs_f64() * 1000.0;
    let tiny_bytes = vol_total_bytes(&pt);
    let tiny_phys = raw_phys_sum(&apfs_work);
    for d in 0..10usize {
        let sub = pt.join(format!("d{d}"));
        fs::create_dir_all(&sub).unwrap();
        for i in 0..100usize {
            fs::write(sub.join(format!("f{i:02}.txt")), format!("v-{d}-{i}\n")).unwrap();
        }
    }
    commit_ws(&svc_tiny, gt.token.unwrap(), "gen-1k");
    unmount_ws(gt, true);

    // 4. General 1k-file root cold attach (clear roots + park by starting fresh service).
    drop(svc_tiny);
    let _ = fs::remove_dir_all(apfs_cache.join("roots"));
    let _ = fs::remove_dir_all(&apfs_work);
    let svc2 = start_apfs_service(
        &f.installed.opened.store,
        &f.owner,
        f.host.directory.join("mounts2"),
        apfs_cache.clone(),
        apfs_work.clone(),
        false,
    );
    let t_gen = Instant::now();
    let (gg, pg) = mount_ws(&svc2, branch, 248);
    let gen_attach_ms = t_gen.elapsed().as_secs_f64() * 1000.0;
    let gen_bytes = vol_total_bytes(&pg);
    let gen_phys = raw_phys_sum(&apfs_work);
    unmount_ws(gg, true);
    drop(svc2);

    // 5. Same-process 16 GiB General 1k workspace baseline (using seeded 16 GiB `template.raw`).
    let cache_16g = f.host.directory.join("apfs-cache-16g");
    let work_16g = f.host.directory.join("apfs-16g");
    fs::create_dir_all(&cache_16g).unwrap();
    layerfs_os::process::clonefile(&tpl_16g_4k, &cache_16g.join("template.raw")).unwrap();
    let svc16 = start_apfs_service(
        &f.installed.opened.store,
        &f.owner,
        f.host.directory.join("mounts16"),
        cache_16g,
        work_16g.clone(),
        false,
    );
    let (gg16, pg16) = mount_ws(&svc16, branch, 249);
    let gen_16g_bytes = vol_total_bytes(&pg16);
    let gen_16g_phys = raw_phys_sum(&work_16g);
    unmount_ws(gg16, true);
    drop(svc16);

    let empty_delta = empty_phys.saturating_sub(empty_16g_phys);
    let tiny_delta = tiny_phys.saturating_sub(tiny_16g_phys);
    let gen_delta = gen_phys.saturating_sub(gen_16g_phys);

    println!(
        "MACOPT05_METRICS empty_bytes={empty_bytes} empty_phys={empty_phys} empty_16g_phys={empty_16g_phys} empty_delta={empty_delta} empty_ms={empty_attach_ms:.2} \
         tiny_bytes={tiny_bytes} tiny_phys={tiny_phys} tiny_16g_phys={tiny_16g_phys} tiny_delta={tiny_delta} tiny_ms={tiny_attach_ms:.2} \
         gen_bytes={gen_bytes} gen_phys={gen_phys} gen_16g_bytes={gen_16g_bytes} gen_16g_phys={gen_16g_phys} gen_delta={gen_delta} gen_ms={gen_attach_ms:.2} \
         tpl_16k_16g={tpl_16g_16k_phys} tpl_16k_64g={tpl_64g_16k_phys} tpl_16k_delta={tpl_16k_delta} \
         tpl_4k_16g={tpl_16g_4k_phys} tpl_4k_64g={tpl_64g_4k_phys} tpl_4k_delta={tpl_4k_delta}"
    );

    assert!(
        empty_bytes >= MIN_64G_BYTES,
        "Empty workspace virtual size must be ~64 GiB, got {empty_bytes}"
    );
    assert!(
        tiny_bytes >= MIN_64G_BYTES,
        "Tiny16k workspace virtual size must be ~64 GiB, got {tiny_bytes}"
    );
    assert!(
        gen_bytes >= MIN_64G_BYTES,
        "General 1k workspace virtual size must be ~64 GiB, got {gen_bytes}"
    );
    assert!(
        gen_16g_bytes < 32 * GIB,
        "16 GiB General 1k baseline must be ~16 GiB, got {gen_16g_bytes}"
    );
    assert!(
        empty_delta <= MAX_SPARSE_DELTA_BYTES,
        "Empty workspace sparse physical delta vs 16 GiB ({empty_delta} B) exceeded 4 MiB \
         (16g={empty_16g_phys}, 64g={empty_phys})"
    );
    assert!(
        tiny_delta <= MAX_SPARSE_DELTA_BYTES,
        "Tiny16k workspace sparse physical delta vs 16 GiB ({tiny_delta} B) exceeded 4 MiB \
         (16g={tiny_16g_phys}, 64g={tiny_phys})"
    );
    assert!(
        gen_delta <= MAX_SPARSE_DELTA_BYTES,
        "General 1k workspace sparse physical delta vs 16 GiB ({gen_delta} B) exceeded 4 MiB \
         (16g={gen_16g_phys}, 64g={gen_phys})"
    );
    assert_no_attached_images(&f.host.directory);
    f.cleanup();
}

#[test]
fn macopt05_old_16g_cache_compatibility() {
    const GIB: u64 = 1024 * 1024 * 1024;
    let f = crate::fixture::Fixture::new("apfs-macopt05-oldcache");
    let apfs_cache = f.host.directory.join("apfs-cache");
    let apfs_work = f.host.directory.join("apfs");
    let branch = BranchId::from_bytes(f.host.project.manifest.branch).unwrap();

    // Prepare a Tiny16k flat branch head (1 file, no subdirs), then wipe
    // `apfs-cache` and seed legacy 16 GiB templates as older builds left them.
    let svc_seed = start_apfs_service(
        &f.installed.opened.store,
        &f.owner,
        f.host.directory.join("mounts-seed"),
        apfs_cache.clone(),
        apfs_work.clone(),
        false,
    );
    let (gs, ps) = mount_ws(&svc_seed, branch, 249);
    for e in fs::read_dir(&ps).unwrap().filter_map(Result::ok) {
        let path = e.path();
        if path.is_dir() {
            fs::remove_dir_all(path).unwrap();
        } else {
            fs::remove_file(path).unwrap();
        }
    }
    fs::write(ps.join("tiny.txt"), b"tiny\n").unwrap();
    commit_ws(&svc_seed, gs.token.unwrap(), "tiny1");
    unmount_ws(gs, true);
    drop(svc_seed);
    let _ = fs::remove_dir_all(&apfs_cache);
    let _ = fs::remove_dir_all(&apfs_work);

    // Seed legacy 16 GiB templates (`template-16k.raw` and `template-16g.raw`)
    // as produced by older builds before MACOPT-05.
    fs::create_dir_all(&apfs_cache).unwrap();
    let tpl_16k = apfs_cache.join("template-16k.raw");
    let tpl_16g = apfs_cache.join("template-16g.raw");
    write_blank_apfsx_template(&tpl_16k, 16_384, 16 * GIB).unwrap();
    write_blank_apfsx_template(&tpl_16g, 4_096, 16 * GIB).unwrap();
    assert_eq!(fs::metadata(&tpl_16k).unwrap().len(), 16 * GIB);

    let svc = start_apfs_service(
        &f.installed.opened.store,
        &f.owner,
        f.host.directory.join("mounts"),
        apfs_cache.clone(),
        apfs_work.clone(),
        false,
    );

    // 1. Tiny16k mount upgrades legacy 16 GiB `template-16k.raw` to 64 GiB cleanly.
    let (gt, pt) = mount_ws(&svc, branch, 254);
    assert_eq!(fs::metadata(&tpl_16k).unwrap().len(), 64 * GIB);
    let st_t = nix::sys::statvfs::statvfs(&pt).unwrap();
    let tiny_bytes = u64::from(st_t.blocks()).saturating_mul(st_t.fragment_size());
    assert!(
        tiny_bytes >= 60 * GIB,
        "upgraded Tiny16k mount must have ~64 GiB virtual capacity, got {tiny_bytes}"
    );
    fs::create_dir_all(pt.join("sub")).unwrap();
    for i in 0..20 {
        fs::write(pt.join(format!("sub/f{i}.txt")), format!("v{i}\n")).unwrap();
    }
    commit_ws(&svc, gt.token.unwrap(), "general20");
    unmount_ws(gt, true);

    // 2. General mount ignores legacy `template-16g.raw` and mounts 64 GiB `template.raw`,
    //    then promotes into `apfs-cache/roots/` and remounts cleanly.
    let (gg, pg) = mount_ws(&svc, branch, 250);
    assert!(apfs_cache.join("template.raw").is_file());
    let st_g = nix::sys::statvfs::statvfs(&pg).unwrap();
    let gen_bytes = u64::from(st_g.blocks()).saturating_mul(st_g.fragment_size());
    assert!(
        gen_bytes >= 60 * GIB,
        "General mount with legacy template-16g.raw present must be ~64 GiB, got {gen_bytes}"
    );
    unmount_ws(gg, false);

    // Remount warms from promoted `apfs-cache/roots/` without error.
    let (gw, pw) = mount_ws(&svc, branch, 251);
    assert_eq!(fs::read(pw.join("sub/f0.txt")).unwrap(), b"v0\n");
    unmount_ws(gw, true);
    drop(svc);

    // 3. Genuine legacy 16 GiB `apfs-cache/roots/<hex>.raw` reuse: seed a 16 GiB
    //    `template.raw`, materialize and promote the General root into a
    //    separate `apfs-cache/roots/`, delete `template.raw`, and remount via a
    //    fresh service. Old cached 16 GiB roots remain usable without error.
    let cache16 = f.host.directory.join("apfs-cache-legacy-roots");
    let work16 = f.host.directory.join("apfs-work-legacy-roots");
    fs::create_dir_all(&cache16).unwrap();
    write_blank_apfsx_template(&cache16.join("template.raw"), 4_096, 16 * GIB).unwrap();
    let svc_seed16 = start_apfs_service(
        &f.installed.opened.store,
        &f.owner,
        f.host.directory.join("mounts-seed16"),
        cache16.clone(),
        work16.clone(),
        false,
    );
    let (gs16, ps16) = mount_ws(&svc_seed16, branch, 252);
    let synth16_bytes = {
        let st = nix::sys::statvfs::statvfs(&ps16).unwrap();
        u64::from(st.blocks()).saturating_mul(st.fragment_size())
    };
    assert!(
        synth16_bytes < 32 * GIB,
        "seeded 16 GiB General mount should report ~16 GiB, got {synth16_bytes}"
    );
    unmount_ws(gs16, false);
    drop(svc_seed16);
    let _ = fs::remove_file(cache16.join("template.raw"));
    let _ = fs::remove_dir_all(&work16);

    let svc_warm16 = start_apfs_service(
        &f.installed.opened.store,
        &f.owner,
        f.host.directory.join("mounts-warm16"),
        cache16,
        work16,
        false,
    );
    let (gw16, pw16) = mount_ws(&svc_warm16, branch, 253);
    let warm16_bytes = {
        let st = nix::sys::statvfs::statvfs(&pw16).unwrap();
        u64::from(st.blocks()).saturating_mul(st.fragment_size())
    };
    assert!(
        warm16_bytes < 32 * GIB,
        "warm remount from legacy 16 GiB roots/*.raw should keep ~16 GiB, got {warm16_bytes}"
    );
    assert_eq!(fs::read(pw16.join("sub/f0.txt")).unwrap(), b"v0\n");
    unmount_ws(gw16, true);
    drop(svc_warm16);

    assert_no_attached_images(&f.host.directory);
    f.cleanup();
}

#[test]
fn macopt05_attach_enospc_reports_virtual_volume_capacity() {
    use layerfs_daemon::store::CommitOptions;
    use layerfs_protocol::daemon::ControlCode;
    use layerfs_store_service::{filesystem::change::mutation::Mutation, store::BindRequest};

    let f = crate::fixture::Fixture::new("apfs-macopt05-enospc");
    let apfs_cache = f.host.directory.join("apfs-cache");
    let apfs_work = f.host.directory.join("apfs");
    let branch = BranchId::from_bytes(f.host.project.manifest.branch).unwrap();

    // Commit a negative-mtime root (so APFSX attach falls back to `materialize_root`)
    // containing 10 * 8 MiB = 80 MiB of distinct-path payloads.
    let bound = f
        .installed
        .opened
        .store
        .bind(
            f.owner.client(),
            BindRequest {
                branch,
                workspace: WorkspaceId::from_authority([252; 32]).unwrap(),
            },
        )
        .unwrap()
        .workspace;
    let mut m = Mutation::new(&bound).unwrap();
    m.now = layerfs_vfs::Time {
        seconds: -10,
        nanoseconds: 0,
    };
    let payload = vec![0x5Au8; 8 * 1024 * 1024];
    for i in 0..10 {
        m.write(&format!("/sub/blob-{i}.bin"), &payload, None)
            .unwrap();
    }
    m.finish().unwrap();
    let outcome = bound
        .commit_captured(&CommitOptions {
            message: Some("seed-80m".to_owned()),
            ..Default::default()
        })
        .unwrap();
    assert!(matches!(
        outcome.history,
        Some(CommitOutcome::Committed { .. })
    ));
    bound.close().unwrap();

    // Pre-place a valid 64 MiB APFSX `template.raw` so real `materialize_root`
    // hits genuine kernel ENOSPC before finishing 80 MiB.
    fs::create_dir_all(&apfs_cache).unwrap();
    let tiny_tpl = apfs_cache.join("template.raw");
    let tpl_file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&tiny_tpl)
        .unwrap();
    tpl_file.set_len(64 * 1024 * 1024).unwrap();
    drop(tpl_file);
    let attach = Command::new("/usr/bin/hdiutil")
        .args([
            "attach",
            "-imagekey",
            "diskimage-class=CRawDiskImage",
            "-nomount",
        ])
        .arg(&tiny_tpl)
        .output()
        .unwrap();
    assert!(
        attach.status.success(),
        "hdiutil attach failed: {}",
        String::from_utf8_lossy(&attach.stderr)
    );
    let whole_dev = String::from_utf8_lossy(&attach.stdout)
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().next())
        .unwrap()
        .to_owned();
    let fmt_guard = RawAttachGuard {
        mount_point: None,
        whole_dev: Some(whole_dev.clone()),
    };
    let newfs = Command::new("/sbin/newfs_apfs")
        .args(["-e", "-v", "LayerFS", &whole_dev])
        .output()
        .unwrap();
    assert!(
        newfs.status.success(),
        "newfs_apfs failed: {}",
        String::from_utf8_lossy(&newfs.stderr)
    );
    drop(fmt_guard);

    let svc = start_apfs_service(
        &f.installed.opened.store,
        &f.owner,
        f.host.directory.join("mounts"),
        apfs_cache,
        apfs_work,
        false,
    );
    let Reply::Bound { token, .. } = svc
        .execute_control(&Request::Mount {
            workspace: WorkspaceId::from_authority([253; 32]).unwrap(),
            branch,
        })
        .unwrap()
        .reply
    else {
        panic!("expected Bound reply");
    };
    let err = svc.execute_control(&Request::Attach(token)).unwrap_err();
    let (code, detail) = match err {
        layerfs_daemon::workspace::Failure::Kernel(failed) => (failed.code, failed.detail),
        other => panic!("expected Failure::Kernel on ENOSPC, got {other:?}"),
    };
    assert_eq!(
        code,
        ControlCode::Capacity,
        "expected ControlCode::Capacity on ENOSPC, got {code:?}: {detail}"
    );
    assert!(
        detail.contains("APFSX virtual volume") && detail.contains("df -h"),
        "expected virtual volume diagnostic and df -h guidance, got: {detail}"
    );
    drop(svc);
    assert_no_attached_images(&f.host.directory);
    f.cleanup();
}
