//! Real kernel mounts on the direct (root) route at an explicit target
//! (host mode `--path` uses the same request): a non-empty target is
//! refused `Invalid` at `attach:target` before any mount; an empty one is
//! adopted under its canonical path, served to the command identity through
//! `allow_other`, and kept, empty, after the unmount.
#![cfg(target_os = "linux")]
use crate::mounted;
use crate::mutating;
use layerfs_daemon::workspace::Failure;
use layerfs_protocol::daemon::{ControlCode, MountPhase, Reply};
use mounted::COMMAND;
use mutating::{harness, shell};
use std::{fs, os::unix::fs::PermissionsExt};

#[test]
fn an_explicit_target_is_adopted_served_and_kept() {
    let (f, h) = harness("explicit-target");
    let places = f.directory.join("places");
    fs::create_dir(&places).unwrap();
    fs::set_permissions(&places, fs::Permissions::from_mode(0o755)).unwrap();
    let full = places.join("full");
    fs::create_dir(&full).unwrap();
    fs::write(full.join("note"), b"x").unwrap();
    let target = places.join("work");
    fs::create_dir(&target).unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();
    let token = h.bind(71);
    match h.try_attach_at(token, &full) {
        Err(Failure::Kernel(kernel)) => {
            assert_eq!(
                (kernel.code, kernel.phase),
                (ControlCode::Invalid, "attach:target")
            );
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(h.phase(token), MountPhase::Unattached);
    assert!(mounted::mount_entry(full.to_str().unwrap()).is_none());
    let ready = match h.try_attach_at(token, &target).unwrap().reply {
        Reply::Ready(ready) => *ready,
        other => panic!("{other:?}"),
    };
    let point = fs::canonicalize(&target).unwrap();
    assert_eq!(std::path::Path::new(&ready.directory), point);
    let out = shell(
        COMMAND,
        &format!("echo adopted > {0}/a.txt && cat {0}/a.txt", point.display()),
    );
    assert!(out.status.success(), "{out:?}");
    assert_eq!(out.stdout, b"adopted\n");
    mutating::quiet(&h, token);
    h.try_unmount(token).unwrap();
    assert!(mounted::mount_entry(point.to_str().unwrap()).is_none());
    assert!(point.is_dir(), "an adopted target is kept");
    assert_eq!(fs::read_dir(&point).unwrap().count(), 0);
    assert_eq!(fs::read_dir(&h.mounts).unwrap().count(), 0);
    drop(h);
    f.cleanup();
}

/// Kernel mounts at `point` in this process's mount table.
fn stacked(point: &std::path::Path) -> usize {
    let point = point.to_str().unwrap();
    fs::read_to_string("/proc/self/mountinfo")
        .unwrap()
        .lines()
        .filter(|line| line.split(' ').nth(4) == Some(point))
        .count()
}
fn refused(outcome: Result<layerfs_daemon::workspace::Success, Failure>, why: &str) {
    match outcome {
        Err(Failure::Kernel(kernel)) => {
            assert_eq!(
                (kernel.code, kernel.phase),
                (ControlCode::Invalid, "attach:target"),
                "{why}"
            );
            assert!(kernel.detail.contains(why), "{kernel:?}");
        }
        other => panic!("{why}: {other:?}"),
    }
}

/// One explicit target is held by one Workspace from its check to its
/// detach: a second attach, after the first or racing it, is refused
/// `Invalid` at `attach:target` with nothing stacked; the unmount frees it.
#[test]
fn an_explicit_target_is_held_by_one_workspace() {
    let (f, h) = harness("explicit-held");
    let places = f.directory.join("places");
    for name in ["one", "race"] {
        fs::create_dir_all(places.join(name)).unwrap();
    }
    let point = fs::canonicalize(places.join("one")).unwrap();
    let (first, second) = (h.bind(72), h.bind(73));
    assert!(matches!(
        h.try_attach_at(first, &point).unwrap().reply,
        Reply::Ready(_)
    ));
    refused(h.try_attach_at(second, &point), "held by another");
    refused(
        h.try_attach_at(second, &places.join("race/../one")),
        "held by another",
    );
    assert_eq!(h.phase(second), MountPhase::Unattached);
    assert_eq!(stacked(&point), 1);
    h.try_unmount(first).unwrap();
    assert_eq!(stacked(&point), 0);
    assert!(matches!(
        h.try_attach_at(second, &point).unwrap().reply,
        Reply::Ready(_)
    ));
    h.try_unmount(second).unwrap();
    // Two attaches race for one target: exactly one mounts it.
    let race = fs::canonicalize(places.join("race")).unwrap();
    let tokens = [h.bind(74), h.bind(75)];
    let barrier = std::sync::Barrier::new(2);
    let outcomes: Vec<_> = std::thread::scope(|scope| {
        let racers: Vec<_> = (tokens.iter())
            .map(|&token| {
                let (barrier, h, race) = (&barrier, &h, &race);
                scope.spawn(move || {
                    barrier.wait();
                    h.try_attach_at(token, race)
                })
            })
            .collect();
        racers
            .into_iter()
            .map(|racer| racer.join().unwrap())
            .collect()
    });
    let mut won = Vec::new();
    for (token, outcome) in tokens.into_iter().zip(outcomes) {
        match outcome {
            Ok(success) => {
                assert!(matches!(success.reply, Reply::Ready(_)));
                won.push(token);
            }
            other => refused(other, "held by another"),
        }
    }
    assert_eq!(won.len(), 1, "exactly one attach holds the target");
    assert_eq!(stacked(&race), 1);
    h.try_unmount(won[0]).unwrap();
    assert_eq!(stacked(&race), 0);
    drop(h);
    f.cleanup();
}

/// A target that is already a mount point (a tmpfs here) and a symbolic
/// link to an empty directory are refused `Invalid` at `attach:target`
/// before any mount.
#[test]
fn a_mount_point_or_a_symbolic_link_target_is_refused() {
    let (f, h) = harness("explicit-refused");
    let places = f.directory.join("places");
    let (busy, empty) = (places.join("busy"), places.join("empty"));
    fs::create_dir_all(&busy).unwrap();
    fs::create_dir_all(&empty).unwrap();
    std::os::unix::fs::symlink(&empty, places.join("link")).unwrap();
    let tmpfs = std::process::Command::new("mount")
        .args(["-t", "tmpfs", "layerfs-test", busy.to_str().unwrap()])
        .status()
        .unwrap();
    assert!(tmpfs.success(), "{tmpfs:?}");
    let busy = fs::canonicalize(&busy).unwrap();
    let token = h.bind(76);
    refused(h.try_attach_at(token, &busy), "already a mount point");
    assert_eq!(stacked(&busy), 1);
    refused(
        h.try_attach_at(token, &places.join("link")),
        "not a directory",
    );
    assert_eq!(h.phase(token), MountPhase::Unattached);
    let umount = std::process::Command::new("umount")
        .arg(&busy)
        .status()
        .unwrap();
    assert!(umount.success(), "{umount:?}");
    drop(h);
    f.cleanup();
}

/// A target under a hung mount (a FUSE connection nobody serves) stalls
/// only its own attach: the target checks run outside the daemon's target
/// lock, so meanwhile another Workspace attaches at a target of its own and
/// one unmounts, which releases its hold under the registry lock. Closing
/// the device aborts the connection and the stalled attach is refused.
#[test]
fn a_target_under_a_hung_mount_stalls_only_its_own_attach() {
    use nix::fcntl::{fcntl, FcntlArg, FdFlag};
    use std::{os::fd::AsRawFd, process::Command, sync::mpsc, time::Duration};
    let (f, h) = harness("explicit-hung");
    let places = f.directory.join("places");
    for name in ["hung", "one", "two"] {
        fs::create_dir_all(places.join(name)).unwrap();
    }
    let hung = places.join("hung");
    let device = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/fuse")
        .unwrap();
    fcntl(&device, FcntlArg::F_SETFD(FdFlag::empty())).unwrap();
    let options = format!(
        "fd={},rootmode=40000,user_id=0,group_id=0",
        device.as_raw_fd()
    );
    let mounted = Command::new("mount")
        .args(["-i", "-t", "fuse", "-o", &options, "layerfs-hung"])
        .arg(&hung)
        .status()
        .unwrap();
    assert!(mounted.success(), "{mounted:?}");
    let (first, stalled, other) = (h.bind(77), h.bind(78), h.bind(79));
    assert!(matches!(
        h.try_attach_at(first, &places.join("one")).unwrap().reply,
        Reply::Ready(_)
    ));
    let mut device = Some(device);
    let (waited, outcome) = std::thread::scope(|scope| {
        let blocked = scope.spawn(|| h.try_attach_at(stalled, &hung.join("inner")));
        std::thread::sleep(Duration::from_millis(500));
        let stuck = !blocked.is_finished();
        let (send, receive) = mpsc::channel();
        let (h, places) = (&h, &places);
        scope.spawn(move || {
            let attached = h.try_attach_at(other, &places.join("two"));
            let unmounted = h.try_unmount(first);
            let _ = send.send((attached.is_ok(), unmounted.is_ok()));
        });
        let waited = receive.recv_timeout(Duration::from_secs(20));
        // Abort the unserved connection either way, so nothing stays stuck.
        drop(device.take());
        ((stuck, waited), blocked.join().unwrap())
    });
    let lazy = Command::new("umount")
        .arg("-l")
        .arg(&hung)
        .status()
        .unwrap();
    assert!(lazy.success(), "{lazy:?}");
    let (stuck, waited) = waited;
    assert!(stuck, "the attach under the hung mount did not stall");
    assert_eq!(
        waited,
        Ok((true, true)),
        "another attach and an unmount waited on the stalled one"
    );
    assert!(outcome.is_err(), "{outcome:?}");
    assert_eq!(h.phase(stalled), MountPhase::Unattached);
    h.try_unmount(other).unwrap();
    drop(h);
    f.cleanup();
}

#[test]
fn an_empty_same_device_bind_is_already_a_mount_point() {
    use nix::mount::{mount, umount, MsFlags};
    use std::os::unix::fs::MetadataExt;

    let (f, h) = harness("explicit-bind");
    let target = f.directory.join("target");
    let source = f.directory.join("source");
    fs::create_dir(&target).unwrap();
    fs::create_dir(&source).unwrap();
    let token = h.bind(79);
    mount(
        Some(&source),
        &target,
        None::<&str>,
        MsFlags::MS_BIND,
        None::<&str>,
    )
    .unwrap();
    let outcome = h.try_attach_at(token, &target);
    let layers = stacked(&target);
    let visible = fs::metadata(&target).unwrap().ino();
    let original = fs::metadata(&source).unwrap().ino();
    if layers == 1 && visible == original {
        umount(&target).unwrap();
    }
    assert_eq!((layers, visible), (1, original));
    refused(outcome, "already a mount point");
    assert_eq!(h.phase(token), MountPhase::Unattached);
    assert!(matches!(
        h.release(token).unwrap().reply,
        Reply::Unmounted(_)
    ));
    h.stop();
    f.cleanup();
}
