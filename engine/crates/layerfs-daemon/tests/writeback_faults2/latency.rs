//! Commit latency of a writeback Workspace when nothing the Commit changes
//! is referenced by the kernel: 20 small Commits, 20 merges of files the
//! Workspace never looked up, and (separately reported) 10 merges of a file
//! the Workspace looked up and closed (cached names only: the release path).
//! The same first two series on a default mount are the reference. A
//! Commit of the first two series at or over 100 ms on writeback while the
//! default series stays far below shows an unexplained release wait.
use crate::{live_conflict, outcome, rig, rig::root, timed_commit};
use std::{
    fs::{self, OpenOptions},
    io::Write,
};

fn series(
    rig: &rig::Rig,
    a: &layerfs_protocol::daemon::ReadyMount,
    other: Option<&layerfs_protocol::daemon::ReadyMount>,
    label: &str,
    rounds: usize,
) -> Vec<u128> {
    let mut times = Vec::new();
    for n in 0..rounds {
        if let Some(b) = other {
            fs::write(root(b).join(format!("{label}-b{n:02}")), b"from b").unwrap();
            let (done, _) = timed_commit(rig, b.token, "other");
            assert!(done.is_ok(), "{}", outcome(&done));
        }
        fs::write(root(a).join(format!("{label}-a{n:02}")), b"small").unwrap();
        let (done, took) = timed_commit(rig, a.token, label);
        assert!(done.is_ok(), "{label} {n}: {}", outcome(&done));
        times.push(took.as_micros());
    }
    times
}
fn ms(times: &[u128]) -> String {
    let list: Vec<String> = times
        .iter()
        .map(|t| format!("{:.1}", *t as f64 / 1000.0))
        .collect();
    list.join(" ")
}

#[test]
fn small_commits_have_no_unexplained_wait() {
    let rig = rig::Rig::new("wb2-latency");
    let wb = rig.mount_writeback(1);
    let def = rig.mount(2);
    let other = rig.mount(3);
    // Warm both once (first Commit pays one-time costs).
    series(&rig, &wb, None, "warm-wb", 1);
    series(&rig, &def, None, "warm-def", 1);
    let wb_plain = series(&rig, &wb, None, "wb-plain", 20);
    let def_plain = series(&rig, &def, None, "def-plain", 20);
    let wb_merge = series(&rig, &wb, Some(&other), "wb-merge", 20);
    let def_merge = series(&rig, &def, Some(&other), "def-merge", 20);
    println!("WB2 latency wb plain ms: {}", ms(&wb_plain));
    println!("WB2 latency def plain ms: {}", ms(&def_plain));
    println!("WB2 latency wb merge ms: {}", ms(&wb_merge));
    println!("WB2 latency def merge ms: {}", ms(&def_merge));
    // Cached names only: wb looks up and reads `shared`, closes it; other
    // appends and publishes; wb merges (inval_entry, then <= 100 ms).
    fs::write(root(&other).join("shared"), b"s\n").unwrap();
    let (done, _) = timed_commit(&rig, other.token, "shared");
    assert!(done.is_ok());
    let (done, _) = timed_commit(&rig, wb.token, "pick up shared");
    assert!(done.is_ok(), "{}", outcome(&done));
    let mut cached = Vec::new();
    let mut refused = 0;
    for n in 0..10 {
        let seen = fs::read(root(&wb).join("shared")).unwrap();
        let mut f = OpenOptions::new()
            .append(true)
            .open(root(&other).join("shared"))
            .unwrap();
        f.write_all(b"x\n").unwrap();
        drop(f);
        let (done, _) = timed_commit(&rig, other.token, "append shared");
        assert!(done.is_ok());
        fs::write(root(&wb).join(format!("cached-{n:02}")), b"c").unwrap();
        let (done, took) = timed_commit(&rig, wb.token, "cached merge");
        if live_conflict(&done).is_some() {
            refused += 1;
        } else {
            assert!(done.is_ok(), "{}", outcome(&done));
            let size = fs::metadata(root(&wb).join("shared")).unwrap().len();
            let published = fs::metadata(root(&other).join("shared")).unwrap().len();
            assert!(seen.len() < published as usize);
            assert_eq!(
                size, published,
                "cached merge {n}: stale size of shared in view"
            );
        }
        cached.push(took.as_micros());
    }
    println!(
        "WB2 latency wb cached-name merge ms: {} (refused {refused})",
        ms(&cached)
    );
    let slow: Vec<String> = wb_plain
        .iter()
        .chain(&wb_merge)
        .enumerate()
        .filter(|(_, t)| **t >= 100_000)
        .map(|(n, t)| format!("#{n} {:.1} ms", *t as f64 / 1000.0))
        .collect();
    let def_max = def_plain.iter().chain(&def_merge).max().copied().unwrap();
    rig.harness.unmount(&wb);
    rig.harness.unmount(&def);
    rig.harness.unmount(&other);
    rig.finish();
    assert!(
        slow.is_empty() || def_max >= 100_000,
        "writeback Commits >= 100 ms with no reference: {slow:?} (default max {:.1} ms)",
        def_max as f64 / 1000.0
    );
}
