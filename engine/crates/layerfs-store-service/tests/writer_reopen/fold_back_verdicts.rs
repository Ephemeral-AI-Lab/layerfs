//! #278 §1 (spec v2 §8, "fold-back carries"): a pending conflicted merge's
//! marker verdicts survive a writeback fold-back.
//!
//! A writeback Workspace resolves its conflicted file while the head moves
//! again, and commits: the Commit merges, its marker check reads the
//! resolved file and keeps an unmarked verdict for it, and it publishes, but
//! its reply is lost after the server committed. A row then lands over a
//! path the merge changed, so the retained Commit's resolution finds the
//! publication and folds the capture back for an ordinary merged Commit
//! (`resolve.rs`, `merge_from_capture`). The next Commit checks the still
//! pending conflicted path by the verdict the fold-back carried: no file is
//! read. Each marker check is a `markers` timing node of the Commit, with
//! one `markers.read` node per file it read.
//!
//! PostgreSQL only: a lost reply needs a server. Needs
//! `LAYERFS_TEST_POSTGRES_URL`; NOT_RUN without it.
use crate::adversary;
use crate::fault_proxy;

use adversary::{apply, verdict, write, Op, Service, TestStore, Verdict};
use fault_proxy::{Fault, FaultProxy};
use layerfs_history::BranchId;
use layerfs_store_service::store::{
    BoundWorkspace, CommitError, CommitFailure, CommitOptions, CommitSuccess,
};
use layerfs_store_service::telemetry::{mark_phases, Recording};
use layerfs_telemetry::timer::TimingNode;
use std::{cell::Cell, rc::Rc};

const SEED: &[(&str, &[u8])] = &[("/seed", b"seed\n")];

type Committed = Result<CommitSuccess, Box<CommitFailure>>;

fn count(node: &TimingNode, name: &str) -> usize {
    let mut found = usize::from(node.name() == name);
    for child in node.children() {
        found += count(child, name);
    }
    found
}

/// One writeback Commit: its result, the marker checks it ran and the
/// files they read.
fn commit(workspace: &BoundWorkspace) -> (Committed, usize, usize) {
    commit_armed(workspace, None)
}

/// [`commit`], arming `proxy` with `target` as its publication starts: the
/// messages before it (the head and merge reads) vary by a row from one
/// Branch to the next, the publication's do not.
fn commit_armed(
    workspace: &BoundWorkspace,
    arm: Option<(&FaultProxy, Option<(u64, Fault)>)>,
) -> (Committed, usize, usize) {
    let recording = Recording::start();
    let armed = Rc::new(Cell::new(false));
    if let Some((proxy, target)) = arm {
        // SAFETY: the mark runs only inside this Commit, on this thread,
        // and is removed before `proxy` can go.
        let proxy: &'static FaultProxy = unsafe { &*(proxy as *const FaultProxy) };
        let seen = armed.clone();
        mark_phases(Some(Box::new(move |name, end| {
            if matches!(name, "publish" | "publish.fused") && !end && !seen.get() {
                seen.set(true);
                proxy.arm(target);
            }
        })));
    }
    let result = workspace.commit_captured(&CommitOptions {
        caller: None,
        force: false,
        message: Some("fold-back verdicts".into()),
        expected: None,
        writeback: true,
    });
    mark_phases(None);
    assert_eq!(
        armed.get(),
        arm.is_some(),
        "armed as the publication started"
    );
    let reports = recording.finish();
    let roots: Vec<_> = reports.iter().filter_map(|report| report.root()).collect();
    let checks = roots.iter().map(|root| count(root, "markers")).sum();
    let reads = roots.iter().map(|root| count(root, "markers.read")).sum();
    (result, checks, reads)
}

/// Up to the Commit under test, on a new Branch `name`: `/a.txt` conflicted
/// and installed with markers, then resolved, and the head moved again by
/// another Workspace's `/t.txt`, so the next Commit merges.
fn ready(store: &TestStore, service: &Service, name: &str) -> (BoundWorkspace, BranchId) {
    let branch = store.fork(name);
    let ours = service.bind(branch);
    let theirs = service.bind(branch);
    write(&ours, "/a.txt", b"our a\n");
    write(&theirs, "/a.txt", b"their a\n");
    assert!(matches!(verdict(&commit(&theirs).0), Verdict::Committed(_)));
    let (merged, checks, _) = commit(&ours);
    assert_eq!(verdict(&merged), Verdict::Conflicted);
    assert_eq!(checks, 0, "no pending merge before it");
    assert_eq!(
        ours.pending_conflicts().unwrap(),
        Some(vec!["/a.txt".to_owned()])
    );
    write(&ours, "/a.txt", b"resolved a\n");
    write(&theirs, "/t.txt", b"their t\n");
    assert!(matches!(verdict(&commit(&theirs).0), Verdict::Committed(_)));
    service.unmount(theirs);
    (ours, branch)
}

