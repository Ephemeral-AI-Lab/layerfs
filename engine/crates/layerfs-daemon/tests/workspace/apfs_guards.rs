//! Regression guards for macOS APFSX direct scan/commit/refresh correctness (F1–F6).

#[allow(dead_code, clippy::duplicate_mod)]
#[path = "../support/installed_store.rs"]
mod installed;

use layerfs_content::file::read_all;
use layerfs_daemon::application::internals::apfs::{
    diff_live, is_clean_against_manifest, plan_direct_commit, produce_direct_root,
    refresh_toggled_entries, scan_live, DirectPlan, LiveScan, Manifest,
};
use layerfs_daemon::store::CommitOptions;
use layerfs_daemon::workspace::{ExportServing, ExportServingConfig, Helper, Mounter, Service};
use layerfs_history::{BranchId, CommitOutcome, WorkspaceId};
use layerfs_protocol::daemon::{CommitControl, Reply, Request, UnmountControl, WorkspaceToken};
use layerfs_storage::ReservationBlocks;
use layerfs_store_service::store::open::open_store_observed;
use layerfs_store_service::store::BindRequest;
use layerfs_store_service::{Owner, OwnerConfig};
use layerfs_telemetry::timer::Timing;
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions, Permissions};
use std::io::{Seek, SeekFrom, Write};
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

