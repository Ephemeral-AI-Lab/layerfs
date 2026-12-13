//! A merged Commit on a mounted APFSX Workspace patches only the paths the
//! other writer changed: untouched files and directories keep their inodes
//! and open descriptors, and a failed patch is reported, never a success.

use crate::fixture::Fixture;
use layerfs_daemon::application::internals::apfs::{
    lazy_oracle_enabled, plan_direct_commit, produce_direct_root, scan_live, DirectPlan, Manifest,
};
use layerfs_daemon::store::{BoundWorkspace, CommitOptions};
use layerfs_daemon::workspace::{ExportServing, ExportServingConfig, Helper, Mounter, Service};
use layerfs_history::{BranchId, CommitOutcome, WorkspaceId};
use layerfs_protocol::daemon::{CommitControl, Reply, Request, UnmountControl, WorkspaceToken};
use layerfs_store_service::store::BindRequest;
use std::collections::BTreeMap;
use std::fs::{self, File, FileTimes, OpenOptions, Permissions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

const BULK: usize = 1000;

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

/// A manifest of `work` whose serials are the bound Workspace's base serials.
fn manifest_of(work: &Path, bound: &BoundWorkspace) -> Manifest {
    let op = bound.operation().unwrap();
    let base = op.workspace().base().unwrap();
    let root_serial = base.root().root_inode().serial();
    let live = scan_live(work).unwrap();
    let mut entries = BTreeMap::new();
    for (rel, entry) in &live.entries {
        let mut copy = entry.clone();
        copy.serial = lookup_serial(&base, root_serial, rel)
            .unwrap_or_else(|| panic!("{} not in base", String::from_utf8_lossy(rel)));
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

/// Commits what `edit` changes in the plain directory `work` through
/// `bound`, as another writer on the same Branch.
fn commit_other(bound: &BoundWorkspace, work: &Path, scratch: &Path, edit: impl FnOnce(&Path)) {
    let manifest = manifest_of(work, bound);
    edit(work);
    let DirectPlan::Changed(plan) = plan_direct_commit(work, &manifest, bound).unwrap() else {
        panic!("other writer changed nothing");
    };
    let (work, scratch) = (work.to_path_buf(), scratch.to_path_buf());
    let res = bound
        .commit_direct(
            &CommitOptions {
                message: Some("other writer".to_owned()),
                ..Default::default()
            },
            true,
            move |ctx, consumer| produce_direct_root(&work, &scratch, &plan, ctx, consumer),
        )
        .unwrap();
    assert!(
        matches!(res.history, Some(CommitOutcome::Committed { .. })),
        "{:?}",
        res.history
    );
}

fn build_initial(root: &Path) {
    let m = root.join("m");
    fs::create_dir_all(m.join("keep/deep")).unwrap();
    fs::write(m.join("keep/stable.txt"), b"stable\n").unwrap();
    fs::write(m.join("keep/deep/a.txt"), b"a\n").unwrap();
    fs::write(m.join("f2d"), b"file\n").unwrap();
    fs::create_dir(m.join("d2f")).unwrap();
    fs::write(m.join("d2f/x.txt"), b"x\n").unwrap();
    fs::write(m.join("gone.txt"), b"gone\n").unwrap();
    fs::create_dir(m.join("gonedir")).unwrap();
    fs::write(m.join("gonedir/y.txt"), b"y\n").unwrap();
    fs::write(m.join("perm.txt"), b"perm\n").unwrap();
    fs::set_permissions(m.join("perm.txt"), Permissions::from_mode(0o644)).unwrap();
    fs::write(m.join("mtime.txt"), b"mtime\n").unwrap();
    fs::write(m.join("edit.txt"), b"old\n").unwrap();
    fs::write(m.join("h1"), b"h\n").unwrap();
    fs::create_dir(m.join("locked")).unwrap();
    fs::write(m.join("locked/z.txt"), b"z\n").unwrap();
    fs::set_permissions(m.join("locked"), Permissions::from_mode(0o500)).unwrap();
    symlink("keep/stable.txt", m.join("sym")).unwrap();
}

fn other_changes(root: &Path) {
    let m = root.join("m");
    fs::remove_file(m.join("f2d")).unwrap();
    fs::create_dir(m.join("f2d")).unwrap();
    fs::write(m.join("f2d/inner.txt"), b"inner\n").unwrap();
    fs::remove_dir_all(m.join("d2f")).unwrap();
    fs::write(m.join("d2f"), b"now a file\n").unwrap();
    fs::remove_file(m.join("gone.txt")).unwrap();
    fs::remove_dir_all(m.join("gonedir")).unwrap();
    fs::set_permissions(m.join("perm.txt"), Permissions::from_mode(0o600)).unwrap();
    OpenOptions::new()
        .write(true)
        .open(m.join("mtime.txt"))
        .unwrap()
        .set_times(
            FileTimes::new()
                .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000)),
        )
        .unwrap();
    fs::write(m.join("edit.txt"), b"new content\n").unwrap();
    fs::hard_link(m.join("h1"), m.join("h2")).unwrap();
    let mut h1 = OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(m.join("h1"))
        .unwrap();
    h1.write_all(b"linked\n").unwrap();
    drop(h1);
    fs::set_permissions(m.join("locked"), Permissions::from_mode(0o700)).unwrap();
    fs::write(m.join("locked/new.txt"), b"new\n").unwrap();
    fs::write(m.join("locked/z.txt"), b"z2\n").unwrap();
    fs::set_permissions(m.join("locked"), Permissions::from_mode(0o500)).unwrap();
    fs::remove_file(m.join("sym")).unwrap();
    symlink("keep/deep/a.txt", m.join("sym")).unwrap();
    symlink("edit.txt", m.join("newsym")).unwrap();
    fs::create_dir_all(m.join("added/sub")).unwrap();
    fs::write(m.join("added/sub/file.txt"), b"added\n").unwrap();
}

fn commit(service: &Service, token: WorkspaceToken, message: &str) -> Result<Reply, String> {
    service
        .execute_control(&Request::Commit(CommitControl {
            token,
            force: false,
            message: Some(message.into()),
            expected: None,
        }))
        .map(|success| success.reply)
        .map_err(|failure| format!("{failure:?}"))
}

fn ino(path: &Path) -> u64 {
    fs::symlink_metadata(path).unwrap().ino()
}

fn chflags(flag: &str, path: &Path) {
    let status = Command::new("/usr/bin/chflags")
        .arg(flag)
        .arg(path)
        .status()
        .unwrap();
    assert!(status.success(), "chflags {flag} {}", path.display());
}

struct MountGuard<'a> {
    service: &'a Service,
    token: Option<WorkspaceToken>,
    locked: Option<PathBuf>,
}