#[test]
fn a_writeback_fold_back_carries_the_pending_verdicts() {
    fold_back("foldverdicts", false);
}

/// The files the merge marked are carried too: one that gets its block back
/// after the fold-back and is renamed is still refused, at its new path.
#[test]
fn a_writeback_fold_back_carries_the_marked_files() {
    fold_back("foldmarked", true);
}

fn fold_back(label: &str, renamed: bool) {
    let Some(store) = TestStore::postgres(label, SEED) else {
        return;
    };
    let (url, _) = store.postgres.clone().unwrap();
    let (proxy, proxied) = FaultProxy::start(&url);
    let selection = store.with_lock_timeout(&store.selection_via(&proxied), 10_000);
    let index = proxy.pids().len();
    let service = Service::open(&store, selection);
    proxy.pids()[index].expect("the writer's backend");

    // Two twins of the Commit under test: the first prepares the path's
    // statements on the writer, the second counts its publication's server
    // messages, so the armed run can drop the writer's reply to its
    // `COMMIT`.
    let mut k = 0_u64;
    for twin in ["twin-a", "twin-b"] {
        let (workspace, _) = ready(&store, &service, twin);
        let counted = twin == "twin-b";
        let (result, checks, reads) = commit_armed(&workspace, counted.then_some((&proxy, None)));
        if counted {
            let window = proxy.disarm();
            // The writer's last `ReadyForQuery`: the one after its `COMMIT`.
            // Messages of other sessions (the install's reads) follow it.
            let at = window
                .log
                .iter()
                .rposition(|&(connection, kind)| connection == index && kind == 'Z')
                .expect("the writer's last reply");
            assert_eq!(window.log[at - 1], (index, 'C'), "its `COMMIT`");
            k = at as u64;
        }
        assert!(matches!(verdict(&result), Verdict::Committed(_)), "{twin}");
        assert_eq!((checks, reads), (1, 1), "{twin}: the resolved file read");
        service.unmount(workspace);
    }

    let (workspace, branch) = ready(&store, &service, "armed");
    let (first, checks, reads) = commit_armed(&workspace, Some((&proxy, Some((k, Fault::Drop)))));
    let window = proxy.disarm();
    let kinds: String = window.log.iter().map(|(_, kind)| *kind).collect();
    assert!(
        window.fired.is_some(),
        "the fault fired: {k} twin messages; armed {} {kinds} {:?}",
        window.seen,
        verdict(&first)
    );
    assert!(
        matches!(verdict(&first), Verdict::Unknown(_)),
        "lost reply: {:?}",
        verdict(&first)
    );
    assert_eq!((checks, reads), (1, 1), "the resolved file read once");
    assert!(workspace.has_retained(), "the unknown Commit is retained");
    // A row over `/t.txt`, which the merge changed, written after the
    // capture: the publication cannot be installed under it. Its bytes are
    // the head's, so the merge after the fold-back is clean.
    write(&workspace, "/t.txt", b"their t\n");
    let resolution = workspace
        .resolve_retained()
        .unwrap_or_else(|unresolved| panic!("{unresolved:?}"))
        .expect("a retained Commit");
    assert!(resolution.outcome.is_none(), "folded back for a merge");
    assert!(!workspace.has_retained());
    assert_eq!(
        workspace.pending_conflicts().unwrap(),
        Some(vec!["/a.txt".to_owned()]),
        "the fold-back keeps the conflicted path"
    );
    if renamed {
        const BLOCK: &[u8] = b"<<<<<<< a\nours\n=======\ntheirs\n>>>>>>> b\n";
        write(&workspace, "/a.txt", BLOCK);
        let rename = Op::Rename("/a.txt".to_owned(), "/b.txt".to_owned());
        apply(&workspace, &rename).unwrap();
        match commit(&workspace).0.map_err(|failure| failure.error) {
            Err(CommitError::Markers(paths)) => assert_eq!(paths, ["/b.txt"]),
            other => panic!("not refused on markers: {other:?}"),
        }
        service.unmount(workspace);
        service.stop();
        return;
    }
    // The next Commit decides `/a.txt` by the carried verdict, reading no
    // file, and merges the row with the head, which already holds both the
    // publication and those bytes: nothing more to publish.
    let (next, checks, reads) = commit(&workspace);
    assert_eq!(verdict(&next), Verdict::UpToDate);
    assert_eq!((checks, reads), (1, 0), "decided by the carried verdict");
    assert_eq!(workspace.pending_conflicts().unwrap(), None);
    let tree = store.tree(branch);
    for (path, bytes) in [("/a.txt", "resolved a\n"), ("/t.txt", "their t\n")] {
        assert_eq!(
            tree.get(path),
            Some(&adversary::Node::File(bytes.as_bytes().to_vec())),
            "{path}"
        );
    }
    service.unmount(workspace);
    service.stop();
    assert!(store.no_open_transaction());
}
