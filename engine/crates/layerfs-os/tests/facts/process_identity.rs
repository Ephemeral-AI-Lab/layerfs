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
    // A strong (session-id) mismatch is another boot: not alive. A weak
    // (fallback) mismatch may be a clock change, so the live pid and start
    // decide: alive, and signalling it is refused rather than faked.
    // boots_comparable(x, x) is false exactly when x is a fallback id
    let weak = me.boot.is_some_and(|b| !process::boots_comparable(b, b));
    if weak {
        assert!(other_boot.alive());
        assert_eq!(
            other_boot.signal(Signal::SIGTERM).unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
    } else {
        assert!(!other_boot.alive());
        // a process that is gone is not alive, and signalling it does nothing
        assert!(other_boot.signal(Signal::SIGTERM).is_ok());
    }
    // a record from before boot ids: matched by id and start, never signalled
    let legacy = LocalProcess { boot: None, ..me };
    assert!(legacy.alive());
    let refused = legacy.signal(Signal::SIGTERM).unwrap_err();
    assert_eq!(refused.kind(), std::io::ErrorKind::InvalidData);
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
    // A strong mismatch proves another boot; a weak (fallback) one may be
    // a clock change and proves nothing, so it is not gone.
    let weak = me.boot.is_some_and(|b| !process::boots_comparable(b, b));
    assert_eq!(
        LocalProcess {
            boot: me.boot.map(|boot| boot ^ 1),
            ..me
        }
        .gone(),
        !weak
    );
    // no process has this id (above every pid limit of both kernels)
    assert!(LocalProcess {
        pid: 999_999_999,
        ..me
    }
    .gone());
    // a start of 0 is unknown: a running process under the id proves
    // nothing, an absent one still proves it gone
    assert!(!LocalProcess { start: 0, ..me }.gone());
    assert!(LocalProcess {
        pid: 999_999_999,
        start: 0,
        ..me
    }
    .gone());
}

/// macOS names one boot by `kern.bootsessionuuid`, fixed for the boot, or,
/// when that cannot be read, by `kern.boottime`, which moves when the clock
/// is set: only two session ids are compared. Linux has one form, its boot
/// id.
#[test]
fn only_fixed_boot_ids_are_compared() {
    let (session, other_session) = (u128::MAX, u128::MAX - 1);
    let boottime = 1_798_000_000_000_000;
    assert!(process::boots_comparable(session, other_session));
    let linux = cfg!(target_os = "linux");
    assert_eq!(process::boots_comparable(session, boottime), linux);
    assert_eq!(process::boots_comparable(boottime, session), linux);
    assert_eq!(process::boots_comparable(boottime, boottime + 1), linux);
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
    // Only a strong mismatch proves another boot when the id cannot be read.
    // A recorded start of 0 is unknown, so a readable, running pid 1 proves
    // nothing on its start time either: gone only on the strong mismatch.
    let weak = me.boot.is_some_and(|b| !process::boots_comparable(b, b));
    assert_eq!(init.gone(), !weak);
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
