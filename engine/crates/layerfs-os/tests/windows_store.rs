//! Each NTFS run owns its directory. No database or existing Store is used.
#![cfg(windows)]

use layerfs_os::windows_store::{identity, Directory, Store};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[test]
fn reject_ambiguous_or_remote_names_before_acquisition() {
    for item in [
        r"relative\db",
        r"D:folder\db",
        r"\\host\share\db",
        r"\\?\D:\folder\db",
        r"D:\folder\db:stream",
        r"D:\folder\..\db",
        r"D:\folder\\db",
        r"D:\folder\CON.db",
        r"D:\folder\NUL",
        r"D:\folder\name.",
    ] {
        assert!(Directory::fresh(Path::new(item)).is_err());
    }
}

fn root() -> PathBuf {
    let dir = PathBuf::from(std::env::var_os("LAYERFS_TEST_NTFS_ROOT").unwrap());
    assert!(dir.is_absolute() && dir.is_dir());
    dir
}

fn acquire(path: &Path) -> layerfs_os::windows_store::Writer {
    Store::open(path).unwrap().writer(true).unwrap().unwrap()
}

#[test]
#[ignore = "private local NTFS fixture, one non-elevated user, inherited owner-only ACL"]
fn local_store_files() {
    let home = root();
    let dir = home.join("private");
    fs::create_dir(&dir).unwrap();
    let path = dir.join("primary");
    let guard = Directory::fresh(&path).unwrap();
    assert!(fs::rename(&dir, home.join("replaced")).is_err());
    fs::File::create_new(&path).unwrap();
    let original = identity(&path).unwrap();
    let owner = Store::open(&path).unwrap();
    drop(guard);

    let input = home.join("source files");
    let child = input.join("目录");
    fs::create_dir(&input).unwrap();
    fs::create_dir(&child).unwrap();
    fs::write(child.join("note"), b"preserved").unwrap();
    let pinned = owner.pin_init_source(&child).unwrap();
    let moved = home.join("moved-input");
    assert!(fs::rename(&input, &moved).is_err());
    assert!(fs::rename(&child, &moved).is_err());
    assert!(!moved.try_exists().unwrap());
    assert_eq!(fs::read(child.join("note")).unwrap(), b"preserved");
    assert!(owner.pin_init_source(&home.join("redirect")).is_err());
    assert!(owner
        .pin_init_source(&input.join("..").join("target"))
        .is_err());
    drop(pinned);
    fs::rename(&input, &moved).unwrap();
    assert_eq!(fs::read(moved.join("目录/note")).unwrap(), b"preserved");
    println!("CHECK pinned source and ancestors, rejected junction and relative components");
    assert!(Directory::fresh(&path).is_err());
    assert!(fs::rename(&path, dir.join("moved")).is_err());
    let initial = owner.sidecars().unwrap();
    let side = dir.join("primary-wal");
    fs::File::create_new(&side).unwrap();
    initial.verify(&owner).unwrap();
    let with_side = owner.sidecars().unwrap();
    assert!(fs::rename(&side, dir.join("moved-wal")).is_err());
    drop(with_side);
    fs::hard_link(&side, dir.join("alias")).unwrap();
    assert!(owner.sidecars().is_err());
    assert!(initial.verify(&owner).is_err());
    assert_eq!(identity(&path).unwrap(), original);
    let alt = dir.join("other");
    fs::hard_link(&path, &alt).unwrap();
    assert!(identity(&path).is_err());
    assert!(Store::open(&alt).is_err());
    assert!(owner.sidecars().is_err());
    fs::File::create_new(dir.join("fresh-shm")).unwrap();
    assert!(Directory::fresh(&dir.join("fresh")).is_err());
    assert!(!dir.join("fresh").exists());
    println!("CHECK NTFS pins, new sidecar, ambiguous main, linked sidecar and orphan refusal");

    let redirect = home.join("redirect");
    let target = home.join("target");
    // The kernel can already refuse traversal of an untrusted mount
    // point. Verify its type and destination without entering it.
    use std::os::windows::fs::MetadataExt;
    assert_ne!(
        fs::symlink_metadata(&redirect).unwrap().file_attributes() & 0x400,
        0
    );
    let link = fs::read_link(&redirect).unwrap();
    let text = link.to_str().unwrap();
    assert_eq!(
        Path::new(text.strip_prefix(r"\\?\").unwrap_or(text)),
        target
    );
    Directory::fresh(&target.join("fresh")).unwrap();
    assert!(Directory::fresh(&redirect.join("fresh")).is_err());
    assert!(!target.join("fresh").exists());
    println!("CHECK NTFS junction refused, target still empty");
}

#[test]
#[ignore = "private local NTFS fixture and a test child"]
fn writer_ownership() {
    let dir = root().join("writer");
    let path = dir.join("lane");
    let observed = dir.join("observed");
    const ROLE: &str = "LAYERFS_TEST_STORE_CONTENDER";
    if std::env::var_os(ROLE).is_some() {
        assert!(Store::open(&path).unwrap().writer(false).unwrap().is_none());
        fs::File::create_new(observed).unwrap();
        let mine = acquire(&path);
        assert_eq!(fs::metadata(&path).unwrap().len(), 0);
        assert!(mine.release().is_ok());
        return;
    }
    fs::create_dir(&dir).unwrap();
    fs::File::create_new(&path).unwrap();
    let original = identity(&path).unwrap();
    let mine = acquire(&path);
    // The writer alone pins the admitted file and its directory.
    assert!(fs::rename(&path, dir.join("other-file")).is_err());
    assert!(fs::rename(&dir, dir.with_file_name("other-dir")).is_err());
    assert_eq!(identity(&path).unwrap(), original);
    assert!(Store::open(&path).unwrap().writer(false).unwrap().is_none());
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "writer_ownership",
            "--test-threads=1",
        ])
        .env(ROLE, "child")
        .stdin(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let until = Instant::now() + Duration::from_secs(12);
    while !observed.is_file() && child.try_wait().unwrap().is_none() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(15));
    }
    let blocked = observed.is_file() && child.try_wait().unwrap().is_none();
    let release = mine.release();
    let exit = loop {
        if let Some(exit) = child.try_wait().unwrap() {
            break exit;
        }
        if Instant::now() >= until {
            let _ = child.kill();
            child.wait().unwrap();
            panic!("writer admission failed to settle");
        }
        std::thread::sleep(Duration::from_millis(15));
    };
    assert!(blocked && release.is_ok() && exit.success());
    let final_lock = Store::open(&path).unwrap().writer(false).unwrap().unwrap();
    assert!(final_lock.release().is_ok());
    assert_eq!(fs::metadata(&path).unwrap().len(), 0);
    assert_eq!(identity(&path).unwrap(), original);
    println!("CHECK NTFS separate handles and child exclusion, release and reacquisition, no file growth");
}

