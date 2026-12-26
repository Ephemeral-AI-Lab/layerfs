//! The release of many cached-only files: the writeback
//! Workspace has looked up 1,100 files (no descriptor), a merge changes
//! every one of them. The unheld check must release all of them (owner jobs
//! of 512 serials), not only the 16 a refusal names, so one Commit
//! installs; its time is reported. Every file must then show the merged
//! size and bytes in the view.
use crate::{
    bounded_commit, commit_through, conflict_of, live_conflict, outcome, put, rig, rig::root, rw,
};
use std::{fs, path::Path, time::Instant};

/// Three owner jobs of at most 512 serials.
const FILES: usize = 1100;

fn wide(source: &Path) {
    fs::create_dir(source.join("many")).unwrap();
    for n in 0..FILES {
        fs::write(source.join(format!("many/f{n:04}")), b"v0\n").unwrap();
    }
}
fn merged(n: usize) -> Vec<u8> {
    format!("v1-{n:04}-merged\n").into_bytes()
}

#[test]
fn release_many_cached_only_files_one_commit() {
    let rig = rig::Rig::built("wb3-release-many", wide);
    let a = rig.mount_writeback(1);
    let b = rig.mount(2);
    let ma = root(&a).to_path_buf();
    // A looks every file up by name (LOOKUP, no open) and keeps one change.
    for n in 0..FILES {
        assert_eq!(
            fs::metadata(ma.join(format!("many/f{n:04}")))
                .unwrap()
                .len(),
            3
        );
    }
    put(&rw(&ma.join("mine")), 0, b"mine");
    // B changes all of them and publishes.
    for n in 0..FILES {
        fs::write(root(&b).join(format!("many/f{n:04}")), merged(n)).unwrap();
    }
    let pushed = bounded_commit(&rig, b.token, "release: B");
    assert!(pushed.is_ok(), "{}", outcome(&pushed));
    let started = Instant::now();
    let first = bounded_commit(&rig, a.token, "release: A merge");
    let took = started.elapsed();
    println!(
        "WB3 release: first Commit {} in {:?} (live_conflict {:?})",
        crate::refusal_text(&first),
        took,
        live_conflict(&first)
    );
    let mut problems = Vec::new();
    if first.is_err() || conflict_of(&first).is_some() {
        problems.push(format!(
            "one Commit did not install: {}",
            crate::refusal_text(&first)
        ));
        let (again, answers) = commit_through(&rig, a.token, 3, "release: again");
        println!("WB3 release: later answers {answers:?}");
        if again.is_err() {
            problems.push(format!("later Commits: {answers:?}"));
        }
    }
    let mut stale = Vec::new();
    for n in 0..FILES {
        let path = ma.join(format!("many/f{n:04}"));
        let size = fs::metadata(&path).unwrap().len();
        let bytes = fs::read(&path).unwrap();
        if size != merged(n).len() as u64 || bytes != merged(n) {
            stale.push(format!(
                "f{n:04}: size {size} bytes {:?}",
                String::from_utf8_lossy(&bytes)
            ));
        }
    }
    println!(
        "WB3 release: {} stale view(s) of {FILES}; first {:?}",
        stale.len(),
        stale.first()
    );
    if !stale.is_empty() {
        problems.push(format!(
            "{} stale views, e.g. {:?}",
            stale.len(),
            &stale[..stale.len().min(3)]
        ));
    }
    rig.harness.unmount(&a);
    rig.harness.unmount(&b);
    assert!(problems.is_empty(), "release of {FILES}: {problems:#?}");
    rig.finish();
}
