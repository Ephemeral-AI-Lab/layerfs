//! The preflight must distinguish an empty result from no mount table.
#![cfg(target_os = "linux")]
use layerfs_fuse::mount::is_mount_point;
use std::{io::ErrorKind, path::Path};

#[test]
fn an_unmounted_directory_has_no_row() {
    let path = std::env::temp_dir().join(format!("layerfs-check-{}", std::process::id()));
    std::fs::create_dir(&path).unwrap();
    let found = is_mount_point(&path);
    std::fs::remove_dir(&path).unwrap();
    assert!(!found.unwrap());
}

#[test]
#[ignore = "run with /proc masked in a private mount namespace"]
fn no_table_is_not_an_empty_table() {
    assert!(!Path::new("/proc/self/mountinfo").exists());
    assert_eq!(
        is_mount_point(Path::new("/tmp")).unwrap_err().kind(),
        ErrorKind::NotFound
    );
}

#[test]
#[ignore = "requires mounting tmpfs in a private Linux mount namespace"]
fn a_non_utf8_source_cannot_hide_a_mount() {
    use nix::mount::{mount, umount, MsFlags};
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

    let path = std::env::temp_dir().join(format!("layerfs-source-{}", std::process::id()));
    std::fs::create_dir(&path).unwrap();
    mount(
        Some(OsStr::from_bytes(b"raw-\xff")),
        &path,
        Some("tmpfs"),
        MsFlags::empty(),
        None::<&str>,
    )
    .unwrap();
    let found = is_mount_point(&path);
    umount(&path).unwrap();
    std::fs::remove_dir(&path).unwrap();
    assert_eq!(found.unwrap_err().kind(), ErrorKind::InvalidData);
}
