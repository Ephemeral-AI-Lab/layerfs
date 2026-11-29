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
