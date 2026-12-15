//! macOS APFSX reuse & promotion isolation guards (R6FIX F1 + E1).
//!
//! Verifies that host-only APFS metadata mutations invisible to LayerFS's
//! POSIX manifest (xattrs, ACLs, BSD flags on root or subdirectories) are
//! never leaked across Workspaces via any of the three caching/reuse channels:
//! 1. Same-daemon parked clean volumes (`ParkedVolume`).
//! 2. Same-daemon pooled 16 KiB ASIF empty slices (`PooledLease`).
//! 3. Cross-daemon `<machine>/apfs-cache` base image promotion (E1).
use layerfs_daemon::{
    workspace::{ExportServing, ExportServingConfig, Helper, Mounter, Service},
    Owner, OwnerConfig,
};
use layerfs_history::{BranchId, CommitOutcome, WorkspaceId};
use layerfs_protocol::daemon::{CommitControl, Reply, Request, UnmountControl, WorkspaceToken};
use std::{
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

fn run_ok(cmd: &str, args: &[&str]) {
    let out = Command::new(cmd).args(args).output().unwrap();
    assert!(
        out.status.success(),
        "{cmd} {args:?} failed: {}",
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

#[test]
fn r6fix_f1_parked_volume_blocks_xattr_acl_flags_leak() {
    let f = crate::fixture::Fixture::new("apfs-r6fix-park");
    let apfs_cache = f.host.directory.join("apfs-cache");
    let service = start_apfs_service(
        &f.installed.opened.store,
        &f.owner,
        f.host.directory.join("mounts"),
        apfs_cache.clone(),
        f.host.directory.join("apfs"),
    );
    let branch = BranchId::from_bytes(f.host.project.manifest.branch).unwrap();

    // Seed a non-flat tree (contains subdir `d`) so mounts use non-pooled APFSX.
    let (g_seed, p_seed) = mount_ws(&service, branch, 81);
    fs::create_dir_all(p_seed.join("d")).unwrap();
    fs::write(p_seed.join("d/inner.txt"), b"inner\n").unwrap();
    commit_ws(&service, g_seed.token.unwrap(), "seed-tree");
    unmount_ws(g_seed, false);

    // w0: untouched cold mount -> promotes pristine image to apfs-cache AND parks.
    let (g0, _p0) = mount_ws(&service, branch, 82);
    unmount_ws(g0, false);
    let cached_count = fs::read_dir(apfs_cache.join("roots"))
        .map(|rd| {
            rd.filter_map(Result::ok)
                .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("raw"))
                .count()
        })
        .unwrap_or(0);
    assert_eq!(
        cached_count, 1,
        "untouched cold mount must still promote pristine root to apfs-cache"
    );

    // w1: takes parked volume, adds xattr + deny ACL + hidden flag on `d` & root,
    // then performs a normal (non-discard) clean unmount.
    let (g1, p1) = mount_ws(&service, branch, 83);
    let d1 = p1.join("d");
    run_ok(
        "/usr/bin/xattr",
        &["-w", "user.leak", "secret-w1", d1.to_str().unwrap()],
    );
    run_ok(
        "/usr/bin/xattr",
        &["-w", "user.rootleak", "root-w1", p1.to_str().unwrap()],
    );
    run_ok(
        "/bin/chmod",
        &["+a", "everyone deny add_file", d1.to_str().unwrap()],
    );
    run_ok("/usr/bin/chflags", &["hidden", d1.to_str().unwrap()]);
    unmount_ws(g1, false);

    // w2: next mount of same root in the SAME daemon must NOT inherit xattr/ACL/flags.
    let (g2, p2) = mount_ws(&service, branch, 84);
    let d2 = p2.join("d");
    let x_d = xattr_list(&d2);
    let x_r = xattr_list(&p2);
    assert!(
        !x_d.contains("user.leak"),
        "leaked dir xattr to w2/d: {x_d}"
    );
    assert!(
        !x_r.contains("user.rootleak"),
        "leaked root xattr to w2: {x_r}"
    );
    assert!(!has_hidden_flag(&d2), "leaked UF_HIDDEN flag to w2/d");
    fs::write(d2.join("new.txt"), b"ok\n").expect("leaked deny add_file ACL blocked w2/d/new.txt");
    unmount_ws(g2, true);

    drop(service);
    f.cleanup();
}

#[test]
fn r6fix_f1_pooled_empty_volume_blocks_xattr_acl_leak() {
    let f = crate::fixture::Fixture::new("apfs-r6fix-pool");
    let service = start_apfs_service(
        &f.installed.opened.store,
        &f.owner,
        f.host.directory.join("mounts"),
        f.host.directory.join("apfs-cache"),
        f.host.directory.join("apfs"),
    );
    let branch = BranchId::from_bytes(f.host.project.manifest.branch).unwrap();

    // e1: mount flat root on 16 KiB ASIF pool, remove initial file, commit empty,
    // add root xattr + deny ACL, normal clean unmount.
    let (g1, p1) = mount_ws(&service, branch, 85);
    for entry in fs::read_dir(&p1).unwrap().filter_map(Result::ok) {
        let path = entry.path();
        if path.is_dir() {
            fs::remove_dir_all(&path).unwrap();
        } else {
            fs::remove_file(&path).unwrap();
        }
    }
    commit_ws(&service, g1.token.unwrap(), "empty");
    run_ok(
        "/usr/bin/xattr",
        &["-w", "user.poolleak", "secret-e1", p1.to_str().unwrap()],
    );
    run_ok(
        "/bin/chmod",
        &["+a", "everyone deny add_file", p1.to_str().unwrap()],
    );
    unmount_ws(g1, false);

    // e2: mount the committed empty root (pristine empty at mount), mutate ONLY
    // host-side xattr + deny ACL on root without committing, normal clean unmount.
    let (g2, p2) = mount_ws(&service, branch, 86);
    assert!(
        !xattr_list(&p2).contains("user.poolleak"),
        "e1 pooled root xattr leaked into e2"
    );
    fs::write(p2.join("probe.txt"), b"ok\n").expect("e1 ACL leaked into e2");
    fs::remove_file(p2.join("probe.txt")).unwrap();
    unmount_ws(g2, false);

    // e2b: mount empty root, do ONLY xattr + ACL (zero file ops), normal clean unmount.
    let (g2b, p2b) = mount_ws(&service, branch, 87);
    run_ok(
        "/usr/bin/xattr",
        &["-w", "user.poolleak2", "secret-e2b", p2b.to_str().unwrap()],
    );
    run_ok(
        "/bin/chmod",
        &["+a", "everyone deny add_file", p2b.to_str().unwrap()],
    );
    unmount_ws(g2b, false);

    // e3: next empty mount on same daemon must be pristine.
    let (g3, p3) = mount_ws(&service, branch, 88);
    let x_r = xattr_list(&p3);
    assert!(
        !x_r.contains("user.poolleak") && !x_r.contains("user.poolleak2"),
        "pooled root xattr leaked into e3: {x_r}"
    );
    fs::write(p3.join("new.txt"), b"ok\n").expect("pooled root ACL leaked into e3");
    unmount_ws(g3, true);

    drop(service);
    f.cleanup();
}

#[test]
fn r6fix_e1_post_commit_volume_never_promotes_xattr_acl_into_cache() {
    let f = crate::fixture::Fixture::new("apfs-r6fix-promote");
    let apfs_cache = f.host.directory.join("apfs-cache");
    let branch = BranchId::from_bytes(f.host.project.manifest.branch).unwrap();

    // Daemon 1: seed tree with subdir `d`, then add xattr+ACL on `d` + create `b.txt`,
    // commit, and normal unmount.
    let svc1 = start_apfs_service(
        &f.installed.opened.store,
        &f.owner,
        f.host.directory.join("mounts1"),
        apfs_cache.clone(),
        f.host.directory.join("apfs1"),
    );
    let (g0, p0) = mount_ws(&svc1, branch, 89);
    fs::create_dir_all(p0.join("d")).unwrap();
    fs::write(p0.join("d/inner.txt"), b"inner\n").unwrap();
    commit_ws(&svc1, g0.token.unwrap(), "seed");
    unmount_ws(g0, false);

    let (g1, p1) = mount_ws(&svc1, branch, 90);
    let d1 = p1.join("d");
    run_ok(
        "/usr/bin/xattr",
        &["-w", "user.leak", "secret-e1", d1.to_str().unwrap()],
    );
    run_ok(
        "/bin/chmod",
        &["+a", "everyone deny add_file", d1.to_str().unwrap()],
    );
    fs::write(p1.join("b.txt"), b"b\n").unwrap();
    commit_ws(&svc1, g1.token.unwrap(), "add-b");
    unmount_ws(g1, false);
    drop(svc1);

    // Daemon 2 (fresh sandbox sharing `apfs_cache`): mount branch head and verify
    // zero xattr/ACL leak through `apfs-cache` promotion.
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
        apfs_cache,
        f.host.directory.join("apfs2"),
    );
    let (g2, p2) = mount_ws(&svc2, branch, 91);
    assert_eq!(fs::read(p2.join("b.txt")).unwrap(), b"b\n");
    let d2 = p2.join("d");
    let x_d = xattr_list(&d2);
    assert!(
        !x_d.contains("user.leak"),
        "post-commit apfs-cache promotion leaked xattr to fresh sandbox: {x_d}"
    );
    fs::write(d2.join("new.txt"), b"ok\n")
        .expect("post-commit apfs-cache promotion leaked ACL to fresh sandbox");
    unmount_ws(g2, true);

    drop(svc2);
    owner2.stop().unwrap();
    f.cleanup();
}

#[test]
fn apfs_general_mount_clears_union_off_critical_path_preserving_stamp() {
    use std::os::unix::ffi::OsStrExt;
    use std::time::{Duration, Instant};

    let mount_flags = |path: &Path| -> u32 {
        let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        let mut st: nix::libc::statfs = unsafe { std::mem::zeroed() };
        assert_eq!(unsafe { nix::libc::statfs(c_path.as_ptr(), &mut st) }, 0);
        st.f_flags
    };
    let union_bit = nix::libc::MNT_UNION as u32;
    let auto_bit = nix::libc::MNT_AUTOMOUNTED as u32;

    let f = crate::fixture::Fixture::new("apfs-async-union");
    let apfs_cache = f.host.directory.join("apfs-cache");
    let branch = BranchId::from_bytes(f.host.project.manifest.branch).unwrap();

    let svc1 = start_apfs_service(
        &f.installed.opened.store,
        &f.owner,
        f.host.directory.join("mounts1"),
        apfs_cache.clone(),
        f.host.directory.join("apfs1"),
    );
    let (g0, p0) = mount_ws(&svc1, branch, 92);
    fs::create_dir_all(p0.join("d")).unwrap();
    fs::write(p0.join("d/inner.txt"), b"inner\n").unwrap();
    commit_ws(&svc1, g0.token.unwrap(), "seed");
    unmount_ws(g0, false);
    let (g1, _p1) = mount_ws(&svc1, branch, 93);
    unmount_ws(g1, false);
    drop(svc1);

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
        f.host.directory.join("apfs2"),
    );
    let (g2, p2) = mount_ws(&svc2, branch, 94);
    let flags_now = mount_flags(&p2);
    let stamp_before = layerfs_os::process::volume_mod_stamp(&p2).unwrap();
    assert_ne!(
        flags_now & union_bit,
        0,
        "general attach must return without blocking on the 12 ms MNT_UNION clear window"
    );
    assert_eq!(flags_now & auto_bit, 0);

    let deadline = Instant::now() + Duration::from_millis(500);
    let mut cleared = false;
    while Instant::now() < deadline {
        let fl = mount_flags(&p2);
        assert_eq!(fl & auto_bit, 0);
        if fl & union_bit == 0 {
            cleared = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        cleared,
        "background clearer must clear MNT_UNION after the fseventsd window"
    );
    let stamp_after = layerfs_os::process::volume_mod_stamp(&p2).unwrap();
    assert_eq!(
        stamp_before, stamp_after,
        "async MNT_UPDATE must preserve volume_mod_stamp"
    );
    assert!(
        !p2.join(".fseventsd").exists(),
        "fseventsd must stay suppressed across async MNT_UNION clear"
    );
    unmount_ws(g2, false);
    drop(svc2);
    owner2.stop().unwrap();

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
        f.host.directory.join("apfs3"),
    );
    let (g3, p3) = mount_ws(&svc3, branch, 95);
    assert_ne!(mount_flags(&p3) & union_bit, 0);
    unmount_ws(g3, true);
    drop(svc3);
    owner3.stop().unwrap();
    f.cleanup();
}

