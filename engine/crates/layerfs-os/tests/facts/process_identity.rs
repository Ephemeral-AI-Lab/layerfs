//! The local process identity (`layerfs_os::process`, moved from the
//! Sandbox driver by layerfs-project#112) on this kernel: this process is
//! observed with its start time and boot, another start time or boot is
//! another process, a record without a boot is matched by id and start and
//! never signalled, a process is gone only on proof, and the process table
//! lists this process in its group.
#![cfg(any(target_os = "linux", target_os = "macos"))]
use layerfs_os::process::{self, LocalProcess};
use nix::sys::signal::Signal;

#[test]
fn this_process_is_named_by_id_start_and_boot() {
    let me = LocalProcess::observe(std::process::id()).unwrap();
    assert_eq!(me.pid, std::process::id());
    assert_eq!(me.boot, Some(process::boot().unwrap()));
    assert_eq!(me.start, process::stat(me.pid).unwrap().start);
    assert!(me.alive());
    assert_eq!(LocalProcess::observe(me.pid).unwrap(), me);
    assert!(!LocalProcess {
        start: me.start + 1,
        ..me
    }
    .alive());
    let other_boot = LocalProcess {
        boot: me.boot.map(|boot| boot ^ 1),
        ..me
    };
    assert!(!other_boot.alive());
    // a record from before boot ids: matched by id and start, never signalled
    let legacy = LocalProcess { boot: None, ..me };
    assert!(legacy.alive());
    let refused = legacy.signal(Signal::SIGTERM).unwrap_err();
    assert_eq!(refused.kind(), std::io::ErrorKind::InvalidData);
    // a process that is gone is not alive, and signalling it does nothing
    assert!(other_boot.signal(Signal::SIGTERM).is_ok());
}

/// `gone` needs proof: no process under the id, or another start time or
/// boot; this running process, and a legacy record matching it, are not.
#[test]
fn a_process_is_gone_only_on_proof() {
    let me = LocalProcess::observe(std::process::id()).unwrap();
    assert!(!me.gone());
    assert!(!LocalProcess { boot: None, ..me }.gone());
    assert!(LocalProcess {
        start: me.start + 1,
        ..me
    }
    .gone());
    assert!(LocalProcess {
        boot: me.boot.map(|boot| boot ^ 1),
        ..me
    }
    .gone());
    // no process has this id (above every pid limit of both kernels)
    assert!(LocalProcess {
        pid: 999_999_999,
        ..me
    }
    .gone());
}

/// After a reboot the recorded id may belong to another user's process,
/// which this user cannot read (macOS refuses `proc_pidinfo` on pid 1 to
/// anyone but root): another boot read without error is proof whatever the
/// process read answers, while the same boot and an unreadable process
/// prove nothing.
#[test]
fn another_boot_is_gone_even_when_the_id_cannot_be_read() {
    let me = LocalProcess::observe(std::process::id()).unwrap();
    let init = LocalProcess {
        pid: 1,
        start: 0,
        boot: me.boot.map(|boot| boot ^ 1),
    };
    assert!(init.gone());
    let refused =
        process::stat(1).is_err_and(|error| error.kind() == std::io::ErrorKind::PermissionDenied);
    if refused {
        assert!(!LocalProcess {
            boot: me.boot,
            ..init
        }
        .gone());
    }
}

#[test]
fn the_process_table_lists_this_process_in_its_group() {
    let me = std::process::id();
    let stat = process::stat(me).unwrap();
    assert!(!stat.ended());
    let table = process::processes().unwrap();
    let (_, listed) = table.iter().find(|(pid, _)| *pid == me).unwrap();
    assert_eq!(listed.start, stat.start);
    assert_eq!(listed.group, stat.group);
    assert!(process::pid(u32::MAX).is_err());
}

