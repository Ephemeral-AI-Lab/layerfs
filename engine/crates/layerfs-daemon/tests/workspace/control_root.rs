//! The control tree a daemon binds abort controls from (`mount::control_root`).
//!
//! Needs root with `CAP_SYS_ADMIN`, as in the nightly mount lane. Where the
//! shared tree is mounted it is the answer and nothing else is checked here;
//! otherwise, as in a container, the private cases run: one mount at a new
//! directory, reuse of that mount on a later call, and refusal of an
//! existing directory that holds none. Each case removes what it mounted.
//!
//! A user namespace, as rootless engines give a container, refuses this mount
//! though not FUSE mounts. The refusal case runs this binary again inside
//! `unshare -Urm`: the mount's own error comes back and no directory is left,
//! so the daemon starts with its abort control unbound. Where the shared tree
//! is mounted (tests of other binaries mount it and leave it) the copy covers
//! it in its own mount namespace first. Where no user namespace may be made,
//! a process that may mount nothing meets the same refusal without one.
#![cfg(target_os = "linux")]
use layerfs_fuse::mount::{control_root, CONTROL};
use std::{
    fs, io,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

/// Names, to the refusal half, the mount namespace of the test that runs it.
const OUTSIDE: &str = "LAYERFS_TEST_CONTROL_ROOT_OUTSIDE";
/// The kernel's initial user namespace (`PROC_USER_INIT_INO`).
const INITIAL_USER: &str = "user:[4026531837]";

/// This process's namespace of `kind`, as the kernel names it.
fn namespace(kind: &str) -> String {
    let link = fs::read_link(format!("/proc/self/ns/{kind}")).unwrap();
    link.to_str().unwrap().to_owned()
}

/// The filesystem type mounted at exactly `path` in this namespace.
fn mounted_type(path: &Path) -> Option<String> {
    let table = fs::read_to_string("/proc/self/mountinfo").unwrap();
    table.lines().rev().find_map(|line| {
        let (before, after) = line.split_once(" - ")?;
        (before.split(' ').nth(4) == path.to_str()).then(|| after.split(' ').next().unwrap().into())
    })
}
fn umount(path: &Path) {
    let status = Command::new("umount")
        .arg(path)
        .stdin(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "umount {}: {status:?}", path.display());
}
fn scratch(label: &str) -> PathBuf {
    let home = std::env::temp_dir().join(format!("layerfs-control-{}-{label}", std::process::id()));
    fs::create_dir(&home).unwrap();
    home
}

#[test]
fn a_private_control_tree_is_mounted_once_reused_and_never_adopted() {
    if mounted_type(Path::new(CONTROL)).as_deref() == Some("fusectl") {
        let home = scratch("shared");
        let root = control_root(&home.join("fusectl")).unwrap();
        assert_eq!(root, Path::new(CONTROL));
        assert!(!home.join("fusectl").exists(), "a private tree was made");
        fs::remove_dir(&home).unwrap();
        println!("NOT_RUN: the shared control tree is mounted, so the private cases are left out");
        return;
    }

    // One mount at a new directory, private to its owner.
    let home = scratch("private");
    let private = home.join("fusectl");
    let root = control_root(&private).unwrap();
    assert_eq!(root, private);
    assert_eq!(mounted_type(&private).as_deref(), Some("fusectl"));
    println!("CONTROL_ROOT private={}", private.display());

    // A later call, as after a daemon restart in the same namespace, reuses
    // the mount rather than making a second one.
    let again = control_root(&private).unwrap();
    assert_eq!(again, private);
    let count = fs::read_to_string("/proc/self/mountinfo")
        .unwrap()
        .lines()
        .filter(|line| line.split(' ').nth(4) == private.to_str())
        .count();
    assert_eq!(count, 1, "the tree was mounted again");
    umount(&private);

    // An existing directory without the mount is refused, not adopted.
    let refused = control_root(&private).unwrap_err();
    assert_eq!(refused.kind(), io::ErrorKind::AlreadyExists, "{refused}");
    assert_eq!(mounted_type(&private), None);
    println!("CONTROL_ROOT leftover_directory={:?}", refused.kind());

    fs::remove_dir(&private).unwrap();
    fs::remove_dir(&home).unwrap();
}

/// The refusal half, run only inside a new user namespace by the test below.
/// Run by hand it stops before it mounts anything: as root its cover would
/// hide the host's own shared tree.
#[test]
#[ignore = "run inside `unshare -Urm` by a_refused_control_mount_leaves_no_directory"]
fn refused_inside_a_user_namespace() {
    let outside = std::env::var(OUTSIDE).expect("only the test below runs this");
    assert_ne!(namespace("mnt"), outside, "no mount namespace of its own");
    assert_ne!(namespace("user"), INITIAL_USER, "no user namespace");
    if mounted_type(Path::new(CONTROL)).as_deref() == Some("fusectl") {
        // a mount only this namespace sees: the shared tree stays as it is
        let covered = Command::new("mount")
            .args(["-t", "tmpfs", "none", CONTROL])
            .stdin(Stdio::null())
            .status()
            .unwrap();
        assert!(covered.success(), "cover {CONTROL}: {covered:?}");
    }
    refused();
}

/// A mount the kernel refuses: its own error, and no directory left.
fn refused() {
    assert_ne!(
        mounted_type(Path::new(CONTROL)).as_deref(),
        Some("fusectl"),
        "the shared tree answers before any mount is tried"
    );
    let home = scratch("refused");
    let private = home.join("fusectl");
    let refused = control_root(&private).unwrap_err();
    assert_eq!(refused.kind(), io::ErrorKind::PermissionDenied, "{refused}");
    assert!(!private.exists(), "a refused mount left its directory");
    fs::remove_dir(&home).unwrap();
    println!("CONTROL_ROOT_REFUSED {refused}");
}

/// Whether this process lacks `CAP_SYS_ADMIN` (21), so may mount nothing.
fn unprivileged() -> bool {
    let status = fs::read_to_string("/proc/self/status").unwrap();
    let held = (status.lines())
        .find_map(|line| line.strip_prefix("CapEff:"))
        .and_then(|held| u64::from_str_radix(held.trim(), 16).ok())
        .expect("a CapEff line");
    held & (1 << 21) == 0
}

#[test]
fn a_refused_control_mount_leaves_no_directory() {
    let made = Command::new("unshare")
        .args(["-Urm", "true"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    if !made.status.success() && unprivileged() {
        let why = String::from_utf8_lossy(&made.stderr).trim().to_owned();
        if mounted_type(Path::new(CONTROL)).as_deref() == Some("fusectl") {
            // it answers before any mount is tried, and nothing here covers it
            println!("NOT_RUN control_root refusal: the shared tree is mounted, and {why}");
            return;
        }
        println!("CONTROL_ROOT no user namespace: {why}");
        return refused();
    }
    let output = Command::new("unshare")
        .arg("-Urm")
        .arg(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "control_root::refused_inside_a_user_namespace",
            "--ignored",
            "--nocapture",
        ])
        .env(OUTSIDE, namespace("mnt"))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("CONTROL_ROOT_REFUSED"),
        "{:?}\n{stdout}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    println!(
        "{}",
        stdout
            .lines()
            .find(|line| line.starts_with("CONTROL_ROOT_REFUSED"))
            .unwrap()
    );
}
