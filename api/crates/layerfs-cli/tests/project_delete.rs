//! `project delete` on the command line: a home entry with no record is
//! the leftover `project prune` used to remove, so the call removes it
//! (prune's checks and messages included); an entry on record is the
//! delete's own, and its help has no `prune` call left to list.
use layerfs_api::home::{self, paths, private_dir};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const LAYERFS: &str = env!("CARGO_BIN_EXE_layerfs");

fn home_path(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("lfs-cli-delete-{tag}-{}", std::process::id()));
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
fn project_delete_removes_a_leftover_with_no_record() {
    let home = home_path("leftover");
    home::open(&home).unwrap();
    let created = layerfs(&home, &["store", "create", "shop"]);
    assert_eq!(created.status.code(), Some(0), "{created:?}");
    // a real folder with no record is the leftover the delete removes now
    let orphan = paths::project_dir(&home, "shop", "orphan");
    private_dir(&orphan).unwrap();
    std::fs::write(orphan.join("sealed.sqlite"), b"leftover").unwrap();
    let out = layerfs(&home, &["project", "delete", "shop/orphan"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(String::from_utf8(out.stdout).unwrap(), "{\"ok\":true}\n");
    assert!(!orphan.exists(), "the leftover is gone");
    // no entry at all is the delete's own `NoSuchProject`
    let out = layerfs(&home, &["project", "delete", "shop/none"]);
    assert_eq!(out.status.code(), Some(125), "{out:?}");
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(err.contains("\"error\":\"NotFound\""), "{err}");
    assert!(err.contains("no project shop/none"), "{err}");
    // a Store the home does not record is not this call's leftover either
    let out = layerfs(&home, &["project", "delete", "nope/x"]);
    assert_eq!(out.status.code(), Some(125), "{out:?}");
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(err.contains("no Store named nope"), "{err}");
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn project_delete_keeps_its_own_refusal_for_an_entry_on_record() {
    let home = home_path("recorded");
    home::open(&home).unwrap();
    let created = layerfs(&home, &["store", "create", "shop"]);
    assert_eq!(created.status.code(), Some(0), "{created:?}");
    // A record that cannot be read is still on record: the no-record arm
    // does not touch it, and the delete's own refusal names the record.
    let held = paths::project_dir(&home, "shop", "held");
    private_dir(&held).unwrap();
    std::fs::write(held.join("record.json"), "{not json").unwrap();
    let out = layerfs(&home, &["project", "delete", "shop/held"]);
    assert_eq!(out.status.code(), Some(125), "{out:?}");
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(err.contains("\"error\":\"Failed\""), "{err}");
    assert!(!err.contains("prune"), "{err}");
    assert!(held.exists(), "an entry on record is left alone");
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn project_help_lists_no_prune_call() {
    let home = home_path("help");
    home::open(&home).unwrap();
    let family = String::from_utf8(layerfs(&home, &["help", "project"]).stdout).unwrap();
    assert!(
        !family.lines().any(|line| line.contains("prune")),
        "{family}"
    );
    let call = layerfs(&home, &["help", "project", "prune"]);
    assert_eq!(call.status.code(), Some(2), "{call:?}");
    let err = String::from_utf8(call.stderr).unwrap();
    assert!(err.contains("no help for `project prune`"), "{err}");
    std::fs::remove_dir_all(home).unwrap();
}
