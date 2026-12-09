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
/// which this user may not be able to read: another boot read without
/// error is proof whatever the process read answers, while the same boot
/// and an unreadable process prove nothing.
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

/// In the same boot, an id reused by another user's process (pid 1 is
/// root's; macOS refuses `proc_pidinfo` on it to anyone but root) is read
/// all the same (macOS through `sysctl`): a recorded process of another
/// start time under it is proven gone, and the one that runs there is
/// alive and not gone.
#[test]
fn another_users_process_under_the_id_is_read() {
    let me = LocalProcess::observe(std::process::id()).unwrap();
    let init = process::stat(1).unwrap();
    assert!(!init.ended());
    let running = LocalProcess {
        pid: 1,
        start: init.start,
        boot: me.boot,
    };
    assert_eq!(LocalProcess::observe(1).unwrap(), running);
    assert!(running.alive());
    assert!(!running.gone());
    let reused = LocalProcess {
        start: init.start + 1,
        ..running
    };
    assert!(!reused.alive());
    assert!(reused.gone());
    let (_, listed) = (process::processes().unwrap().into_iter())
        .find(|(pid, _)| *pid == 1)
        .unwrap();
    assert_eq!(listed.start, init.start);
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
