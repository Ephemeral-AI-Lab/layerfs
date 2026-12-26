//! A3: the daemon's control Service with NFS serving (the native route's
//! mount entry). Every step is a control request through `execute_control`,
//! the function the daemon's control connection answers with: Mount (bind),
//! Attach (export + client mount helper), Status, Commit (client flush, then
//! the unchanged product Commit), Unmount (dirty refusal, reversible busy,
//! terminal) and ForceUnmount. The client mount itself is a recording helper
//! here (this host's kernel has no NFSv3 client); the protocol client of the
//! tests plays the kernel. The kernel-client run is in the A3 VM scripts.
use crate::client;
use crate::rig;
use client::{Client, MOUNT, NOENT};
use layerfs_daemon::workspace::{
    ExportServing, ExportServingConfig, Failure, Helper, Mounter, Service,
};
use layerfs_history::WorkspaceId;
use layerfs_protocol::daemon::{
    CommitControl, ControlCode, MountPhase, ReadyMount, Reply, Request, UnmountControl,
    WorkspaceToken,
};
use std::{
    fs,
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

const UID: u32 = 501;
const GID: u32 = 20;

fn temp(label: &str) -> PathBuf {
    std::env::temp_dir().join(format!("layerfs-nfs-d{}-{label}", std::process::id()))
}
/// A helper that appends `<what> <port> <dir> <export>` to `log`; it answers
/// "busy" (exit 32) while `busy` exists.
fn recording(what: &str, log: &Path, busy: Option<&Path>) -> Helper {
    let refuse = busy
        .map(|flag| {
            format!(
                "if [ -e {} ]; then echo 'umount: target is busy' >&2; exit 32; fi; ",
                flag.display()
            )
        })
        .unwrap_or_default();
    Helper(vec![
        "sh".into(),
        "-c".into(),
        format!(
            "{refuse}echo {what} {{port}} {{dir}} {{export}} >> {}",
            log.display()
        ),
    ])
}
/// The export path `log`'s mount helper was given for `ready`.
fn mounted_path(log: &Path, ready: &ReadyMount) -> String {
    let line = format!("mount {} {} ", ready.receipt.mount_id, ready.directory);
    let logged = fs::read_to_string(log).unwrap();
    let path = logged.lines().find_map(|logged| logged.strip_prefix(&line));
    path.expect("the mount helper's line").to_owned()
}
fn bind(service: &Service, tag: u8, branch: layerfs_history::BranchId) -> WorkspaceToken {
    let workspace = WorkspaceId::from_authority([tag; 32]).unwrap();
    match service
        .execute_control(&Request::Mount { workspace, branch })
        .unwrap()
        .reply
    {
        Reply::Bound { token, .. } => token,
        other => panic!("{other:?}"),
    }
}
fn attach(service: &Service, token: WorkspaceToken) -> ReadyMount {
    match service
        .execute_control(&Request::Attach(token))
        .unwrap()
        .reply
    {
        Reply::Ready(ready) => *ready,
        other => panic!("{other:?}"),
    }
}
fn phase(service: &Service, token: WorkspaceToken) -> MountPhase {
    match service
        .execute_control(&Request::Status(token))
        .unwrap()
        .reply
    {
        Reply::Status(status) => status.kernel.expect("kernel block").phase,
        other => panic!("{other:?}"),
    }
}
fn commit(service: &Service, token: WorkspaceToken) -> Reply {
    service
        .execute_control(&Request::Commit(CommitControl {
            caller: None,
            token,
            force: false,
            message: Some("over nfs".into()),
            expected: None,
        }))
        .unwrap()
        .reply
}
fn unmount(service: &Service, token: WorkspaceToken, discard: bool) -> Result<Reply, Failure> {
    service
        .execute_control(&Request::Unmount(UnmountControl { token, discard }))
        .map(|success| success.reply)
}
fn connect(ready: &ReadyMount) -> Client {
    let port = u16::try_from(ready.receipt.mount_id).unwrap();
    Client::connect(SocketAddr::from((Ipv4Addr::LOCALHOST, port)), UID, GID)
}

#[test]
fn workspace_control_over_the_nfs_route() {
    let source = temp("src");
    let work = temp("work");
    let mounts = temp("mounts");
    let log = temp("helpers.log");
    let busy = temp("busy");
    for path in [&source, &work, &mounts] {
        drop(fs::remove_dir_all(path));
    }
    drop(fs::remove_file(&log));
    fs::create_dir_all(source.join("src")).unwrap();
    fs::write(source.join("README.md"), b"base readme\n").unwrap();
    fs::write(source.join("src/lib.rs"), b"pub fn base() {}\n").unwrap();
    fs::write(source.join("gone.txt"), b"to be removed\n").unwrap();
    fs::create_dir_all(&mounts).unwrap();
    let rig = rig::Rig::new(&source, &work, Duration::from_secs(60));
    let mounter = Mounter {
        mount: recording("mount", &log, None),
        unmount: recording("unmount", &log, Some(&busy)),
        force: recording("force", &log, None),
        flush: Some(recording("flush", &log, None)),
    };
    let export = Arc::new(ExportServing::start(ExportServingConfig::new(
        mounts.clone(),
        UID,
        GID,
        mounter,
    )));
    let service = rig.service(export);
    assert!(service.serves_nfs());

    // Mount + Attach: Ready with an NFS receipt; the helper mounted it.
    let token = bind(&service, 31, rig.branch);
    let spill_dir = mounts
        .join(".appledouble")
        .join(token.namespace.to_string());
    fs::create_dir_all(&spill_dir).unwrap();
    let stale_spill = spill_dir.join("stale-from-crashed-daemon");
    fs::write(&stale_spill, b"stale").unwrap();
    assert_eq!(phase(&service, token), MountPhase::Unattached);
    let ready = attach(&service, token);
    assert!(
        !stale_spill.exists(),
        "Attach cleans any leftover companion spill directory"
    );
    assert_eq!(ready.receipt.abi_major, 0);
    assert_eq!(
        ready.directory,
        mounts.join(token.namespace.to_string()).to_str().unwrap()
    );
    assert!(Path::new(&ready.directory).is_dir());
    assert_eq!(phase(&service, token), MountPhase::Ready);
    let port = ready.receipt.mount_id;
    let logged = fs::read_to_string(&log).unwrap();
    let path = mounted_path(&log, &ready);
    assert_eq!(logged, format!("mount {port} {} {path}\n", ready.directory));
    // A second Attach of the same Workspace is refused before effects.
    assert!(service.execute_control(&Request::Attach(token)).is_err());

    // Writes through the export.
    let mut nfs = connect(&ready);
    let root = nfs.mnt(&path);
    let made = nfs.touch(&root, b"made.txt", 0o644).unwrap();
    nfs.write_all(&made.handle, 0, b"made over nfs\n", 8);
    let dir = nfs.mkdir(&root, b"newdir", 0o755).unwrap();
    let inner = nfs.touch(&dir.handle, b"inner.bin", 0o600).unwrap();
    nfs.write_all(&inner.handle, 0, &vec![7u8; 300_000], 65536);
    nfs.remove(&root, b"gone.txt").unwrap();
    let (src, _) = nfs.lookup(&root, b"src").unwrap();
    nfs.rename(&src, b"lib.rs", &dir.handle, b"lib.rs").unwrap();
    nfs.symlink(&root, b"link", b"newdir/lib.rs").unwrap();
    match service
        .execute_control(&Request::Status(token))
        .unwrap()
        .reply
    {
        Reply::Status(status) => {
            let block = status.kernel.unwrap();
            assert!(block.work.unwrap().served > 10, "{block:?}");
            assert!(status.local.unwrap().dirty_inodes > 0);
        }
        other => panic!("{other:?}"),
    }
    // Unmount refuses uncommitted changes, naming them; nothing closes.
    match unmount(&service, token, false).unwrap() {
        Reply::Dirty(report) => {
            assert!(report.paths.iter().any(|p| p == "/made.txt"), "{report:?}")
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(phase(&service, token), MountPhase::Ready);

    // Commit: the flush helper ran first, then the product Commit.
    match commit(&service, token) {
        Reply::Committed(_) => {}
        other => panic!("{other:?}"),
    }
    assert!(fs::read_to_string(&log)
        .unwrap()
        .contains(&format!("flush {port} ")));
    // The export keeps serving after the Commit.
    assert_eq!(nfs.read_all(&made.handle, 4096), b"made over nfs\n");

    // An independent view of the committed Branch.
    let view = rig.view([92; 32]);
    let viewer = rig.serve_view(
        std::net::TcpListener::bind("127.0.0.1:0").unwrap(),
        &view,
        UID,
        GID,
    );
    let mut reader = Client::connect(viewer.local_addr(), UID, GID);
    let view_root = reader.mnt("/");
    let (handle, _) = reader.walk_to(&view_root, "made.txt").unwrap();
    assert_eq!(reader.read_all(&handle, 4096), b"made over nfs\n");
    let (handle, attr) = reader.walk_to(&view_root, "newdir/inner.bin").unwrap();
    assert_eq!((attr.size, attr.mode & 0o777), (300_000, 0o600));
    assert_eq!(reader.read_all(&handle, 65536), vec![7u8; 300_000]);
    let (handle, _) = reader.walk_to(&view_root, "newdir/lib.rs").unwrap();
    assert_eq!(reader.read_all(&handle, 4096), b"pub fn base() {}\n");
    assert_eq!(
        reader.walk_to(&view_root, "gone.txt").map(|_| ()),
        Err(NOENT)
    );
    assert_eq!(
        reader.walk_to(&view_root, "src/lib.rs").map(|_| ()),
        Err(NOENT)
    );
    let (handle, _) = reader.walk_to(&view_root, "link").unwrap();
    assert_eq!(reader.readlink(&handle).unwrap(), b"newdir/lib.rs");
    drop(reader);
    viewer.stop();
    rig.close_view(view);

    // A busy client mount is the reversible answer: still Ready, serving.
    fs::write(&busy, b"").unwrap();
    let refused = unmount(&service, token, true).unwrap_err();
    assert!(format!("{refused:?}").contains("busy"), "{refused:?}");
    assert_eq!(phase(&service, token), MountPhase::Ready);
    assert_eq!(nfs.read_all(&made.handle, 4096), b"made over nfs\n");
    fs::remove_file(&busy).unwrap();

    // Terminal unmount: client unmount, export stopped, engine mount
    // revoked, directory removed, Workspace closed.
    let held = service.export_held(token).unwrap();
    assert_eq!(
        unmount(&service, token, true).unwrap(),
        Reply::Unmounted(token)
    );
    assert!(!Path::new(&ready.directory).exists());
    assert!(!spill_dir.exists());
    let released = service.export_released(token).unwrap();
    assert_eq!(released.lookups, held.lookups);
    assert_eq!(released.retained, 0);
    drop(nfs);
    assert!(service.execute_control(&Request::Status(token)).is_err());

    // ForceUnmount of a second Workspace with uncommitted changes.
    let second = bind(&service, 32, rig.branch);
    let ready2 = attach(&service, second);
    let mut nfs = connect(&ready2);
    let root = nfs.mnt(&mounted_path(&log, &ready2));
    nfs.touch(&root, b"lost.txt", 0o644).unwrap();
    match service
        .execute_control(&Request::ForceUnmount {
            token: second,
            relinquish_unknown: false,
        })
        .unwrap()
        .reply
    {
        Reply::ForceUnmounted(done) => assert_eq!(done.token, second),
        other => panic!("{other:?}"),
    }
    assert!(!Path::new(&ready2.directory).exists());
    drop(nfs);
    let logged = fs::read_to_string(&log).unwrap();
    println!("HELPERS\n{logged}");
    assert_eq!(
        logged.lines().filter(|l| l.starts_with("mount ")).count(),
        2
    );
    assert_eq!(
        logged.lines().filter(|l| l.starts_with("unmount ")).count(),
        1
    );
    assert_eq!(
        logged.lines().filter(|l| l.starts_with("force ")).count(),
        1
    );

    drop(service);
    let (_, outstanding) = rig.stop(released);
    assert_eq!(outstanding, 0);
    for path in [&source, &mounts] {
        fs::remove_dir_all(path).unwrap();
    }
    fs::remove_file(&log).unwrap();
}

/// Each Attach serves its Workspace under a path of its own, 128 random bits
/// that only the mount helper is given: MNT of `/`, of a shorter path or of
/// another export's path is refused, EXPORT lists nothing, and neither Ready
/// nor Status shows the path.
#[test]
fn an_export_is_mounted_by_its_own_path_alone() {
    let source = temp("path-src");
    let work = temp("path-work");
    let mounts = temp("path-mounts");
    let log = temp("path-helpers.log");
    for path in [&source, &work, &mounts] {
        drop(fs::remove_dir_all(path));
    }
    drop(fs::remove_file(&log));
    fs::create_dir_all(&source).unwrap();
    fs::write(source.join("README.md"), b"base readme\n").unwrap();
    fs::create_dir_all(&mounts).unwrap();
    let rig = rig::Rig::new(&source, &work, Duration::from_secs(60));
    let mounter = Mounter {
        mount: recording("mount", &log, None),
        unmount: recording("unmount", &log, None),
        force: recording("force", &log, None),
        flush: None,
    };
    let config = ExportServingConfig::new(mounts.clone(), UID, GID, mounter);
    let service = rig.service(Arc::new(ExportServing::start(config)));
    let tokens = [
        bind(&service, 91, rig.branch),
        bind(&service, 92, rig.branch),
    ];
    let mounted = tokens.map(|token| attach(&service, token));
    let paths = [
        mounted_path(&log, &mounted[0]),
        mounted_path(&log, &mounted[1]),
    ];
    assert_ne!(paths[0], paths[1]);
    for (at, ready) in mounted.iter().enumerate() {
        let path = &paths[at];
        let drawn = path.strip_prefix('/').expect("an absolute path");
        assert_eq!(drawn.len(), 32);
        assert!(drawn.bytes().all(|digit| digit.is_ascii_hexdigit()));

        let mut nfs = connect(ready);
        for other in ["/", "", &path[..32], &paths[1 - at]] {
            assert_eq!(nfs.try_mnt(other), Err(NOENT), "{other:?}");
        }
        let (accepted, exports) = nfs.call(MOUNT, 5, &[]);
        assert_eq!((accepted, exports), (0, vec![0; 4]), "an empty list");
        let root = nfs.mnt(path);
        let (file, _) = nfs.lookup(&root, b"README.md").unwrap();
        assert_eq!(nfs.read_all(&file, 4096), b"base readme\n");

        let status = service
            .execute_control(&Request::Status(tokens[at]))
            .unwrap()
            .reply;
        assert!(!format!("{ready:?} {status:?}").contains(drawn));
    }
    for token in tokens {
        assert_eq!(
            unmount(&service, token, true).unwrap(),
            Reply::Unmounted(token)
        );
    }
    drop(service);
    drop(rig);
    for path in [&source, &work, &mounts] {
        drop(fs::remove_dir_all(path));
    }
    drop(fs::remove_file(&log));
}

/// The host's own client mounts the export's path, not `/`.
#[test]
fn the_host_client_mounts_the_exports_path() {
    let words = Mounter::host().mount.0;
    let from: Vec<_> = (words.iter())
        .filter(|word| word.starts_with("127.0.0.1:"))
        .collect();
    assert_eq!(from, ["127.0.0.1:{export}"]);
}

/// A mount helper that fails names what it could not mount. The refusal
/// keeps its words without the path, also where the bound on a helper's
/// output (2,048 bytes) cuts the path short.
#[test]
fn a_refused_mount_does_not_tell_the_path() {
    let source = temp("told-src");
    let work = temp("told-work");
    let mounts = temp("told-mounts");
    let told = temp("told-path");
    for path in [&source, &work, &mounts] {
        drop(fs::remove_dir_all(path));
    }
    fs::create_dir_all(&source).unwrap();
    fs::create_dir_all(&mounts).unwrap();
    let rig = rig::Rig::new(&source, &work, Duration::from_secs(60));
    for (tag, says, shown) in [
        (
            93,
            "echo 'mount_nfs: {export} from 127.0.0.1:{export} refused' >&2",
            "mount_nfs: /<hidden> from 127.0.0.1:/<hidden> refused",
        ),
        (94, "printf '%02040d{export}' 0 >&2", "000/"),
    ] {
        let mounter = Mounter {
            mount: Helper(vec![
                "sh".into(),
                "-c".into(),
                format!("echo {{export}} > {}; {says}; exit 1", told.display()),
            ]),
            unmount: Helper::words("true").unwrap(),
            force: Helper::words("true").unwrap(),
            flush: None,
        };
        let config = ExportServingConfig::new(mounts.clone(), UID, GID, mounter);
        let service = rig.service(Arc::new(ExportServing::start(config)));
        let token = bind(&service, tag, rig.branch);
        let refused = match service.execute_control(&Request::Attach(token)) {
            Err(failure) => format!("{failure:?}"),
            Ok(done) => panic!("{:?}", done.reply),
        };
        let path = fs::read_to_string(&told).unwrap();
        let drawn = path.trim().trim_start_matches('/');
        assert_eq!(drawn.len(), 32);
        assert!(refused.contains("attach:mount"), "{refused}");
        assert!(refused.contains(shown), "{refused}");
        assert!(!refused.contains(&drawn[..7]), "{refused}");
        drop(service);
    }
    drop(rig);
    for path in [&source, &work, &mounts] {
        drop(fs::remove_dir_all(path));
    }
    drop(fs::remove_file(&told));
}

/// A daemon that ended without unmounting leaves the companions' scratch
/// directories in its own directory. Its successor clears them before
/// serving anything. The mount home may be shared with other daemons (D5):
/// their mounts and folders there are never forced off or removed.
#[test]
fn startup_reclaim_clears_only_its_own_spill_and_leaves_the_shared_home() {
    let mounts = temp("reclaim-mounts");
    let own = temp("reclaim-own");
    let log = temp("reclaim-helpers.log");
    let table = temp("reclaim-table");
    for path in [&mounts, &own] {
        drop(fs::remove_dir_all(path));
    }
    drop(fs::remove_file(&log));
    fs::create_dir_all(own.join("appledouble/7")).unwrap();
    fs::write(own.join("appledouble/7/stale"), b"stale").unwrap();
    // Another daemon's live mount point and an empty folder of a mount it
    // is attaching right now; the old sweep forced the first off and
    // removed the second.
    fs::create_dir_all(mounts.join("other")).unwrap();
    fs::create_dir_all(mounts.join("attaching")).unwrap();
    fs::create_dir_all(mounts.join("kept")).unwrap();
    fs::write(mounts.join("kept/note"), b"keep").unwrap();
    fs::write(&table, format!("{}\n", mounts.join("other").display())).unwrap();
    let mut config = ExportServingConfig::new(
        mounts.clone(),
        UID,
        GID,
        Mounter {
            mount: recording("mount", &log, None),
            unmount: recording("unmount", &log, None),
            force: recording("force", &log, None),
            flush: None,
        },
    );
    config.mount_table = Some(table.clone());
    config.spill_root = own.join("appledouble");
    let export = ExportServing::start(config);
    let lines = export.reclaim();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].starts_with("removed leftovers under "),
        "{lines:?}"
    );
    assert!(!own.join("appledouble").exists());
    assert!(
        !log.exists(),
        "no helper ran: {:?}",
        fs::read_to_string(&log)
    );
    assert!(mounts.join("other").is_dir());
    assert!(mounts.join("attaching").is_dir());
    assert_eq!(fs::read(mounts.join("kept/note")).unwrap(), b"keep");
    for path in [&mounts, &own] {
        drop(fs::remove_dir_all(path));
    }
    drop(fs::remove_file(&table));
}

/// An explicit mount target (host mode `--path`): a non-empty directory, a
/// file and a symbolic link are refused `Invalid` at `attach:target` before
/// any effect (no helper runs, the entry stays attachable); an empty
/// directory is adopted under its canonical path, mounted on and kept at
/// unmount, and the mount home gains no folder.
#[test]
fn an_explicit_target_is_adopted_and_kept() {
    let source = temp("target-src");
    let work = temp("target-work");
    let mounts = temp("target-mounts");
    let places = temp("target-places");
    let log = temp("target-helpers.log");
    for path in [&source, &work, &mounts, &places] {
        drop(fs::remove_dir_all(path));
    }
    drop(fs::remove_file(&log));
    fs::create_dir_all(&source).unwrap();
    fs::write(source.join("README.md"), b"base readme\n").unwrap();
    fs::create_dir_all(&mounts).unwrap();
    fs::create_dir_all(places.join("full")).unwrap();
    fs::write(places.join("full/note"), b"x").unwrap();
    fs::write(places.join("file"), b"x").unwrap();
    fs::create_dir_all(places.join("empty")).unwrap();
    std::os::unix::fs::symlink(places.join("empty"), places.join("link")).unwrap();
    let rig = rig::Rig::new(&source, &work, Duration::from_secs(60));
    let mounter = Mounter {
        mount: recording("mount", &log, None),
        unmount: recording("unmount", &log, None),
        force: recording("force", &log, None),
        flush: Some(recording("flush", &log, None)),
    };
    let mut config = ExportServingConfig::new(mounts.clone(), UID, GID, mounter);
    config.spill_root = work.join("appledouble");
    let service = rig.service(Arc::new(ExportServing::start(config)));
    let token = bind(&service, 61, rig.branch);
    let attach_at = |target: &Path| {
        service.execute_control(&Request::AttachWith {
            token,
            writeback: false,
            name: None,
            target: Some(target.display().to_string()),
            allow_other: false,
        })
    };
    for refused in ["full", "file", "link", "missing"] {
        match attach_at(&places.join(refused)) {
            Err(Failure::Kernel(kernel)) => {
                assert_eq!(kernel.code, ControlCode::Invalid, "{refused}");
                assert_eq!(kernel.phase, "attach:target", "{refused}");
            }
            other => panic!("{refused}: {other:?}"),
        }
        assert_eq!(phase(&service, token), MountPhase::Unattached, "{refused}");
    }
    assert!(!log.exists(), "no helper ran before the refusals");
    let ready = match attach_at(&places.join("empty")).unwrap().reply {
        Reply::Ready(ready) => *ready,
        other => panic!("{other:?}"),
    };
    let canonical = fs::canonicalize(places.join("empty")).unwrap();
    assert_eq!(Path::new(&ready.directory), canonical);
    assert_eq!(fs::read_dir(&mounts).unwrap().count(), 0);
    match unmount(&service, token, true).unwrap() {
        Reply::Unmounted(_) => {}
        other => panic!("{other:?}"),
    }
    assert!(canonical.is_dir(), "an adopted target is kept");
    let helpers = fs::read_to_string(&log).unwrap();
    assert!(
        helpers.contains(&format!(
            "mount {} {}",
            ready.receipt.mount_id,
            canonical.display()
        )),
        "{helpers}"
    );
    assert!(helpers.contains("unmount "), "{helpers}");
    drop(service);
    drop(rig);
    for path in [&source, &work, &mounts, &places] {
        drop(fs::remove_dir_all(path));
    }
    drop(fs::remove_file(&log));
}

/// One explicit mount target is held by one Workspace at a time, from its
/// check to its detach: a second attach to it (by any spelling) is refused
/// `Invalid` at `attach:target` before any helper runs, whether it comes
/// after the first or races it; once the first is unmounted it is free.
/// (The recording helper mounts nothing, so only the hold can refuse.)
#[test]
fn an_explicit_target_is_held_by_one_workspace() {
    let source = temp("held-src");
    let work = temp("held-work");
    let mounts = temp("held-mounts");
    let places = temp("held-places");
    let log = temp("held-helpers.log");
    for path in [&source, &work, &mounts, &places] {
        drop(fs::remove_dir_all(path));
    }
    drop(fs::remove_file(&log));
    fs::create_dir_all(&source).unwrap();
    fs::write(source.join("README.md"), b"base readme\n").unwrap();
    fs::create_dir_all(&mounts).unwrap();
    fs::create_dir_all(places.join("one")).unwrap();
    fs::create_dir_all(places.join("race")).unwrap();
    let rig = rig::Rig::new(&source, &work, Duration::from_secs(60));
    let mounter = Mounter {
        mount: recording("mount", &log, None),
        unmount: recording("unmount", &log, None),
        force: recording("force", &log, None),
        flush: Some(recording("flush", &log, None)),
    };
    let mut config = ExportServingConfig::new(mounts.clone(), UID, GID, mounter);
    config.spill_root = work.join("appledouble");
    let service = rig.service(Arc::new(ExportServing::start(config)));
    let attach_at = |token: WorkspaceToken, target: &Path| {
        service.execute_control(&Request::AttachWith {
            token,
            writeback: false,
            name: None,
            target: Some(target.display().to_string()),
            allow_other: false,
        })
    };
    let held = |outcome: Result<_, Failure>, what: &str| match outcome {
        Err(Failure::Kernel(kernel)) => {
            assert_eq!(
                (kernel.code, kernel.phase),
                (ControlCode::Invalid, "attach:target"),
                "{what}"
            );
            assert!(
                kernel.detail.contains("held by another"),
                "{what}: {kernel:?}"
            );
        }
        other => panic!("{what}: {other:?}"),
    };
    // Sequential: the second attach, by the same and by another spelling.
    let (first, second) = (
        bind(&service, 81, rig.branch),
        bind(&service, 82, rig.branch),
    );
    assert!(matches!(
        attach_at(first, &places.join("one")).unwrap().reply,
        Reply::Ready(_)
    ));
    let mounted = fs::read_to_string(&log).unwrap().lines().count();
    held(attach_at(second, &places.join("one")), "same spelling");
    held(
        attach_at(second, &places.join("race/../one")),
        "another spelling",
    );
    assert_eq!(phase(&service, second), MountPhase::Unattached);
    assert_eq!(fs::read_to_string(&log).unwrap().lines().count(), mounted);
    assert!(matches!(
        unmount(&service, first, true).unwrap(),
        Reply::Unmounted(_)
    ));
    // Released at the detach: the other Workspace takes it now.
    assert!(matches!(
        attach_at(second, &places.join("one")).unwrap().reply,
        Reply::Ready(_)
    ));
    assert!(matches!(
        unmount(&service, second, true).unwrap(),
        Reply::Unmounted(_)
    ));
    // Concurrent: two attaches race for one target; exactly one holds it.
    let tokens = [
        bind(&service, 83, rig.branch),
        bind(&service, 84, rig.branch),
    ];
    let barrier = std::sync::Barrier::new(2);
    let outcomes: Vec<_> = std::thread::scope(|scope| {
        let racers: Vec<_> = (tokens.iter())
            .map(|&token| {
                let (barrier, attach_at, places) = (&barrier, &attach_at, &places);
                scope.spawn(move || {
                    barrier.wait();
                    attach_at(token, &places.join("race"))
                })
            })
            .collect();
        racers
            .into_iter()
            .map(|racer| racer.join().unwrap())
            .collect()
    });
    let won: Vec<_> = (tokens.iter().zip(outcomes))
        .filter_map(|(&token, outcome)| match outcome {
            Ok(success) => {
                assert!(matches!(success.reply, Reply::Ready(_)));
                Some(token)
            }
            refused => {
                held(refused, "race");
                None
            }
        })
        .collect();
    assert_eq!(won.len(), 1, "exactly one attach holds the target");
    assert!(matches!(
        unmount(&service, won[0], true).unwrap(),
        Reply::Unmounted(_)
    ));
    drop(service);
    drop(rig);
    for path in [&source, &work, &mounts, &places] {
        drop(fs::remove_dir_all(path));
    }
    drop(fs::remove_file(&log));
}
