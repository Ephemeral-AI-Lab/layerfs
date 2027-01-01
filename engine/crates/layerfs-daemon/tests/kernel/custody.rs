//! Real kernel mounts: FORGET delivered on a live connection with its exact
//! lookup decrement.
#![cfg(target_os = "linux")]
use crate::fixture;
use crate::mounted;
use crate::reclaim::Reclaim;
use layerfs_history::BranchId;
use layerfs_protocol::daemon::{Reply, WorkspaceToken};
use mounted::{mount_entry, until, Harness};
use std::{collections::BTreeMap, fs, os::unix::fs::MetadataExt, path::Path};

fn harness(label: &str) -> (fixture::Fixture, Harness) {
    let f = fixture::Fixture::labeled(fixture::Shape::Mixed, label);
    let branch = BranchId::from_slice(&f.manifest.branch).unwrap();
    let h = Harness::new(f.opened.store.clone(), &f.directory, branch);
    (f, h)
}
/// The kernel and descriptor ownership the engine keeps in memory: kernel
/// lookup entries, file custody, retained directory parents and open handles.
fn details(h: &Harness, through: WorkspaceToken) -> u64 {
    let open = h.engine_resources(through).open;
    open.kernel_entries + open.file_custody + open.directory_parents + open.file_handles
}
/// Every non-root path once by ordinary `lstat`: one positive LOOKUP each.
/// The names of each inode, and how many of the inodes are directories.
fn walk(f: &fixture::Fixture, root: &Path) -> (BTreeMap<u64, u64>, u64) {
    let mut references = BTreeMap::new();
    let mut directories = 0;
    for (path, _) in &f.metadata {
        if path.is_empty() {
            continue;
        }
        let metadata = fs::symlink_metadata(root.join(path)).unwrap();
        let names = references.entry(metadata.ino()).or_insert(0);
        directories += u64::from(metadata.is_dir() && *names == 0);
        *names += 1;
    }
    (references, directories)
}

#[test]
fn kernel_forget_arrives_on_a_live_connection_with_its_exact_decrement() {
    let reclaim = Reclaim::own();
    let (f, h) = harness("-forget");
    let helper = h.mount(1).token;
    let ready = h.mount(2);
    let token = ready.token;
    let root = Path::new(&ready.directory);
    let work = || h.mount_work(token);
    let quiet = || {
        let work = work();
        work.active == 0
    };
    until("attach quiescent", quiet);
    let baseline = details(&h, token);
    assert_eq!(work().forget_units, 0);

    // 27 names over 26 inodes: the in-root hard link gives one inode two
    // kernel references, which the kernel must return in one FORGET unit.
    let (references, directories) = walk(&f, root);
    let names: u64 = references.values().sum();
    let inodes = references.len() as u64;
    // Each referenced inode has its kernel lookup entry and its file custody
    // in memory, and a directory its retained parent. No stored row stands
    // for a lookup reference.
    let custody = 2 * inodes + directories;
    assert_eq!((names, inodes), (27, 26));
    assert!(references.values().any(|count| *count == 2));
    until("lookups quiescent", quiet);
    let looked = details(&h, token);
    assert_eq!(
        looked - baseline,
        custody,
        "one kernel lookup entry per live kernel inode: {baseline:?} {looked:?} {:?}",
        h.engine_resources(token).open
    );

    // Stimulus, bounded: ask for more than the cgroup can give back so the
    // kernel walks its dentry and inode lists to the end. Each write is one
    // reclaim request to the kernel; no daemon operation is repeated.
    let mut requests = 0;
    until("every lookup owner returned by FORGET", || {
        requests += 1;
        reclaim.request();
        quiet() && details(&h, token) == baseline
    });
    let after = work();
    let returned = details(&h, token);
    println!(
        "KERNEL_FORGET names={names} inodes={inodes} reclaim_requests={requests} forget_units={} work={after:?} baseline={baseline:?} looked={looked:?} returned={returned:?}",
        after.forget_units
    );
    // Exactness: a short decrement leaves its row (the count above would not
    // return), an excess one is an underflow failure retained on the lane.
    assert_eq!(after.forget_units, inodes, "one unit per evicted inode");
    assert_eq!(after.terminal, 0);
    assert_eq!(returned, baseline);
    assert!(h.mounted(token));
    assert!(mount_entry(&ready.directory).is_some());

    // The connection is unchanged: the same names bind the same inodes again,
    // each through a new LOOKUP that reacquires exactly one reference.
    assert_eq!(walk(&f, root), (references, directories));
    until("second lookups quiescent", quiet);
    assert_eq!(
        details(&h, token) - baseline,
        custody,
        "reacquired after FORGET"
    );
    assert_eq!(
        fs::read(root.join(".cache/index-alias")).unwrap(),
        fixture::FILES[1].1
    );
    h.unmount(&ready);
    until("kernel ownership retired", || {
        h.engine(helper).namespaces == 1 && details(&h, helper) <= baseline
    });
    assert!(matches!(
        h.release(helper).unwrap().reply,
        Reply::ForceUnmounted(done) if done.token == helper && done.commit == layerfs_protocol::daemon::CommitKnowledge::Absent
    ));
    h.stop();
    f.cleanup();
}
