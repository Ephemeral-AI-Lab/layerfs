//! A host daemon's build is the sha256 of its executable (one-root §3.4):
//! a byte-identical copy of a build folder anywhere is the same build, and
//! a file with one byte changed is another. No path or file identity
//! decides it (`route::place::runs`).
use layerfs_protocol::daemon::DaemonBuild;
use layerfs_sandbox::route::place::runs;

/// The build a daemon started from the file at `path` names.
fn started_from(path: &std::path::Path) -> DaemonBuild {
    use sha2::Digest;
    DaemonBuild {
        stamp: "unknown".to_owned(),
        sha256: sha2::Sha256::digest(std::fs::read(path).unwrap()).into(),
    }
}

#[test]
fn a_copy_in_another_folder_is_the_same_build_and_one_changed_byte_another() {
    let dir = std::env::temp_dir().join(format!("lfs-daemon-build-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (a, b, c) = (dir.join("a/bin"), dir.join("b/bin"), dir.join("c/bin"));
    for folder in [&a, &b, &c] {
        std::fs::create_dir_all(folder).unwrap();
    }
    let bytes: Vec<u8> = (0..100_000u32).map(|i| (i % 251) as u8).collect();
    let original = a.join("layerfs-daemon");
    std::fs::write(&original, &bytes).unwrap();
    let started = started_from(&original);
    assert!(runs(&started, &original), "its own file");
    // a copy elsewhere: another path, inode and modification time
    let copy = b.join("layerfs-daemon");
    std::fs::copy(&original, &copy).unwrap();
    assert!(
        runs(&started, &copy),
        "a byte-identical copy is the same build"
    );
    // one byte changed
    let mut changed = bytes.clone();
    changed[50_000] ^= 1;
    let other = c.join("layerfs-daemon");
    std::fs::write(&other, &changed).unwrap();
    assert!(!runs(&started, &other), "one changed byte is another build");
    // the same path rewritten since a look is read again
    std::thread::sleep(std::time::Duration::from_millis(20));
    std::fs::write(&copy, &changed).unwrap();
    assert!(!runs(&started, &copy), "a rewritten file is read again");
    // a file that is not there is no build
    assert!(!runs(&started, &dir.join("missing")));
    std::fs::remove_dir_all(&dir).unwrap();
}