#[test]
fn private_controller_record_requires_its_original_scope() {
    use layerfs_os::windows_credential::{open, seal};
    let bytes = b"synthetic Windows controller test record";
    let scope = b"home/one/client";
    let sealed = seal(bytes.to_vec(), scope).unwrap();
    assert!(!sealed.windows(bytes.len()).any(|part| part == bytes));
    assert_eq!(open(sealed.clone(), scope).unwrap(), bytes);
    assert!(open(sealed.clone(), b"home/two/client").is_err());
    assert!(open(sealed.clone(), b"home/one/binding").is_err());
    assert!(open(sealed[..sealed.len() / 2].to_vec(), scope).is_err());
    assert!(open(Vec::new(), scope).is_err());
    assert!(seal(Vec::new(), scope).is_err());
    assert!(seal(bytes.to_vec(), b"").is_err());
}

#[test]
#[ignore = "private local NTFS fixture, one non-elevated user"]
fn refuse_old_and_replaced_workspace_files() {
    use layerfs_os::windows_store::WorkspaceSlot;
    use std::io::Write;
    let dir = root().join("runtime");
    fs::create_dir(&dir).unwrap();
    let path = dir.join("1.sqlite");
    assert!(WorkspaceSlot::prepare(&dir.join("template.sqlite"), 1).is_err());
    assert!(WorkspaceSlot::prepare(&path, 2).is_err());
    let slot = WorkspaceSlot::prepare(&path, 1).unwrap();
    let mut created = fs::File::create_new(&path).unwrap();
    created.write_all(b"original").unwrap();
    let witnessed = slot.bind().unwrap();
    drop(created);
    let moved = dir.join("kept.sqlite");
    fs::rename(&path, &moved).unwrap();
    let mut other = fs::File::create_new(&path).unwrap();
    other.write_all(b"replacement").unwrap();
    drop(other);
    assert!(WorkspaceSlot::prepare(&path, 1).is_err());
    let (why, original) = witnessed.remove_after_close().unwrap_err();
    assert_eq!(why.kind(), std::io::ErrorKind::InvalidInput);
    assert!(original.is_some());
    assert_eq!(fs::read(&path).unwrap(), b"replacement");
    assert_eq!(fs::read(moved).unwrap(), b"original");
    println!("CHECK old names and both file identities retained after replacement");
}
