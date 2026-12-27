//! Local kernel checks. Every test owns a fresh NTFS directory.
#![cfg(windows)]
#![forbid(unsafe_code)]
use layerfs_win32::{ntfs, private, writer::Lane};
use std::{fs, path::PathBuf};

fn fixture(name: &str) -> PathBuf {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("layerfs-{name}-{}-{nonce}", std::process::id()))
}
#[test]
fn checkpoint_publication_checks_the_slot_and_keeps_the_installed_identity() {
    use std::os::windows::fs::OpenOptionsExt;
    let dir = fixture("checkpoint");
    private::create(&dir).unwrap();
    let tmp = dir.join("new.tmp");
    let dst = dir.join("slot.lfc");
    let other = dir.join("nested");
    fs::create_dir(&other).unwrap();
    fs::write(&tmp, b"one").unwrap();
    assert!(ntfs::install_checkpoint(&tmp, &tmp, false).is_err());
    assert!(ntfs::install_checkpoint(&tmp, &other.join("slot.lfc"), false).is_err());
    assert!(!other.join("slot.lfc").exists());
    ntfs::install_checkpoint(&tmp, &dst, false).unwrap();
    assert!(!tmp.exists());
    fs::write(&tmp, b"two").unwrap();
    let identity = |path: &PathBuf| {
        ntfs::checked_file(&fs::File::open(path).unwrap(), path)
            .unwrap()
            .identity
    };
    let expected = identity(&tmp);
    assert_ne!(identity(&dst), expected);
    assert!(ntfs::install_checkpoint(&tmp, &dst, false).is_err());
    let reader = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&dst)
        .unwrap();
    assert!(ntfs::install_checkpoint(&tmp, &dst, true).is_err());
    assert_eq!(fs::read(&dst).unwrap(), b"one");
    assert_eq!(identity(&tmp), expected);
    drop(reader);
    ntfs::install_checkpoint(&tmp, &dst, true).unwrap();
    assert_eq!(identity(&dst), expected);
    assert_eq!(fs::read(&dst).unwrap(), b"two");
    assert!(!tmp.exists());
    fs::remove_file(dst).unwrap();
    fs::remove_dir(other).unwrap();
    fs::remove_dir(dir).unwrap();
}

#[test]
fn second_writer_cannot_enter_the_lane_and_release_restores_access() {
    let dir = fixture("lane");
    private::create(&dir).unwrap();
    private::check(&dir).unwrap();
    let first = Lane::acquire(&dir, false).unwrap().unwrap();
    assert!(Lane::acquire(&dir, false).unwrap().is_none());
    assert!(first.release().is_ok());
    let second = Lane::acquire(&dir, false).unwrap().unwrap();
    assert!(second.release().is_ok());
    fs::remove_file(dir.join(".layerfs-writer")).unwrap();
    fs::remove_dir(dir).unwrap();
}

#[test]
fn ordinary_inherited_acl_does_not_admit_a_writer() {
    let dir = fixture("inherited");
    fs::create_dir(&dir).unwrap();
    assert!(private::check(&dir).is_err());
    assert!(Lane::acquire(&dir, false).is_err());
    assert!(!dir.join(".layerfs-writer").exists());
    fs::remove_dir(dir).unwrap();
}

#[test]
fn a_second_name_or_replacement_invalidates_the_retained_file() {
    let dir = fixture("identity");
    private::create(&dir).unwrap();
    let path = dir.join("original");
    let other = dir.join("other");
    let held = fs::File::create_new(&path).unwrap();
    let before = ntfs::checked_file(&held, &path).unwrap();
    fs::hard_link(&path, &other).unwrap();
    assert!(ntfs::checked_file(&held, &path).is_err());
    fs::remove_file(&other).unwrap();
    fs::rename(&path, &other).unwrap();
    assert_eq!(
        ntfs::checked_file(&held, &other).unwrap().identity,
        before.identity
    );
    fs::write(&path, b"replacement").unwrap();
    assert!(ntfs::checked_file(&held, &path).is_err());
    drop(held);
    fs::remove_file(path).unwrap();
    fs::remove_file(other).unwrap();
    fs::remove_dir(dir).unwrap();
}

#[test]
fn links_remain_relative_after_rename_and_windows_name_normalization() {
    use layerfs_win32::links::relative;
    for name in [
        "",
        ".",
        "../secret",
        r"dir\..\secret",
        "/absolute",
        r"C:outside",
        r"\\server\share",
        "NUL",
        "LPT1.dat",
        "a:stream",
        "dir./file",
        "abc ",
        "f\0ile",
    ] {
        assert!(relative(name, false).is_err(), "accepted {name:?}");
    }
    assert_eq!(relative(r".\sub\中文.txt", false).unwrap(), "sub/中文.txt");
    assert_eq!(relative("folder", true).unwrap(), "folder/");
}

#[test]
fn protected_login_needs_the_original_context() {
    let password = b"dummy login for DPAPI test";
    let encoded = private::protect(password, b"store one").unwrap();
    assert!(!encoded.windows(password.len()).any(|w| w == password));
    assert_eq!(
        private::unprotect(&encoded, b"store one").unwrap(),
        password
    );
    assert!(private::unprotect(&encoded, b"store two").is_err());
    assert!(private::unprotect(&[], b"store one").is_err());
}
