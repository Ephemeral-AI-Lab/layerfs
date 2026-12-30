//! The preflight must distinguish an empty result from no mount table.
#![cfg(target_os = "linux")]
use layerfs_fuse::mount::{self, is_mount_point, mounted_at, scan_table, MountDirectory};
use nix::errno::Errno;
use std::fs;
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

#[test]
fn missing_mount_table_does_not_prove_detach() {
    let target = Path::new("/layerfs-no-mount-here");
    assert_eq!(
        scan_table(Path::new("/proc/self/no-such-mount-table"), target, None)
            .unwrap_err()
            .kind(),
        ErrorKind::NotFound
    );
    assert_eq!(mounted_at(target).unwrap(), None);
}

#[test]
fn detached_session_leaves_a_replacement_directory_alone() {
    let path = std::env::temp_dir().join(format!("layerfs-dir-{}", std::process::id()));
    fs::create_dir(&path).unwrap();
    let original = MountDirectory::open(&path).unwrap();
    fs::remove_dir(&path).unwrap();
    fs::create_dir(&path).unwrap();
    let error = original.remove(&path).unwrap_err();
    assert_eq!(error.raw_os_error(), Some(Errno::ESTALE as i32));
    assert!(path.is_dir());
    fs::remove_dir(&path).unwrap();
}

#[test]
fn forced_detach_rejects_a_replacement_or_bind_mount() {
    let bound = mount::MountEntry {
        id: 30,
        device: (0, 70),
        filesystem: "fuse".into(),
        source: "layerfs".into(),
        options: String::new(),
        super_options: String::new(),
    };
    let mut current = bound.clone();
    assert!(bound.same_mount(&current));
    current.id += 1;
    assert!(!bound.same_mount(&current));
    current.id = bound.id;
    current.device.1 += 1;
    assert!(!bound.same_mount(&current));
    current = bound.clone();
    current.source.push_str("-other");
    assert!(!bound.same_mount(&current));
    current = bound.clone();
    current.filesystem = "tmpfs".into();
    assert!(!bound.same_mount(&current));
    current = bound.clone();
    current.options = "rw".into();
    assert!(bound.same_mount(&current));
}
