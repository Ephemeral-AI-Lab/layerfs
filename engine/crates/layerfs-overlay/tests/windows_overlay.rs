//! A Windows Overlay is disposable per Workspace and independent of any Store.
#![cfg(windows)]

use layerfs_overlay::{Overlay, OverlayError, ProfileConfig};
use std::{fs, path::PathBuf};

fn directory(case: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("layerfs-overlay-{case}-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    dir
}

#[test]
fn windows_fresh_file_stays_owned_through_the_checked_close() {
    let dir = directory("owner");
    let path = dir.join("state.sqlite");
    let moved = dir.join("moved.sqlite");
    let created = Overlay::create_observed(&path, ProfileConfig::default());
    let db = created.result.unwrap();
    assert_eq!(created.work.file_create_calls, 1);
    assert_eq!(created.work.file_copy_calls, 0);
    assert_eq!(created.work.sqlite_open_calls, 1);
    assert!(created.work.allocation_state.is_none());
    assert!(db.logical_bytes().unwrap() > 0);
    assert_eq!(db.profile().journal_mode, "memory");
    assert_eq!(db.profile().synchronous, 0);
    assert_eq!(db.profile().locking_mode, "exclusive");
    assert_eq!(db.profile().busy_timeout, 0);
    assert_eq!(db.profile().mmap_size, 0);
    // Disk allocation is unknown on Windows. Reading an unsupported metric
    // may neither substitute file length nor quarantine a live Overlay.
    assert!(matches!(
        db.allocation(),
        Err(OverlayError::UnsupportedPlatform)
    ));
    assert!(matches!(
        db.space_below(1),
        Err(OverlayError::UnsupportedPlatform)
    ));
    assert!(fs::rename(&path, &moved).is_err());
    assert!(fs::remove_file(&path).is_err());
    assert!(matches!(
        db.create_kernel_mount_named(19, false),
        Err(OverlayError::Stale)
    ));
    db.open_workspace([19; 32]).unwrap();
    let mount = db.create_kernel_mount_named(19, false).unwrap();
    assert_eq!(mount.root_serial(), 19);
    assert_eq!(db.retained_kernel_mount().unwrap(), Some(mount));
    assert!(db.create_kernel_mount_named(20, false).is_err());
    db.revoke_kernel_mount(mount).unwrap();
    db.close().unwrap();
    let closed = db.close_database_file().unwrap();
    assert!(fs::rename(&path, &moved).is_err());
    assert!(fs::remove_file(&path).is_err());
    drop(closed);
    fs::rename(&path, &moved).unwrap();
    fs::remove_file(moved).unwrap();
    fs::remove_dir(dir).unwrap();
}

#[test]
fn windows_template_produces_two_independent_writable_overlays() {
    let dir = directory("copy");
    let template = dir.join("empty.sqlite");
    let source = Overlay::create(&template, ProfileConfig::default()).unwrap();
    let retained = source.close_database_file().unwrap();
    let original = fs::read(&template).unwrap();
    assert_eq!(retained.logical_bytes().unwrap(), original.len() as u64);
    assert!(original.starts_with(b"SQLite format 3\0"));
    let paths = [dir.join("one.sqlite"), dir.join("two.sqlite")];
    let copies = paths.each_ref().map(|path| {
        let created = Overlay::copy_template_observed(path, ProfileConfig::default(), &template);
        let db = created.result.unwrap();
        assert_eq!(created.work.file_copy_calls, 1);
        assert_eq!(created.work.copied_bytes, original.len() as u64);
        assert_eq!(created.work.sqlite_open_calls, 1);
        db
    });
    copies[0].open_workspace([1; 32]).unwrap();
    copies[1].open_workspace([2; 32]).unwrap();
    assert_eq!(copies[0].state().unwrap().base_root, [1; 32]);
    assert_eq!(copies[1].state().unwrap().base_root, [2; 32]);
    let a = copies[0].create_kernel_mount_named(1, false).unwrap();
    let b = copies[1].create_kernel_mount_named(2, false).unwrap();
    assert_ne!(a.engine(), b.engine());
    assert!(copies[0].kernel_mount_state(b).is_err());
    assert_eq!(copies[1].retained_kernel_mount().unwrap(), Some(b));
    for ((db, mount), path) in copies.into_iter().zip([a, b]).zip(paths) {
        db.revoke_kernel_mount(mount).unwrap();
        db.close().unwrap();
        db.close_database().unwrap();
        fs::remove_file(path).unwrap();
    }
    assert_eq!(fs::read(&template).unwrap(), original);
    drop(retained);
    fs::remove_file(template).unwrap();
    fs::remove_dir(dir).unwrap();
}

#[test]
fn windows_create_never_opens_an_existing_database_or_an_alternate_stream() {
    let dir = directory("refusal");
    let path = dir.join("held");
    fs::write(&path, b"other owner").unwrap();
    let held = Overlay::create_observed(&path, ProfileConfig::default());
    assert!(held.result.is_err());
    assert_eq!(held.work.file_create_calls, 1);
    assert_eq!(held.work.sqlite_open_calls, 0);
    let stream = dir.join("held:stream");
    for other in [stream.as_path(), std::path::Path::new("relative.sqlite")] {
        let refused = Overlay::create_observed(other, ProfileConfig::default());
        assert!(refused.result.is_err());
        assert_eq!(refused.work.file_create_calls, 0);
        assert_eq!(refused.work.sqlite_open_calls, 0);
    }
    assert_eq!(fs::read(&path).unwrap(), b"other owner");
    assert!(fs::metadata(&stream).is_err());
    let output = dir.join("copy.sqlite");
    let failed = Overlay::copy_template_observed(&output, ProfileConfig::default(), &stream);
    assert!(failed.result.is_err());
    assert_eq!(failed.work.file_create_calls, 0);
    assert_eq!(failed.work.sqlite_open_calls, 0);
    assert!(!output.try_exists().unwrap());
    fs::remove_file(path).unwrap();
    fs::remove_dir(dir).unwrap();
}
