// Backup and restore use the Unix worker and Store administration APIs.
#![cfg(unix)]
mod family;
#[path = "../support/invariants.rs"]
mod invariants;
mod lost_reply;
mod not_listed;
mod older_file;
mod progress;
mod refusals;
mod requests;
#[path = "../support/root.rs"]
mod root;
mod rotate;
mod tree;
mod unchanged;
#[path = "../support/upgrade.rs"]
mod upgrade;
mod visibility;

// Restore staging is temporary. Store locks stay in place so every opener
// locks the same inode. No other hidden entry should survive a restore.
fn assert_store_locks(home: &std::path::Path, expected: &[&str]) {
    let mut locks = Vec::new();
    for entry in std::fs::read_dir(home.join("store")).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().into_string().unwrap();
        if name.starts_with('.') {
            assert!(entry.file_type().unwrap().is_file(), "{entry:?}");
            locks.push(name);
        }
    }
    locks.sort();
    assert_eq!(locks, expected);
}