#[test]
fn apfs_general_busy_unmount_does_not_strand_union() {
    use std::os::unix::ffi::OsStrExt;
    use std::time::Duration;

    let mount_flags = |path: &Path| -> u32 {
        let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        let mut st: nix::libc::statfs = unsafe { std::mem::zeroed() };
        assert_eq!(unsafe { nix::libc::statfs(c_path.as_ptr(), &mut st) }, 0);
        st.f_flags
    };
    let union_bit = nix::libc::MNT_UNION as u32;
    let f = crate::fixture::Fixture::new("apfs-busy-union-probe");
    let apfs_cache = f.host.directory.join("apfs-cache");
    let branch = BranchId::from_bytes(f.host.project.manifest.branch).unwrap();

    let svc1 = start_apfs_service(
        &f.installed.opened.store,
        &f.owner,
        f.host.directory.join("mounts1"),
        apfs_cache.clone(),
        f.host.directory.join("apfs1"),
    );
    let (g0, p0) = mount_ws(&svc1, branch, 96);
    fs::create_dir_all(p0.join("d")).unwrap();
    fs::write(p0.join("d/inner.txt"), b"inner\n").unwrap();
    commit_ws(&svc1, g0.token.unwrap(), "seed");
    unmount_ws(g0, false);
    let (g1, _p1) = mount_ws(&svc1, branch, 97);
    unmount_ws(g1, false);
    drop(svc1);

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
        apfs_cache,
        f.host.directory.join("apfs2"),
    );
    let (g2, p2) = mount_ws(&svc2, branch, 98);
    let flags_before = mount_flags(&p2);
    let mut holder = Command::new("/bin/sleep")
        .arg("30")
        .current_dir(&p2)
        .spawn()
        .unwrap();
    let refused = svc2.execute_control(&Request::Unmount(UnmountControl {
        token: g2.token.unwrap(),
        discard: true,
    }));
    match refused {
        Err(layerfs_daemon::workspace::Failure::Kernel(failure)) => {
            assert_eq!(failure.code, layerfs_protocol::daemon::ControlCode::Busy);
        }
        other => panic!("expected a real EBUSY from the held mount: {other:?}"),
    }
    holder.kill().unwrap();
    holder.wait().unwrap();
    std::thread::sleep(Duration::from_millis(100));
    let flags_after = mount_flags(&p2);
    println!("BUSY_UNION flags_before={flags_before:#x} flags_after={flags_after:#x}");
    assert_eq!(
        flags_after & union_bit,
        0,
        "a Busy unmount must not cancel the only pending MNT_UNION clear"
    );
    unmount_ws(g2, true);
    drop(svc2);
    owner2.stop().unwrap();
    f.cleanup();
}
