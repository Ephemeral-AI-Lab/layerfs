use crate::guard::{refuse_open, sidecar, Verified};
use std::fs;

#[test]
fn a_sidecar_without_its_database_blocks_restore() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let path = std::env::temp_dir().join(format!("pull-{}.pulling", std::process::id()));
    for suffix in ["-wal", "-shm", "-journal"] {
        let residue = sidecar(&path, suffix);
        let file = fs::File::create_new(&residue).unwrap();
        file.set_len(4096).unwrap();
        assert!(refuse_open(&path).unwrap_err().contains(suffix));
        assert_eq!(fs::metadata(&residue).unwrap().len(), 4096);
        fs::remove_file(residue).unwrap();
        refuse_open(&path).unwrap();
    }
}

#[test]
fn a_truncated_download_keeps_its_inode_but_loses_its_verification() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let path = std::env::temp_dir().join(format!("restore-pin-{}", std::process::id()));
    let file = std::fs::File::create_new(&path).unwrap();
    std::fs::remove_file(path).unwrap();
    file.set_len(4096).unwrap();
    let before = Verified::new(file.metadata().unwrap()).unwrap();
    file.set_len(0).unwrap();
    let after = Verified::new(file.metadata().unwrap()).unwrap();
    assert_eq!(before.identity, after.identity);
    assert!(before != after);
}