static NEXT_TMP: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!(
            "layerfs-apfs-guard-{tag}-{}-{}",
            std::process::id(),
            NEXT_TMP.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        Self(p)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn manifest_from_live(root_serial: u64, live: &LiveScan, base: &layerfs_vfs::BaseView) -> Manifest {
    let mut entries = BTreeMap::new();
    for (rel, entry) in &live.entries {
        let mut copy = entry.clone();
        if let Some(serial) = lookup_serial(base, root_serial, rel) {
            copy.serial = serial;
        }
        entries.insert(rel.clone(), copy);
    }
    Manifest {
        root_serial,
        root_mode: live.root_mode,
        root_mtime_sec: live.root_mtime_sec,
        root_mtime_nsec: live.root_mtime_nsec,
        entries,
    }
}

fn lookup_serial(base: &layerfs_vfs::BaseView, root_serial: u64, rel: &[u8]) -> Option<u64> {
    let mut dir = root_serial;
    for part in rel.split(|b| *b == b'/') {
        let mut after: Option<Vec<u8>> = None;
        let mut found = None;
        loop {
            let page = base
                .list_after_bytes(dir, after.as_deref(), 256, 65536)
                .ok()?;
            if page.entries.is_empty() {
                break;
            }
            if let Some((_, serial)) = page
                .entries
                .iter()
                .find(|(name, _)| name.as_str().as_bytes() == part)
            {
                found = Some(*serial);
                break;
            }
            after = page
                .entries
                .last()
                .map(|(n, _)| n.as_str().as_bytes().to_vec());
        }
        dir = found?;
    }
    Some(dir)
}

#[test]
fn f1_concurrent_large_file_write_never_poisons_file_digest() {
    let fixture = installed::Fixture::built("apfs-f1-race", |src| {
        fs::write(src.join("seed.txt"), b"seed\n").unwrap();
        1
    });
    let opened = open_store_observed(
        fixture.config.clone(),
        installed::BINDING,
        installed::CURSOR,
        64,
        64 * 1024 * 1024,
        ReservationBlocks::default(),
    )
    .unwrap();
    let owner = Owner::start(
        &fixture.directory.join("overlay.sqlite"),
        layerfs_overlay::ProfileConfig::default(),
        OwnerConfig::default(),
    )
    .unwrap();
    let bound = opened
        .store
        .bind(
            owner.client(),
            BindRequest {
                branch: fixture.branch,
                workspace: WorkspaceId::from_authority([71; 32]).unwrap(),
            },
        )
        .unwrap()
        .workspace;

    let work_dir = fixture.directory.join("work");
    let scratch = fixture.directory.join("scratch");
    fs::create_dir_all(&work_dir).unwrap();
    fs::create_dir_all(&scratch).unwrap();
    fs::write(work_dir.join("seed.txt"), b"seed\n").unwrap();

    let op = bound.operation().unwrap();
    let base = op.workspace().base().unwrap();
    let live0 = scan_live(&work_dir).unwrap();
    let mut manifest = manifest_from_live(base.root().root_inode().serial(), &live0, &base);
    drop(op);

    let len = 4 * 1024 * 1024;
    let mut payloads_a = Vec::new();
    for round in 0..6u8 {
        let mut a = vec![round.wrapping_add(0x31); len];
        for (i, byte) in a.iter_mut().enumerate().skip(4096) {
            *byte = ((i * 131 + round as usize * 17) & 0xff) as u8;
        }
        a[..4096].fill(b'A');
        let mut b = a.clone();
        b[..4096].fill(b'B');

        let name = format!("big_{round}.bin");
        let path = work_dir.join(&name);
        fs::write(&path, &a).unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let stop_w = Arc::clone(&stop);
        let path_w = path.clone();
        let a_slice = a[..4096].to_vec();
        let b_slice = b[..4096].to_vec();
        let writer = std::thread::spawn(move || {
            let mut file = OpenOptions::new().write(true).open(&path_w).unwrap();
            let mut flip = false;
            while !stop_w.load(Ordering::Acquire) {
                file.seek(SeekFrom::Start(0)).unwrap();
                file.write_all(if flip { &a_slice } else { &b_slice })
                    .unwrap();
                flip = !flip;
                std::thread::sleep(Duration::from_micros(150));
            }
        });

        let DirectPlan::Changed(plan) = plan_direct_commit(&work_dir, &manifest, &bound).unwrap()
        else {
            panic!("expected changed plan on round {round}");
        };
        let next_manifest = plan.next_manifest.clone();
        let work_c = work_dir.clone();
        let scratch_c = scratch.clone();
        bound
            .commit_direct(
                &CommitOptions {
                    message: Some(format!("race-{round}")),
                    ..Default::default()
                },
                true,
                move |ctx, consumer| produce_direct_root(&work_c, &scratch_c, &plan, ctx, consumer),
            )
            .unwrap();
        stop.store(true, Ordering::Release);
        writer.join().unwrap();
        manifest = next_manifest;
        payloads_a.push((round, a));
    }

    for (round, expected_a) in &payloads_a {
        fs::write(work_dir.join(format!("probe_{round}.bin")), expected_a).unwrap();
    }
    let DirectPlan::Changed(plan) = plan_direct_commit(&work_dir, &manifest, &bound).unwrap()
    else {
        panic!("expected changed plan for probes");
    };
    let work_c = work_dir.clone();
    let scratch_c = scratch.clone();
    bound
        .commit_direct(
            &CommitOptions {
                message: Some("probes".to_owned()),
                ..Default::default()
            },
            true,
            move |ctx, consumer| produce_direct_root(&work_c, &scratch_c, &plan, ctx, consumer),
        )
        .unwrap();

    let op = bound.operation().unwrap();
    let base2 = op.workspace().base().unwrap();
    let root2 = base2.root().root_inode().serial();
    for (round, expected_a) in &payloads_a {
        let name = format!("probe_{round}.bin");
        let serial = lookup_serial(&base2, root2, name.as_bytes()).unwrap();
        let inode = base2.inode(serial).unwrap().value;
        let mut out = Vec::new();
        Timing::disabled("apfs.f1.read", |scope| {
            read_all(
                op.ports(),
                inode.content_root,
                &mut out,
                scope.child("file"),
            )
        })
        .0
        .unwrap();
        assert_eq!(out.len(), expected_a.len(), "{name} length mismatch");
        assert_eq!(
            &out[..4096],
            &expected_a[..4096],
            "{name} poisoned via file_digest"
        );
    }

    drop(op);
    bound.close().unwrap();
    owner.stop().unwrap();
    drop(opened);
}

#[test]
fn f2_f5_scan_live_reads_nested_chmod_000_and_644_dirs_with_symlinks_and_restores() {
    let tmp = TempDir::new("f2-f5");
    let root = tmp.path();
    fs::create_dir_all(root.join("d1/d2")).unwrap();
    fs::write(root.join("d1/d2/f.txt"), b"v1\n").unwrap();
    symlink("d2/f.txt", root.join("d1/sym")).unwrap();
    fs::create_dir_all(root.join("p1/p2")).unwrap();
    fs::write(root.join("p1/p2/g.txt"), b"g1\n").unwrap();
    symlink("g.txt", root.join("p1/p2/gsym")).unwrap();

    let live0 = scan_live(root).unwrap();
    let manifest = Manifest {
        root_serial: 1,
        root_mode: live0.root_mode,
        root_mtime_sec: live0.root_mtime_sec,
        root_mtime_nsec: live0.root_mtime_nsec,
        entries: live0.entries,
    };

    fs::write(root.join("d1/d2/f.txt"), b"v2-changed\n").unwrap();
    fs::write(root.join("p1/p2/g.txt"), b"g2-changed\n").unwrap();
    fs::set_permissions(root.join("p1/p2"), Permissions::from_mode(0o644)).unwrap();
    fs::set_permissions(root.join("p1"), Permissions::from_mode(0o644)).unwrap();
    fs::set_permissions(root.join("d1"), Permissions::from_mode(0o000)).unwrap();

    let diff = diff_live(root, &manifest).unwrap();
    let changed: Vec<&str> = diff.paths.iter().map(|c| c.path.as_str()).collect();
    assert!(
        changed.contains(&"/d1/d2/f.txt"),
        "missed /d1/d2/f.txt: {changed:?}"
    );
    assert!(
        changed.contains(&"/p1/p2/g.txt"),
        "missed /p1/p2/g.txt: {changed:?}"
    );
    assert!(changed.contains(&"/d1"), "missed /d1 mode: {changed:?}");
    assert!(changed.contains(&"/p1"), "missed /p1 mode: {changed:?}");

    assert_eq!(
        fs::symlink_metadata(root.join("d1"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o000
    );
    assert_eq!(
        fs::symlink_metadata(root.join("p1"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o644
    );
    fs::set_permissions(root.join("d1"), Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(root.join("p1"), Permissions::from_mode(0o755)).unwrap();
    assert_eq!(
        fs::symlink_metadata(root.join("p1/p2"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o644
    );
    fs::set_permissions(root.join("p1/p2"), Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn f3_open_fd_same_size_overwrite_detected_before_close() {
    struct MountGuard<'a> {
        service: &'a Service,
        token: Option<WorkspaceToken>,
        held: Option<fs::File>,
    }
    impl Drop for MountGuard<'_> {
        fn drop(&mut self) {
            self.held.take();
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

    let tmp = TempDir::new("f3");
    let root = tmp.path();
    let path = root.join("a.txt");
    fs::write(&path, vec![b'f'; 8192]).unwrap();

    let live0 = scan_live(root).unwrap();
    let manifest = Manifest {
        root_serial: 1,
        root_mode: live0.root_mode,
        root_mtime_sec: live0.root_mtime_sec,
        root_mtime_nsec: live0.root_mtime_nsec,
        entries: live0.entries,
    };

    let mut held = OpenOptions::new().write(true).open(&path).unwrap();
    std::thread::sleep(Duration::from_millis(2));
    held.seek(SeekFrom::Start(0)).unwrap();
    held.write_all(&[b'Q'; 4096]).unwrap();
    held.flush().unwrap();

    assert!(
        !is_clean_against_manifest(root, &manifest).unwrap(),
        "held-fd same-size overwrite must mark workspace dirty"
    );
    let diff = diff_live(root, &manifest).unwrap();
    assert_eq!(
        diff.paths
            .iter()
            .map(|c| (c.path.as_str(), c.kind))
            .collect::<Vec<_>>(),
        vec![("/a.txt", "Modified")]
    );
    drop(held);

    let f = crate::fixture::Fixture::new("apfs-f3");
    let mounts = f.host.directory.join("mounts");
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
    cfg.enable_apfs(
        f.host.directory.join("apfs-cache"),
        f.host.directory.join("apfs"),
    );
    let export = Arc::new(ExportServing::start(cfg));
    let service = Service::with_export(f.installed.opened.store.clone(), &f.owner, export);
    let branch = BranchId::from_bytes(f.host.project.manifest.branch).unwrap();
    let Reply::Bound { token, .. } = service
        .execute_control(&Request::Mount {
            workspace: WorkspaceId::from_authority([73; 32]).unwrap(),
            branch,
        })
        .unwrap()
        .reply
    else {
        panic!("expected Bound reply");
    };
    let mut guard = MountGuard {
        service: &service,
        token: Some(token),
        held: None,
    };
    let Reply::Ready(ready) = service
        .execute_control(&Request::Attach(token))
        .unwrap()
        .reply
    else {
        panic!("expected Ready reply");
    };
    let mount_path = PathBuf::from(&ready.directory);
    let mounted_file = mount_path.join("a.txt");
    fs::write(&mounted_file, vec![b'f'; 8192]).unwrap();
    let first = service
        .execute_control(&Request::Commit(CommitControl {
            token,
            force: false,
            message: Some("first".into()),
            caller: None,
            expected: None,
        }))
        .unwrap()
        .reply;
    assert!(
        matches!(first, Reply::Committed(CommitOutcome::Committed { .. })),
        "initial commit failed: {first:?}"
    );

    let mut held_mount = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&mounted_file)
        .unwrap();
    std::thread::sleep(Duration::from_millis(2));
    held_mount.seek(SeekFrom::Start(0)).unwrap();
    held_mount.write_all(&[b'Q'; 4096]).unwrap();
    held_mount.flush().unwrap();
    guard.held = Some(held_mount);

    let dirty = service
        .execute_control(&Request::Unmount(UnmountControl {
            token,
            discard: false,
        }))
        .unwrap()
        .reply;
    match dirty {
        Reply::Dirty(report) => assert!(
            report.paths.iter().any(|p| p == "/a.txt"),
            "missing /a.txt in DirtyReport: {:?}",
            report.paths
        ),
        other => panic!("expected Reply::Dirty for held-fd write on APFSX, got {other:?}"),
    }

    let committed = service
        .execute_control(&Request::Commit(CommitControl {
            token,
            force: false,
            message: Some("held".into()),
            caller: None,
            expected: None,
        }))
        .unwrap()
        .reply;
    assert!(
        matches!(committed, Reply::Committed(CommitOutcome::Committed { .. })),
        "held-fd same-size overwrite must not return UpToDate: {committed:?}"
    );

    guard.held.take();
    let op = service.operation(token).unwrap();
    let base = op.workspace().base().unwrap();
    let root_serial = base.root().root_inode().serial();
    let serial = lookup_serial(&base, root_serial, b"a.txt").unwrap();
    let inode = base.inode(serial).unwrap().value;
    let mut stored = Vec::new();
    Timing::disabled("apfs.f3.read", |scope| {
        read_all(
            op.ports(),
            inode.content_root,
            &mut stored,
            scope.child("file"),
        )
    })
    .0
    .unwrap();
    drop(op);
    assert_eq!(stored.len(), 8192);
    assert_eq!(&stored[..4096], &[b'Q'; 4096]);
    assert_eq!(&stored[4096..], &[b'f'; 4096]);

    let clean_unmount = service
        .execute_control(&Request::Unmount(UnmountControl {
            token,
            discard: false,
        }))
        .unwrap()
        .reply;
    assert_eq!(clean_unmount, Reply::Unmounted(token));
    guard.token = None;
    drop(guard);
    drop(service);
    f.cleanup();
}

#[test]
fn f4_refresh_toggled_entries_never_swallows_concurrent_0200_writes() {
    let tmp = TempDir::new("f4");
    let root = tmp.path();
    fs::write(root.join("cw.txt"), b"old\n").unwrap();
    fs::set_permissions(root.join("cw.txt"), Permissions::from_mode(0o200)).unwrap();
    fs::write(root.join("secret.txt"), b"sec\n").unwrap();
    fs::set_permissions(root.join("secret.txt"), Permissions::from_mode(0o000)).unwrap();

    let live0 = scan_live(root).unwrap();
    let mut next_manifest = Manifest {
        root_serial: 1,
        root_mode: live0.root_mode,
        root_mtime_sec: live0.root_mtime_sec,
        root_mtime_nsec: live0.root_mtime_nsec,
        entries: live0.entries,
    };

    std::thread::sleep(Duration::from_millis(2));
    fs::write(root.join("cw.txt"), b"NEW-CONTENT\n").unwrap();
    fs::set_permissions(root.join("secret.txt"), Permissions::from_mode(0o400)).unwrap();
    fs::set_permissions(root.join("secret.txt"), Permissions::from_mode(0o000)).unwrap();

    refresh_toggled_entries(root, &[], &[b"secret.txt".to_vec()], &mut next_manifest);

    let diff = diff_live(root, &next_manifest).unwrap();
    let changed: Vec<&str> = diff.paths.iter().map(|c| c.path.as_str()).collect();
    assert_eq!(changed, vec!["/cw.txt"]);
    fs::set_permissions(root.join("secret.txt"), Permissions::from_mode(0o600)).unwrap();
    fs::set_permissions(root.join("cw.txt"), Permissions::from_mode(0o600)).unwrap();
}

#[test]
fn f6_user_fseventsd_no_log_preserved_and_reported() {
    let tmp = TempDir::new("f6");
    let root = tmp.path();
    let live0 = scan_live(root).unwrap();
    let manifest = Manifest {
        root_serial: 1,
        root_mode: live0.root_mode,
        root_mtime_sec: live0.root_mtime_sec,
        root_mtime_nsec: live0.root_mtime_nsec,
        entries: live0.entries,
    };

    fs::create_dir(root.join(".fseventsd")).unwrap();
    fs::write(root.join(".fseventsd/no_log"), b"keep\n").unwrap();

    let diff = diff_live(root, &manifest).unwrap();
    let items: Vec<(&str, &str)> = diff
        .paths
        .iter()
        .map(|c| (c.path.as_str(), c.kind))
        .collect();
    assert_eq!(
        items,
        vec![("/.fseventsd", "Added"), ("/.fseventsd/no_log", "Added"),]
    );
    assert_eq!(fs::read(root.join(".fseventsd/no_log")).unwrap(), b"keep\n");
}

/// `fseventsd` writes `/.fseventsd`, its UUID file and its 16-hex-digit log
/// segments into every writable APFS volume it watches, shortly after the
/// mount: a pre-staged device is attached before its first mount, so the
/// host's disk arbitration knows the volume and no mount flag keeps
/// `fseventsd` away (it logged its own `create_dls_callback` for such a
/// volume). That is the volume's own bookkeeping, not Workspace content: a
/// read-only use of a fresh Workspace must stay clean and unmount normally. A
/// `/.fseventsd` that holds anything else is the user's and is still reported
/// (the `f6` guard above). What `fseventsd` makes is a directory of regular
/// files: a regular file, a symbolic link or a directory entry of the user's
/// with one of those names is tree content and stays a change.
#[test]
fn f2fix_fseventsd_volume_bookkeeping_is_not_a_workspace_change() {
    let tmp = TempDir::new("f2fix");
    let root = tmp.path();
    let live0 = scan_live(root).unwrap();
    let manifest = Manifest {
        root_serial: 1,
        root_mode: live0.root_mode,
        root_mtime_sec: live0.root_mtime_sec,
        root_mtime_nsec: live0.root_mtime_nsec,
        entries: live0.entries,
    };

    fs::create_dir(root.join(".fseventsd")).unwrap();
    fs::write(root.join(".fseventsd/fseventsd-uuid"), b"A1B2C3D4\n").unwrap();
    fs::write(root.join(".fseventsd/000000000004ebbe"), b"log\n").unwrap();
    let diff = diff_live(root, &manifest).unwrap();
    let items: Vec<(&str, &str)> = diff
        .paths
        .iter()
        .map(|c| (c.path.as_str(), c.kind))
        .collect();
    assert_eq!(items, Vec::new());
    assert!(is_clean_against_manifest(root, &manifest).unwrap());

    fs::write(root.join(".fseventsd/no_log"), b"keep\n").unwrap();
    let diff = diff_live(root, &manifest).unwrap();
    let items: Vec<(&str, &str)> = diff
        .paths
        .iter()
        .map(|c| (c.path.as_str(), c.kind))
        .collect();
    assert_eq!(
        items,
        vec!["/.fseventsd", "/.fseventsd/no_log"]
            .into_iter()
            .map(|path| (path, "Added"))
            .collect::<Vec<_>>()
    );

    // The OS writes a directory of regular files; every other kind or name in
    // that place is the user's and must be reported, committed and read back.
    for (what, make, expected) in [
        (
            "a regular file",
            (|root: &Path| fs::write(root.join(".fseventsd"), b"user data\n"))
                as fn(&Path) -> std::io::Result<()>,
            vec!["/.fseventsd"],
        ),
        (
            "a symbolic link",
            |root: &Path| symlink("mine", root.join(".fseventsd")),
            vec!["/.fseventsd"],
        ),
        (
            "a directory of its own below",
            |root: &Path| {
                fs::create_dir(root.join(".fseventsd"))?;
                fs::create_dir(root.join(".fseventsd/000000000004ebbe"))
            },
            vec!["/.fseventsd", "/.fseventsd/000000000004ebbe"],
        ),
        (
            "a symbolic link of its own below",
            |root: &Path| {
                fs::create_dir(root.join(".fseventsd"))?;
                symlink("mine", root.join(".fseventsd/000000000004ebbe"))
            },
            vec!["/.fseventsd", "/.fseventsd/000000000004ebbe"],
        ),
    ] {
        let tmp = TempDir::new("f2fix-user-entry");
        let root = tmp.path();
        fs::write(root.join("mine"), b"target\n").unwrap();
        let live0 = scan_live(root).unwrap();
        let manifest = Manifest {
            root_serial: 1,
            root_mode: live0.root_mode,
            root_mtime_sec: live0.root_mtime_sec,
            root_mtime_nsec: live0.root_mtime_nsec,
            entries: live0.entries,
        };
        make(root).unwrap();
        let diff = diff_live(root, &manifest).unwrap();
        let items: Vec<(&str, &str)> = diff
            .paths
            .iter()
            .map(|c| (c.path.as_str(), c.kind))
            .collect();
        assert_eq!(
            items,
            expected
                .into_iter()
                .map(|path| (path, "Added"))
                .collect::<Vec<_>>(),
            "{what} named /.fseventsd is the user's"
        );
        assert!(!is_clean_against_manifest(root, &manifest).unwrap());
    }
}

#[test]
fn g1_parallel_scan_error_restores_all_restricted_dir_modes_and_mtimes() {
    let tmp = TempDir::new("g1");
    let root = tmp.path();

    let restricted_specs: [(&str, u32); 16] = [
        ("d000", 0o000),
        ("d000/sub", 0o000),
        ("d600", 0o600),
        ("d600/sub", 0o600),
        ("d400", 0o400),
        ("d400/sub", 0o400),
        ("d100", 0o100),
        ("d100/sub", 0o100),
        ("s0", 0o000),
        ("s1", 0o000),
        ("s2", 0o000),
        ("s3", 0o000),
        ("s4", 0o000),
        ("s5", 0o000),
        ("zz", 0o000),
        ("zz/zz2", 0o000),
    ];

    for (rel, _) in restricted_specs {
        fs::create_dir_all(root.join(rel)).unwrap();
    }
    fs::write(root.join("d000/sub/f.txt"), b"x\n").unwrap();
    fs::write(root.join("d600/sub/f.txt"), b"y\n").unwrap();
    let fifo = root.join("zz/zz2/pipe");
    let mkfifo_status = std::process::Command::new("/usr/bin/mkfifo")
        .arg(&fifo)
        .status()
        .unwrap();
    assert!(mkfifo_status.success(), "mkfifo failed: {mkfifo_status:?}");

    struct ChmodCleanup<'a>(&'a Path, Vec<&'a str>);
    impl Drop for ChmodCleanup<'_> {
        fn drop(&mut self) {
            let mut order = self.1.clone();
            order.sort_by_key(|r| r.len());
            for rel in order {
                let _ = fs::set_permissions(self.0.join(rel), Permissions::from_mode(0o755));
            }
        }
    }

    let _cleanup = ChmodCleanup(root, restricted_specs.iter().map(|(r, _)| *r).collect());
    // Apply and snapshot deepest-first so parent chmod 000 does not block child lstat/chmod.
    let mut apply_order = restricted_specs.to_vec();
    apply_order.sort_by(|a, b| b.0.len().cmp(&a.0.len()));
    let mut expected = Vec::with_capacity(restricted_specs.len());
    for (rel, mode) in &apply_order {
        let p = root.join(rel);
        fs::set_permissions(&p, Permissions::from_mode(*mode)).unwrap();
        let meta = fs::symlink_metadata(&p).unwrap();
        assert_eq!(meta.permissions().mode() & 0o1777, *mode, "setup {rel}");
        expected.push((
            *rel,
            *mode,
            meta.mtime(),
            u32::try_from(meta.mtime_nsec()).unwrap_or(0),
        ));
    }

    let Err(err) = scan_live(root) else {
        panic!("expected FIFO scan error");
    };
    assert!(
        err.contains("unsupported special file"),
        "expected FIFO error, got: {err}"
    );

    // Check shallow-to-deep? `symlink_metadata(root/d000/sub)` needs +x on `d000` ONLY when stating child,
    // so check all top-level dirs first, then temporarily chmod 0o755 to inspect and clean up children.
    for (rel, mode, m_s, m_ns) in expected.iter().filter(|(r, ..)| !r.contains('/')) {
        let meta = fs::symlink_metadata(root.join(rel)).unwrap();
        assert_eq!(
            meta.permissions().mode() & 0o1777,
            *mode,
            "mode leaked after parallel scan error on {rel}"
        );
        assert_eq!(meta.mtime(), *m_s, "mtime sec shifted on {rel}");
        assert_eq!(
            u32::try_from(meta.mtime_nsec()).unwrap_or(0),
            *m_ns,
            "mtime nsec shifted on {rel}"
        );
    }
    for (rel, ..) in expected.iter().filter(|(r, ..)| !r.contains('/')) {
        fs::set_permissions(root.join(rel), Permissions::from_mode(0o755)).unwrap();
    }
    for (rel, mode, m_s, m_ns) in expected.iter().filter(|(r, ..)| r.contains('/')) {
        let meta = fs::symlink_metadata(root.join(rel)).unwrap();
        assert_eq!(
            meta.permissions().mode() & 0o1777,
            *mode,
            "nested mode leaked after parallel scan error on {rel}"
        );
        assert_eq!(meta.mtime(), *m_s, "nested mtime sec shifted on {rel}");
        assert_eq!(
            u32::try_from(meta.mtime_nsec()).unwrap_or(0),
            *m_ns,
            "nested mtime nsec shifted on {rel}"
        );
        fs::set_permissions(root.join(rel), Permissions::from_mode(0o755)).unwrap();
    }
}

#[test]
fn r6_scan_diff_clean_delta_and_removals_commit_roundtrip() {
    let fixture = installed::Fixture::built("apfs-r6-delta", |src| {
        fs::create_dir_all(src.join("a/b")).unwrap();
        fs::write(src.join("seed.txt"), b"seed\n").unwrap();
        fs::write(src.join("a/b/keep.txt"), b"keep\n").unwrap();
        4
    });
    let opened = open_store_observed(
        fixture.config.clone(),
        installed::BINDING,
        installed::CURSOR,
        64,
        64 * 1024 * 1024,
        ReservationBlocks::default(),
    )
    .unwrap();
    let owner = Owner::start(
        &fixture.directory.join("overlay.sqlite"),
        layerfs_overlay::ProfileConfig::default(),
        OwnerConfig::default(),
    )
    .unwrap();
    let bound = opened
        .store
        .bind(
            owner.client(),
            BindRequest {
                branch: fixture.branch,
                workspace: WorkspaceId::from_authority([75; 32]).unwrap(),
            },
        )
        .unwrap()
        .workspace;

    let work_dir = fixture.directory.join("work");
    let scratch = fixture.directory.join("scratch");
    fs::create_dir_all(work_dir.join("a/b")).unwrap();
    fs::create_dir_all(&scratch).unwrap();
    fs::write(work_dir.join("seed.txt"), b"seed\n").unwrap();
    fs::write(work_dir.join("a/b/keep.txt"), b"keep\n").unwrap();

    let op = bound.operation().unwrap();
    let base = op.workspace().base().unwrap();
    let live0 = scan_live(&work_dir).unwrap();
    let mut manifest = manifest_from_live(base.root().root_inode().serial(), &live0, &base);
    drop(op);

    // 1. Clean path
    assert!(is_clean_against_manifest(&work_dir, &manifest).unwrap());
    assert!(diff_live(&work_dir, &manifest).unwrap().paths.is_empty());
    assert!(matches!(
        plan_direct_commit(&work_dir, &manifest, &bound).unwrap(),
        DirectPlan::Unchanged
    ));

    // 2. Delta path (modify existing + add nested dir, file, symlink, hardlink)
    fs::write(work_dir.join("seed.txt"), b"seed-v2\n").unwrap();
    fs::create_dir_all(work_dir.join("added/sub")).unwrap();
    fs::write(work_dir.join("added/sub/new.txt"), b"hello-r6\n").unwrap();
    fs::hard_link(
        work_dir.join("added/sub/new.txt"),
        work_dir.join("added/sub/link.txt"),
    )
    .unwrap();
    symlink("../b/keep.txt", work_dir.join("added/sym")).unwrap();

    assert!(!is_clean_against_manifest(&work_dir, &manifest).unwrap());
    let delta_diff = diff_live(&work_dir, &manifest).unwrap();
    let got: Vec<(&str, &str)> = delta_diff
        .paths
        .iter()
        .map(|c| (c.path.as_str(), c.kind))
        .collect();
    assert!(got.contains(&("/seed.txt", "Modified")), "got={got:?}");
    assert!(got.contains(&("/added", "Added")), "got={got:?}");
    assert!(
        got.contains(&("/added/sub/new.txt", "Added")),
        "got={got:?}"
    );
    assert!(
        got.contains(&("/added/sub/link.txt", "Added")),
        "got={got:?}"
    );
    assert!(got.contains(&("/added/sym", "Added")), "got={got:?}");

    let DirectPlan::Changed(plan) = plan_direct_commit(&work_dir, &manifest, &bound).unwrap()
    else {
        panic!("expected changed plan on delta");
    };
    let next_manifest = plan.next_manifest.clone();
    let work_c = work_dir.clone();
    let scratch_c = scratch.clone();
    bound
        .commit_direct(
            &CommitOptions {
                message: Some("r6-delta".to_owned()),
                ..Default::default()
            },
            true,
            move |ctx, consumer| produce_direct_root(&work_c, &scratch_c, &plan, ctx, consumer),
        )
        .unwrap();
    manifest = next_manifest;
    assert!(is_clean_against_manifest(&work_dir, &manifest).unwrap());

    // 3. Removal path (exercises HasRemovals fallback)
    fs::remove_file(work_dir.join("a/b/keep.txt")).unwrap();
    let rem_diff = diff_live(&work_dir, &manifest).unwrap();
    assert_eq!(rem_diff.paths.len(), 1);
    assert_eq!(rem_diff.paths[0].path, "/a/b/keep.txt");
    assert_eq!(rem_diff.paths[0].kind, "Removed");

    let DirectPlan::Changed(plan2) = plan_direct_commit(&work_dir, &manifest, &bound).unwrap()
    else {
        panic!("expected changed plan on removal");
    };
    let next_manifest2 = plan2.next_manifest.clone();
    let work_c = work_dir.clone();
    let scratch_c = scratch.clone();
    bound
        .commit_direct(
            &CommitOptions {
                message: Some("r6-remove".to_owned()),
                ..Default::default()
            },
            true,
            move |ctx, consumer| produce_direct_root(&work_c, &scratch_c, &plan2, ctx, consumer),
        )
        .unwrap();
    assert!(is_clean_against_manifest(&work_dir, &next_manifest2).unwrap());

    // 4. Verify AuxStoreReader reads committed content independently
    let aux = bound.open_aux_reader().unwrap().expect("sqlite aux reader");
    let op = bound.operation().unwrap();
    let base2 = op.workspace().base().unwrap();
    let root2 = base2.root().root_inode().serial();
    let s1 = lookup_serial(&base2, root2, b"added/sub/new.txt").unwrap();
    let s2 = lookup_serial(&base2, root2, b"added/sub/link.txt").unwrap();
    assert_eq!(s1, s2, "hardlinks must share one serial");
    assert!(lookup_serial(&base2, root2, b"a/b/keep.txt").is_none());
    let inode = base2.inode(s1).unwrap().value;
    let mut out = Vec::new();
    Timing::disabled("apfs.r6.aux", |scope| {
        read_all(&aux, inode.content_root, &mut out, scope.child("file"))
    })
    .0
    .unwrap();
    assert_eq!(out, b"hello-r6\n");

    drop(op);
    drop(aux);
    bound.close().unwrap();
    owner.stop().unwrap();
    drop(opened);
}

#[test]
fn r6_parallel_small_file_wave_commit_preserves_bytes_and_0200_mode() {
    let fixture = installed::Fixture::built("apfs-r6-wave", |src| {
        fs::write(src.join("seed.txt"), b"seed\n").unwrap();
        1
    });
    let opened = open_store_observed(
        fixture.config.clone(),
        installed::BINDING,
        installed::CURSOR,
        64,
        64 * 1024 * 1024,
        ReservationBlocks::default(),
    )
    .unwrap();
    let owner = Owner::start(
        &fixture.directory.join("overlay.sqlite"),
        layerfs_overlay::ProfileConfig::default(),
        OwnerConfig::default(),
    )
    .unwrap();
    let bound = opened
        .store
        .bind(
            owner.client(),
            BindRequest {
                branch: fixture.branch,
                workspace: WorkspaceId::from_authority([76; 32]).unwrap(),
            },
        )
        .unwrap()
        .workspace;

    let work_dir = fixture.directory.join("work");
    let scratch = fixture.directory.join("scratch");
    fs::create_dir_all(&work_dir).unwrap();
    fs::create_dir_all(&scratch).unwrap();
    fs::write(work_dir.join("seed.txt"), b"seed\n").unwrap();

    let op = bound.operation().unwrap();
    let base = op.workspace().base().unwrap();
    let live0 = scan_live(&work_dir).unwrap();
    let manifest = manifest_from_live(base.root().root_inode().serial(), &live0, &base);
    drop(op);

    for i in 0..32u32 {
        let p = work_dir.join(format!("f_{i:02}.txt"));
        fs::write(
            &p,
            format!("payload-{i:02}-{}", "x".repeat(i as usize * 17)),
        )
        .unwrap();
        if i == 7 {
            fs::set_permissions(&p, Permissions::from_mode(0o200)).unwrap();
        }
    }

    let DirectPlan::Changed(plan) = plan_direct_commit(&work_dir, &manifest, &bound).unwrap()
    else {
        panic!("expected changed plan for 32 small files");
    };
    let mut next_manifest = plan.next_manifest.clone();
    let temp_dirs = plan.temp_dirs.clone();
    let toggled = plan.toggled_files.clone();
    let work_c = work_dir.clone();
    let scratch_c = scratch.clone();
    bound
        .commit_direct(
            &CommitOptions {
                message: Some("r6-wave".to_owned()),
                ..Default::default()
            },
            true,
            move |ctx, consumer| produce_direct_root(&work_c, &scratch_c, &plan, ctx, consumer),
        )
        .unwrap();
    refresh_toggled_entries(&work_dir, &temp_dirs, &toggled, &mut next_manifest);
    assert!(is_clean_against_manifest(&work_dir, &next_manifest).unwrap());

    let meta7 = fs::symlink_metadata(work_dir.join("f_07.txt")).unwrap();
    assert_eq!(meta7.mode() & 0o777, 0o200, "0200 file mode must restore");
    let _ = fs::set_permissions(work_dir.join("f_07.txt"), Permissions::from_mode(0o644));

    let op = bound.operation().unwrap();
    let base2 = op.workspace().base().unwrap();
    let root2 = base2.root().root_inode().serial();
    for i in 0..32u32 {
        let name = format!("f_{i:02}.txt");
        let serial = lookup_serial(&base2, root2, name.as_bytes()).unwrap();
        let inode = base2.inode(serial).unwrap().value;
        let mut out = Vec::new();
        Timing::disabled("apfs.r6.wave", |scope| {
            read_all(
                op.ports(),
                inode.content_root,
                &mut out,
                scope.child("file"),
            )
        })
        .0
        .unwrap();
        let expected = format!("payload-{i:02}-{}", "x".repeat(i as usize * 17));
        assert_eq!(out, expected.as_bytes(), "mismatch for {name}");
    }

    drop(op);
    bound.close().unwrap();
    owner.stop().unwrap();
    drop(opened);
}

#[test]
fn apfs_many_removals_in_few_dirs_spill_and_clean_ord() {
    let fixture = installed::Fixture::built("apfs-many-removals", |src| {
        for d in 0..50usize {
            let dir = src.join(format!("d{d}"));
            fs::create_dir(&dir).unwrap();
            for f in 0..100usize {
                fs::write(dir.join(format!("f{f}")), b"v\n").unwrap();
            }
        }
        fs::write(src.join("d0/keep.txt"), b"kept-payload\n").unwrap();
        50 * 100 + 50 + 1
    });
    let opened = open_store_observed(
        fixture.config.clone(),
        installed::BINDING,
        installed::CURSOR,
        64,
        64 * 1024 * 1024,
        ReservationBlocks::default(),
    )
    .unwrap();
    let owner = Owner::start(
        &fixture.directory.join("overlay.sqlite"),
        layerfs_overlay::ProfileConfig::default(),
        OwnerConfig::default(),
    )
    .unwrap();
    let bound = opened
        .store
        .bind(
            owner.client(),
            BindRequest {
                branch: fixture.branch,
                workspace: WorkspaceId::from_authority([77; 32]).unwrap(),
            },
        )
        .unwrap()
        .workspace;

    let work_dir = fixture.directory.join("work");
    let scratch = fixture.directory.join("scratch");
    fs::create_dir_all(&scratch).unwrap();
    for d in 0..50usize {
        let dir = work_dir.join(format!("d{d}"));
        fs::create_dir_all(&dir).unwrap();
        for f in 0..100usize {
            fs::write(dir.join(format!("f{f}")), b"v\n").unwrap();
        }
    }
    fs::write(work_dir.join("d0/keep.txt"), b"kept-payload\n").unwrap();

    let op = bound.operation().unwrap();
    let base = op.workspace().base().unwrap();
    let live0 = scan_live(&work_dir).unwrap();
    let manifest = manifest_from_live(base.root().root_inode().serial(), &live0, &base);
    drop(op);

    for d in 0..50usize {
        let dir = work_dir.join(format!("d{d}"));
        for f in 0..100usize {
            fs::remove_file(dir.join(format!("f{f}"))).unwrap();
        }
    }

    let DirectPlan::Changed(plan) = plan_direct_commit(&work_dir, &manifest, &bound).unwrap()
    else {
        panic!("expected changed plan");
    };
    assert_eq!(plan.directories.len(), 50);
    let work_c = work_dir.clone();
    let scratch_c = scratch.clone();
    let res = bound
        .commit_direct(
            &CommitOptions {
                message: Some("many-removals".to_owned()),
                ..Default::default()
            },
            true,
            move |ctx, consumer| produce_direct_root(&work_c, &scratch_c, &plan, ctx, consumer),
        )
        .unwrap();
    assert!(matches!(res.history, Some(CommitOutcome::Committed { .. })));

    let leftovers: Vec<_> = fs::read_dir(&scratch)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().starts_with("ord-"))
        .collect();
    assert!(leftovers.is_empty(), "leftover ord dirs: {leftovers:?}");

    let op = bound.operation().unwrap();
    let base2 = op.workspace().base().unwrap();
    let root2 = base2.root().root_inode().serial();
    assert!(lookup_serial(&base2, root2, b"d0/f0").is_none());
    assert!(lookup_serial(&base2, root2, b"d49/f99").is_none());
    let kept_serial = lookup_serial(&base2, root2, b"d0/keep.txt").unwrap();
    let kept_inode = base2.inode(kept_serial).unwrap().value;
    let mut out = Vec::new();
    Timing::disabled("apfs.many.removals", |scope| {
        read_all(
            op.ports(),
            kept_inode.content_root,
            &mut out,
            scope.child("file"),
        )
    })
    .0
    .unwrap();
    assert_eq!(out, b"kept-payload\n");

    drop(op);
    bound.close().unwrap();
    owner.stop().unwrap();
    drop(opened);
    fixture.cleanup();
}

#[test]
fn apfs_subtree_removal_over_pending_limit_spills_and_cleans_ord() {
    let fixture = installed::Fixture::built("apfs-subtree-removal", |src| {
        let dir = src.join("big_dir");
        fs::create_dir(&dir).unwrap();
        for f in 0..4_500usize {
            fs::write(dir.join(format!("f{f}")), b"v\n").unwrap();
        }
        fs::write(src.join("keep.txt"), b"root-kept\n").unwrap();
        4_500 + 2
    });
    let opened = open_store_observed(
        fixture.config.clone(),
        installed::BINDING,
        installed::CURSOR,
        64,
        64 * 1024 * 1024,
        ReservationBlocks::default(),
    )
    .unwrap();
    let owner = Owner::start(
        &fixture.directory.join("overlay.sqlite"),
        layerfs_overlay::ProfileConfig::default(),
        OwnerConfig::default(),
    )
    .unwrap();
    let bound = opened
        .store
        .bind(
            owner.client(),
            BindRequest {
                branch: fixture.branch,
                workspace: WorkspaceId::from_authority([78; 32]).unwrap(),
            },
        )
        .unwrap()
        .workspace;

    let work_dir = fixture.directory.join("work");
    let scratch = fixture.directory.join("scratch");
    fs::create_dir_all(work_dir.join("big_dir")).unwrap();
    fs::create_dir_all(&scratch).unwrap();
    for f in 0..4_500usize {
        fs::write(work_dir.join(format!("big_dir/f{f}")), b"v\n").unwrap();
    }
    fs::write(work_dir.join("keep.txt"), b"root-kept\n").unwrap();

    let op = bound.operation().unwrap();
    let base = op.workspace().base().unwrap();
    let live0 = scan_live(&work_dir).unwrap();
    let manifest = manifest_from_live(base.root().root_inode().serial(), &live0, &base);
    drop(op);

    fs::remove_dir_all(work_dir.join("big_dir")).unwrap();

    let DirectPlan::Changed(plan) = plan_direct_commit(&work_dir, &manifest, &bound).unwrap()
    else {
        panic!("expected changed plan");
    };
    assert_eq!(plan.directories.len(), 1);
    let work_c = work_dir.clone();
    let scratch_c = scratch.clone();
    let res = bound
        .commit_direct(
            &CommitOptions {
                message: Some("subtree-removal".to_owned()),
                ..Default::default()
            },
            true,
            move |ctx, consumer| produce_direct_root(&work_c, &scratch_c, &plan, ctx, consumer),
        )
        .unwrap();
    assert!(matches!(res.history, Some(CommitOutcome::Committed { .. })));

    let leftovers: Vec<_> = fs::read_dir(&scratch)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().starts_with("ord-"))
        .collect();
    assert!(leftovers.is_empty(), "leftover ord dirs: {leftovers:?}");

    let op = bound.operation().unwrap();
    let base2 = op.workspace().base().unwrap();
    let root2 = base2.root().root_inode().serial();
    assert!(lookup_serial(&base2, root2, b"big_dir").is_none());
    let kept_serial = lookup_serial(&base2, root2, b"keep.txt").unwrap();
    let kept_inode = base2.inode(kept_serial).unwrap().value;
    let mut out = Vec::new();
    Timing::disabled("apfs.subtree.removal", |scope| {
        read_all(
            op.ports(),
            kept_inode.content_root,
            &mut out,
            scope.child("file"),
        )
    })
    .0
    .unwrap();
    assert_eq!(out, b"root-kept\n");

    drop(op);
    bound.close().unwrap();
    owner.stop().unwrap();
    drop(opened);
    fixture.cleanup();
}
