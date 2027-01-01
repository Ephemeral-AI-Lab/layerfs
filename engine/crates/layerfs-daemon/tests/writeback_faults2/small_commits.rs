//! Small Commits of a writeback Workspace: 20 with nothing to merge, 20 that
//! merge files the Workspace never looked up, and 10 that merge a file it
//! looked up and closed (cached names only: the release path). Each publishes,
//! and a merged file shows its published size. How long they take is not
//! tested.
use crate::{commit_ok, live_conflict, outcome, rig, rig::root, timed_commit};
use std::{
    fs::{self, OpenOptions},
    io::Write,
};

#[test]
fn small_commits_publish_and_a_merged_file_shows_its_published_size() {
    let rig = rig::Rig::new("wb2-small");
    let wb = rig.mount_writeback(1);
    let other = rig.mount(2);
    for n in 0..20 {
        fs::write(root(&wb).join(format!("plain-{n:02}")), b"small").unwrap();
        commit_ok(&rig, wb.token, "plain");
    }
    for n in 0..20 {
        fs::write(root(&other).join(format!("other-{n:02}")), b"from other").unwrap();
        commit_ok(&rig, other.token, "other");
        fs::write(root(&wb).join(format!("merge-{n:02}")), b"small").unwrap();
        commit_ok(&rig, wb.token, "merge");
    }
    // Cached names only: wb looks up and reads `shared`, closes it; other
    // appends and publishes; wb merges.
    fs::write(root(&other).join("shared"), b"s\n").unwrap();
    commit_ok(&rig, other.token, "shared");
    commit_ok(&rig, wb.token, "pick up shared");
    for n in 0..10 {
        let seen = fs::read(root(&wb).join("shared")).unwrap();
        let mut file = OpenOptions::new()
            .append(true)
            .open(root(&other).join("shared"))
            .unwrap();
        file.write_all(b"x\n").unwrap();
        drop(file);
        commit_ok(&rig, other.token, "append shared");
        fs::write(root(&wb).join(format!("cached-{n:02}")), b"c").unwrap();
        let (done, _) = timed_commit(&rig, wb.token, "cached merge");
        if live_conflict(&done).is_none() {
            assert!(done.is_ok(), "{}", outcome(&done));
            let size = fs::metadata(root(&wb).join("shared")).unwrap().len();
            let published = fs::metadata(root(&other).join("shared")).unwrap().len();
            assert!(seen.len() < published as usize);
            assert_eq!(
                size, published,
                "cached merge {n}: stale size of shared in view"
            );
        }
    }
    rig.harness.unmount(&wb);
    rig.harness.unmount(&other);
    rig.finish();
}