#[cfg(target_os = "macos")]
#[test]
fn sync_volume_wait_flushes_existing_directory_and_rejects_missing_path() {
    let dir = std::env::temp_dir().join(format!("layerfs-bridge-sync-vol-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    assert!(process::sync_volume_wait(&dir).is_ok());
    std::fs::remove_dir_all(&dir).unwrap();

    let missing = dir.join("missing-subdir");
    let err = process::sync_volume_wait(&missing).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
}

/// The boot id read by system call is the number the `sysctl` tool's
/// `kern.bootsessionuuid` gave before, so leases and records written by an
/// earlier build keep naming this boot.
#[cfg(target_os = "macos")]
#[test]
fn the_boot_id_is_the_sysctl_tools_boot_session_uuid() {
    let out = std::process::Command::new("/usr/sbin/sysctl")
        .args(["-n", "kern.bootsessionuuid"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let hex: String = String::from_utf8(out.stdout)
        .unwrap()
        .trim()
        .chars()
        .filter(|c| *c != '-')
        .collect();
    assert_eq!(
        process::boot().unwrap(),
        u128::from_str_radix(&hex, 16).unwrap()
    );
}

#[cfg(target_os = "macos")]
#[test]
fn read_dir_bulk_matches_lstat_fields() {
    use std::{
        fs::{self, Permissions},
        os::unix::fs::{symlink, MetadataExt, PermissionsExt},
    };
    let dir = std::env::temp_dir().join(format!("layerfs-bulk-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("a.txt");
    fs::write(&file, b"hello world").unwrap();
    fs::set_permissions(&file, Permissions::from_mode(0o640)).unwrap();
    let zero = dir.join("zero.txt");
    fs::write(&zero, b"x").unwrap();
    fs::set_permissions(&zero, Permissions::from_mode(0o000)).unwrap();
    let sub = dir.join("sub");
    fs::create_dir(&sub).unwrap();
    fs::set_permissions(&sub, Permissions::from_mode(0o1755)).unwrap();
    let link = dir.join("ln");
    symlink("a.txt", &link).unwrap();

    let bulk = process::read_dir_bulk(&dir).unwrap();
    assert_eq!(bulk.len(), 4);
    for entry in &bulk {
        let name = std::str::from_utf8(&entry.name).unwrap();
        let meta = fs::symlink_metadata(dir.join(name)).unwrap();
        assert_eq!(entry.ino, meta.ino(), "ino mismatch for {name}");
        assert_eq!(
            entry.mtime_sec,
            meta.mtime(),
            "mtime_sec mismatch for {name}"
        );
        assert_eq!(
            entry.mtime_nsec,
            meta.mtime_nsec() as u32,
            "mtime_nsec mismatch for {name}"
        );
        assert_eq!(
            entry.ctime_sec,
            meta.ctime(),
            "ctime_sec mismatch for {name}"
        );
        assert_eq!(
            entry.ctime_nsec,
            meta.ctime_nsec() as u32,
            "ctime_nsec mismatch for {name}"
        );
        assert_eq!(
            entry.mode & 0o1777,
            meta.mode() & 0o1777,
            "mode mismatch for {name}: bulk={:#o} lstat={:#o}",
            entry.mode,
            meta.mode()
        );
        if meta.is_file() {
            assert_eq!(entry.kind, process::BulkEntryKind::File);
            assert_eq!(entry.size, meta.size());
        } else if meta.is_dir() {
            assert_eq!(entry.kind, process::BulkEntryKind::Dir);
        } else if meta.file_type().is_symlink() {
            assert_eq!(entry.kind, process::BulkEntryKind::Symlink);
        }
    }
    fs::set_permissions(&zero, Permissions::from_mode(0o644)).unwrap();
    fs::set_permissions(&sub, Permissions::from_mode(0o755)).unwrap();
    fs::remove_dir_all(&dir).unwrap();
}

#[cfg(target_os = "macos")]
#[test]
fn mount_table_fast_lists_root_and_dev() {
    let text = process::mount_table().unwrap();
    assert!(text.contains(" on / (apfs)"), "table: {text}");
    assert!(text.contains(" on /dev (devfs)"), "table: {text}");
}

#[cfg(target_os = "macos")]
#[test]
fn mount_entries_and_presence_distinguish_mounted_covered_and_gone() {
    let live = process::mount_entries().unwrap();
    assert!(
        live.iter().any(|e| e.on == "/" && e.fstype == "apfs"),
        "expected root apfs mount in {live:?}"
    );
    assert!(
        live.iter().any(|e| e.on == "/dev" && e.fstype == "devfs"),
        "expected /dev devfs mount in {live:?}"
    );

    let entry = |id: i32, fstype: &str, on: &str, from: &str| process::MountEntry {
        fsid: [id, 0],
        fstype: fstype.to_owned(),
        on: on.to_owned(),
        from: from.to_owned(),
    };
    let root = entry(1, "apfs", "/", "/dev/disk3s1s1");
    let ours = entry(2, "nfs", "/mnt/ws", "127.0.0.1:/");
    let other_same_path = entry(3, "apfs", "/mnt/ws", "/dev/disk5s1");
    let other_path = entry(4, "nfs", "/mnt/other", "127.0.0.1:/");
    let is_ours = |e: &process::MountEntry| e.fstype == "nfs" && e.from == "127.0.0.1:/";
    let p = std::path::Path::new("/mnt/ws");

    assert_eq!(
        process::mount_presence(
            &[root.clone(), ours.clone(), other_path.clone()],
            p,
            is_ours
        ),
        process::MountPresence::Mounted
    );
    assert_eq!(
        process::mount_presence(
            &[root.clone(), ours.clone(), other_same_path.clone()],
            p,
            is_ours
        ),
        process::MountPresence::Covered
    );
    assert_eq!(
        process::mount_presence(&[root.clone(), other_same_path.clone()], p, is_ours),
        process::MountPresence::Gone
    );
    assert_eq!(
        process::mount_presence(
            &[root.clone(), other_same_path, ours, other_path],
            p,
            is_ours
        ),
        process::MountPresence::Mounted
    );
    // An unrelated mount of the same fstype at another path must report Gone, not Covered.
    let nfs_elsewhere = entry(5, "nfs", "/mnt/elsewhere", "127.0.0.1:/");
    assert_eq!(
        process::mount_presence(&[root, nfs_elsewhere], p, |e| e.fstype == "nfs"),
        process::MountPresence::Gone
    );

    // An unmounted directory matches Gone and returns Ok without invoking unmount(2).
    let dir = std::env::temp_dir().join(format!("layerfs-os-unmount-gone-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    assert!(process::unmount_checked(&dir, false, |e| e.fstype == "nfs").is_ok());
    std::fs::remove_dir_all(&dir).unwrap();
}
