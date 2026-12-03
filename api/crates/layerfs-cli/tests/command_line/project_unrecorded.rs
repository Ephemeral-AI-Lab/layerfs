//! `project delete` on the command line removes a home entry with no
//! record (`outcome: entry_removed`), the leftover `NameTaken` and the
//! doctor point at, and leaves an entry on record to the full delete.
use layerfs_api::home::{self, paths, private_dir};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const LAYERFS: &str = env!("CARGO_BIN_EXE_layerfs");

fn home_path(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("lfs-cli-unrecorded-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn layerfs(home: &Path, words: &[&str]) -> Output {
    Command::new(LAYERFS)
        .args(words)
        .env("LAYERFS_ROOT", home)
        .output()
        .unwrap()
}

#[test]
fn project_delete_removes_a_folder_with_no_record() {
    let home = home_path("delete");
    home::open(&home).unwrap();
    let created = layerfs(&home, &["store", "create", "shop"]);
    assert_eq!(created.status.code(), Some(0), "{created:?}");
    let orphan = paths::project_dir(&home, "shop", "orphan");
    private_dir(&orphan).unwrap();
    std::fs::write(orphan.join("leftover"), b"x").unwrap();
    let out = layerfs(
        &home,
        &["project", "delete", "shop/orphan", "--detail", "--json"],
    );
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let said = String::from_utf8(out.stdout).unwrap();
    assert!(said.contains("\"outcome\":\"entry_removed\""), "{said}");
    assert!(!orphan.exists(), "the entry is gone");
    std::fs::remove_dir_all(home).unwrap();
}