impl Drop for MountGuard<'_> {
    fn drop(&mut self) {
        if let Some(path) = self.locked.take() {
            let _ = Command::new("/usr/bin/chflags")
                .arg("nouchg")
                .arg(path)
                .status();
        }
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

/// A daemon serving APFSX from `f`'s Store, as the daemon tests build one
/// (no cold-NFS routing: a root over 160 MiB attaches Lazy HTTP).
fn apfs_service(f: &Fixture, mounts: &str) -> Service {
    let mounts = f.host.directory.join(mounts);
    fs::create_dir_all(&mounts).unwrap();
    let helper = Helper(vec!["/usr/bin/true".into()]);
    let mut cfg = ExportServingConfig::new(
        mounts,
        nix::unistd::getuid().as_raw(),
        nix::unistd::getgid().as_raw(),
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
    Service::with_export(f.installed.opened.store.clone(), &f.owner, export)
}

fn branch_of(f: &Fixture) -> BranchId {
    BranchId::from_bytes(f.host.project.manifest.branch).unwrap()
}

fn mount(service: &Service, branch: BranchId, tag: u8) -> (MountGuard<'_>, PathBuf) {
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
        locked: None,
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

/// Another writer's Workspace on `branch`, bound at its current head.
fn bind(f: &Fixture, branch: BranchId, tag: u8) -> BoundWorkspace {
    f.installed
        .opened
        .store
        .bind(
            f.owner.client(),
            BindRequest {
                branch,
                workspace: WorkspaceId::from_authority([tag; 32]).unwrap(),
            },
        )
        .unwrap()
        .workspace
}

#[test]
fn merged_install_patches_only_changed_paths_and_reports_a_failed_patch() {
    let f = Fixture::new("apfs-merge");
    let service = apfs_service(&f, "mounts");
    let branch = branch_of(&f);
    let (mut guard, mount) = mount(&service, branch, 81);
    let token = guard.token.unwrap();
    let m = mount.join("m");
    build_initial(&mount);
    fs::create_dir(m.join("bulk")).unwrap();
    for i in 0..BULK {
        fs::write(m.join(format!("bulk/f{i:04}.txt")), format!("{i}\n")).unwrap();
    }
    let first = commit(&service, token, "first").unwrap();
    assert!(
        matches!(first, Reply::Committed(CommitOutcome::Committed { .. })),
        "{first:?}"
    );

    // Another writer on the same Branch changes every kind of entry.
    let other = bind(&f, branch, 82);
    let (work, scratch) = (f.host.directory.join("w2"), f.host.directory.join("s2"));
    fs::create_dir_all(&scratch).unwrap();
    build_initial(&work);
    commit_other(&other, &work, &scratch, other_changes);

    let kept = [
        "keep",
        "keep/stable.txt",
        "keep/deep",
        "keep/deep/a.txt",
        "edit.txt",
        "h1",
        "locked",
        "locked/z.txt",
        "perm.txt",
        "mtime.txt",
        "bulk",
        "bulk/f0000.txt",
        "bulk/f0999.txt",
    ];
    let before: Vec<u64> = kept.iter().map(|rel| ino(&m.join(rel))).collect();
    let mut held = File::open(m.join("keep/stable.txt")).unwrap();
    let held_dir = File::open(m.join("keep")).unwrap();
    fs::write(m.join("mine.txt"), b"mine\n").unwrap();

    let started = Instant::now();
    let merged = commit(&service, token, "merge with other writer").unwrap();
    let took = started.elapsed();
    eprintln!("merged commit over {BULK}+ files: {took:?}");
    assert!(matches!(merged, Reply::MergeCommitted(_)), "{merged:?}");

    let after: Vec<u64> = kept.iter().map(|rel| ino(&m.join(rel))).collect();
    assert_eq!(before, after, "inodes of {kept:?} changed");
    assert_eq!(held.metadata().unwrap().nlink(), 1);
    assert_eq!(
        held.metadata().unwrap().ino(),
        ino(&m.join("keep/stable.txt"))
    );
    let mut text = String::new();
    held.seek(SeekFrom::Start(0)).unwrap();
    held.read_to_string(&mut text).unwrap();
    assert_eq!(text, "stable\n");
    assert_eq!(held_dir.metadata().unwrap().ino(), ino(&m.join("keep")));

    let read = |rel: &str| fs::read_to_string(m.join(rel)).unwrap();
    assert!(m.join("f2d").is_dir());
    assert_eq!(read("f2d/inner.txt"), "inner\n");
    assert!(fs::symlink_metadata(m.join("d2f")).unwrap().is_file());
    assert_eq!(read("d2f"), "now a file\n");
    assert!(!m.join("gone.txt").exists());
    assert!(!m.join("gonedir").exists());
    let mode = |rel: &str| fs::symlink_metadata(m.join(rel)).unwrap().mode() & 0o7777;
    assert_eq!(mode("perm.txt"), 0o600);
    assert_eq!(
        fs::metadata(m.join("mtime.txt")).unwrap().mtime(),
        1_600_000_000
    );
    assert_eq!(read("edit.txt"), "new content\n");
    assert_eq!(ino(&m.join("h1")), ino(&m.join("h2")));
    assert_eq!(fs::metadata(m.join("h1")).unwrap().nlink(), 2);
    assert_eq!(read("h2"), "linked\n");
    assert_eq!(mode("locked"), 0o500);
    assert_eq!(read("locked/new.txt"), "new\n");
    assert_eq!(read("locked/z.txt"), "z2\n");
    assert_eq!(
        fs::read_link(m.join("sym")).unwrap(),
        Path::new("keep/deep/a.txt")
    );
    assert_eq!(
        fs::read_link(m.join("newsym")).unwrap(),
        Path::new("edit.txt")
    );
    assert_eq!(read("added/sub/file.txt"), "added\n");
    assert_eq!(read("mine.txt"), "mine\n");
    assert_eq!(read("bulk/f0999.txt"), "999\n");

    // The patched tree is exactly what the Workspace now records.
    let again = commit(&service, token, "nothing changed").unwrap();
    assert!(
        matches!(again, Reply::Committed(CommitOutcome::UpToDate { .. })),
        "{again:?}"
    );

    // A patch step that fails is reported, and later Commits are refused.
    let third = bind(&f, branch, 83);
    let (work3, scratch3) = (f.host.directory.join("w3"), f.host.directory.join("s3"));
    fs::create_dir_all(work3.join("m/keep")).unwrap();
    fs::create_dir_all(&scratch3).unwrap();
    fs::write(work3.join("m/keep/stable.txt"), b"stable\n").unwrap();
    commit_other(&third, &work3, &scratch3, |w| {
        fs::write(w.join("m/keep/stable.txt"), b"changed elsewhere\n").unwrap();
    });
    let stuck = m.join("keep/stable.txt");
    chflags("uchg", &stuck);
    guard.locked = Some(stuck.clone());
    fs::write(m.join("mine2.txt"), b"mine2\n").unwrap();
    let failed = commit(&service, token, "merge into a locked file").unwrap_err();
    assert!(failed.contains("apfs merged install"), "{failed}");
    assert_eq!(ino(&m.join("keep/deep/a.txt")), before[3]);
    let refused = commit(&service, token, "after a failed install").unwrap_err();
    assert!(refused.contains("out of sync"), "{refused}");

    chflags("nouchg", &stuck);
    guard.locked = None;
    drop(held);
    drop(held_dir);
    drop(guard);
    for bound in [other, third] {
        bound.close().unwrap();
    }
    drop(service);
    fs::set_permissions(work.join("m/locked"), Permissions::from_mode(0o700)).unwrap();
    f.cleanup();
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap()
}

fn build_mixed(root: &Path) {
    let m = root.join("m");
    fs::create_dir_all(m.join("keep/deep")).unwrap();
    fs::write(m.join("keep/stable.txt"), b"stable\n").unwrap();
    fs::write(m.join("keep/deep/a.txt"), b"a\n").unwrap();
    // Renamed over a hard-linked target: `source` has no other name,
    // `source2` keeps `zsource2_alias`.
    fs::write(m.join("source"), b"source-old\n").unwrap();
    fs::write(m.join("victim"), b"victim-old\n").unwrap();
    fs::hard_link(m.join("victim"), m.join("victim_alias")).unwrap();
    fs::write(m.join("source2"), b"source2-old\n").unwrap();
    fs::hard_link(m.join("source2"), m.join("zsource2_alias")).unwrap();
    fs::write(m.join("victim2"), b"victim2-old\n").unwrap();
    fs::hard_link(m.join("victim2"), m.join("victim2_alias")).unwrap();
    fs::write(m.join("h1"), b"h-old\n").unwrap();
    fs::write(m.join("f2d"), b"file\n").unwrap();
    fs::create_dir(m.join("d2f")).unwrap();
    fs::write(m.join("d2f/x"), b"x\n").unwrap();
    symlink("victim_alias", m.join("sym")).unwrap();
    fs::write(m.join("Case.txt"), b"case\n").unwrap();
    fs::write(m.join("\u{e9}.txt"), b"unicode\n").unwrap();
    fs::create_dir(m.join("emptygone")).unwrap();
    fs::create_dir(m.join("emptystay")).unwrap();
    fs::write(m.join("perm"), b"perm\n").unwrap();
    fs::write(m.join("mtime"), b"mtime\n").unwrap();
    fs::create_dir_all(m.join("locked/sub")).unwrap();
    fs::write(m.join("locked/sub/file"), b"locked\n").unwrap();
    fs::set_permissions(m.join("locked/sub"), Permissions::from_mode(0o500)).unwrap();
    fs::set_permissions(m.join("locked"), Permissions::from_mode(0o500)).unwrap();
}

fn other_mixed(root: &Path) {
    let m = root.join("m");
    fs::write(m.join("source"), b"source-new\n").unwrap();
    fs::rename(m.join("source"), m.join("victim")).unwrap();
    fs::write(m.join("source2"), b"source2-new\n").unwrap();
    fs::rename(m.join("source2"), m.join("victim2")).unwrap();
    fs::hard_link(m.join("h1"), m.join("h2")).unwrap();
    fs::write(m.join("h1"), b"h-new\n").unwrap();
    fs::remove_file(m.join("f2d")).unwrap();
    fs::create_dir(m.join("f2d")).unwrap();
    fs::write(m.join("f2d/inner"), b"inner\n").unwrap();
    fs::remove_dir_all(m.join("d2f")).unwrap();
    fs::write(m.join("d2f"), b"file now\n").unwrap();
    fs::remove_file(m.join("sym")).unwrap();
    symlink("keep/stable.txt", m.join("sym")).unwrap();
    fs::rename(m.join("Case.txt"), m.join("case.txt")).unwrap();
    fs::rename(m.join("\u{e9}.txt"), m.join("e\u{301}.txt")).unwrap();
    fs::remove_dir(m.join("emptygone")).unwrap();
    fs::create_dir(m.join("emptynew")).unwrap();
    fs::set_permissions(m.join("perm"), Permissions::from_mode(0o600)).unwrap();
    OpenOptions::new()
        .write(true)
        .open(m.join("mtime"))
        .unwrap()
        .set_times(
            FileTimes::new()
                .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000)),
        )
        .unwrap();
    fs::set_permissions(m.join("locked"), Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(m.join("locked/sub"), Permissions::from_mode(0o700)).unwrap();
    fs::remove_dir_all(m.join("locked")).unwrap();
    fs::create_dir(m.join("lockednew")).unwrap();
    fs::write(m.join("lockednew/file"), b"new locked\n").unwrap();
    fs::set_permissions(m.join("lockednew"), Permissions::from_mode(0o500)).unwrap();
}

#[test]
fn merged_rename_over_a_hardlinked_target_keeps_the_target_s_other_names() {
    let f = Fixture::new("apfs-merge-rename");
    let service = apfs_service(&f, "mounts");
    let branch = branch_of(&f);
    let (guard, mount) = mount(&service, branch, 181);
    let token = guard.token.unwrap();
    let m = mount.join("m");
    build_mixed(&mount);
    let first = commit(&service, token, "first").unwrap();
    assert!(
        matches!(first, Reply::Committed(CommitOutcome::Committed { .. })),
        "{first:?}"
    );

    let other = bind(&f, branch, 182);
    let (work, scratch) = (f.host.directory.join("w2"), f.host.directory.join("s2"));
    fs::create_dir_all(&scratch).unwrap();
    build_mixed(&work);
    commit_other(&other, &work, &scratch, other_mixed);

    let kept = [
        "keep/stable.txt",
        "victim_alias",
        "zsource2_alias",
        "victim2_alias",
        "h1",
        "emptystay",
    ];
    let before: Vec<u64> = kept.iter().map(|rel| ino(&m.join(rel))).collect();
    let mut held = File::open(m.join("keep/stable.txt")).unwrap();
    fs::write(m.join("mine"), b"mine\n").unwrap();
    let merged = commit(&service, token, "merge").unwrap();
    assert!(matches!(merged, Reply::MergeCommitted(_)), "{merged:?}");

    // Every name of every inode the rename touched.
    assert!(!m.join("source").exists());
    assert_eq!(read(&m.join("victim")), "source-new\n");
    assert_eq!(read(&m.join("victim_alias")), "victim-old\n");
    assert_ne!(ino(&m.join("victim")), ino(&m.join("victim_alias")));
    assert!(!m.join("source2").exists());
    assert_eq!(read(&m.join("victim2")), "source2-new\n");
    assert_eq!(read(&m.join("zsource2_alias")), "source2-new\n");
    assert_eq!(read(&m.join("victim2_alias")), "victim2-old\n");
    assert_eq!(ino(&m.join("victim2")), ino(&m.join("zsource2_alias")));
    assert_ne!(ino(&m.join("victim2")), ino(&m.join("victim2_alias")));
    assert_eq!(fs::metadata(m.join("victim2")).unwrap().nlink(), 2);
    assert_eq!(fs::metadata(m.join("victim_alias")).unwrap().nlink(), 1);

    assert_eq!(read(&m.join("h1")), "h-new\n");
    assert_eq!(read(&m.join("h2")), "h-new\n");
    assert_eq!(ino(&m.join("h1")), ino(&m.join("h2")));
    assert_eq!(read(&m.join("f2d/inner")), "inner\n");
    assert_eq!(read(&m.join("d2f")), "file now\n");
    assert_eq!(
        fs::read_link(m.join("sym")).unwrap(),
        Path::new("keep/stable.txt")
    );
    let names: Vec<Vec<u8>> = fs::read_dir(&m)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().as_bytes().to_vec())
        .collect();
    let has = |name: &str| names.iter().any(|n| n == name.as_bytes());
    assert!(has("case.txt") && !has("Case.txt"));
    assert!(has("e\u{301}.txt") && !has("\u{e9}.txt"));
    assert_eq!(read(&m.join("case.txt")), "case\n");
    assert_eq!(read(&m.join("e\u{301}.txt")), "unicode\n");
    assert!(!has("emptygone"));
    assert!(m.join("emptynew").is_dir());
    assert!(m.join("emptystay").is_dir());
    assert_eq!(fs::metadata(m.join("perm")).unwrap().mode() & 0o777, 0o600);
    assert_eq!(
        fs::metadata(m.join("mtime")).unwrap().mtime(),
        1_600_000_000
    );
    assert!(!has("locked"));
    assert_eq!(read(&m.join("lockednew/file")), "new locked\n");
    assert_eq!(
        fs::metadata(m.join("lockednew")).unwrap().mode() & 0o777,
        0o500
    );
    assert_eq!(read(&m.join("mine")), "mine\n");

    let after: Vec<u64> = kept.iter().map(|rel| ino(&m.join(rel))).collect();
    assert_eq!(before, after, "inodes of {kept:?} changed");
    let mut text = String::new();
    held.seek(SeekFrom::Start(0)).unwrap();
    held.read_to_string(&mut text).unwrap();
    assert_eq!(text, "stable\n");
    let again = commit(&service, token, "nothing changed").unwrap();
    assert!(
        matches!(again, Reply::Committed(CommitOutcome::UpToDate { .. })),
        "{again:?}"
    );

    drop(held);
    drop(guard);
    other.close().unwrap();
    drop(service);
    fs::set_permissions(work.join("m/lockednew"), Permissions::from_mode(0o700)).unwrap();
    f.cleanup();
}

#[test]
fn merged_install_after_a_local_removal_keeps_the_lazy_oracle() {
    let f = Fixture::new("apfs-merge-lazy");
    let branch = branch_of(&f);

    // A root over 160 MiB, so the next mount attaches Lazy HTTP.
    let seed = apfs_service(&f, "mounts1");
    let (guard, root) = mount(&seed, branch, 191);
    let token = guard.token.unwrap();
    fs::create_dir_all(root.join("big")).unwrap();
    let chunk = vec![b'B'; 1024 * 1024];
    for name in ["b0.bin", "b1.bin", "b2.bin"] {
        let mut out = File::create(root.join("big").join(name)).unwrap();
        for _ in 0..60 {
            out.write_all(&chunk).unwrap();
        }
    }
    fs::create_dir_all(root.join("keep/deep")).unwrap();
    fs::write(root.join("keep/deep/a.txt"), b"a\n").unwrap();
    fs::write(root.join("gone.txt"), b"gone\n").unwrap();
    let first = commit(&seed, token, "seed").unwrap();
    assert!(
        matches!(first, Reply::Committed(CommitOutcome::Committed { .. })),
        "{first:?}"
    );
    drop(guard);
    drop(seed);
    let _ = fs::remove_dir_all(f.host.directory.join("apfs-cache/roots"));

    let service = apfs_service(&f, "mounts2");
    let (guard, root) = mount(&service, branch, 192);
    let token = guard.token.unwrap();
    assert_eq!(
        lazy_oracle_enabled(&service, token),
        Some(true),
        "the mount is not Lazy HTTP"
    );
    let kept = ino(&root.join("keep/deep/a.txt"));

    let other = bind(&f, branch, 193);
    let (work, scratch) = (f.host.directory.join("w2"), f.host.directory.join("s2"));
    fs::create_dir_all(&work).unwrap();
    fs::create_dir_all(&scratch).unwrap();
    commit_other(&other, &work, &scratch, |w| {
        fs::write(w.join("other.txt"), b"other\n").unwrap();
    });

    // A local removal makes the Commit plan a full next Manifest.
    fs::remove_file(root.join("gone.txt")).unwrap();
    fs::write(root.join("mine.txt"), b"mine\n").unwrap();
    let merged = commit(&service, token, "merge").unwrap();
    assert!(matches!(merged, Reply::MergeCommitted(_)), "{merged:?}");
    assert_eq!(read(&root.join("other.txt")), "other\n");
    assert!(!root.join("gone.txt").exists());
    assert_eq!(
        ino(&root.join("keep/deep/a.txt")),
        kept,
        "the install was not patched"
    );
    assert_eq!(
        lazy_oracle_enabled(&service, token),
        Some(true),
        "a patched merged install must keep the lazy oracle"
    );

    drop(guard);
    other.close().unwrap();
    drop(service);
    f.cleanup();
}
