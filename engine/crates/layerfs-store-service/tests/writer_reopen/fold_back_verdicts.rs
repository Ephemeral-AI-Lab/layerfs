//! A late kernel reference refuses installation after a confirmed
//! publication. The same call must preserve the previous marker verdicts
//! and the second merge base without another history lookup.
use crate::adversary;
use adversary::{apply, verdict, write, Op, Service, TestStore, Verdict};
use layerfs_content::filesystem::PathName;
use layerfs_history::BranchId;
use layerfs_overlay::KernelMount;
use layerfs_store_service::store::{
    BoundWorkspace, CommitError, CommitFailure, CommitOptions, CommitSuccess,
};
use layerfs_store_service::telemetry::{mark_phases, Recording};
use layerfs_telemetry::timer::TimingNode;
use layerfs_vfs::{KernelReadDecision, KernelReadOperation, VisitFacts};
use std::{cell::Cell, rc::Rc, sync::Arc};

const SEED: &[(&str, &[u8])] = &[("/t.txt", b"original\n")];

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
    let recording = Recording::start();
    let result = workspace.commit_captured(&CommitOptions {
        caller: None,
        force: false,
        message: Some("fold-back verdicts".into()),
        expected: None,
        writeback: true,
    });
    let reports = recording.finish();
    let roots: Vec<_> = reports.iter().filter_map(|report| report.root()).collect();
    let checks = roots.iter().map(|root| count(root, "markers")).sum();
    let reads = roots.iter().map(|root| count(root, "markers.read")).sum();
    (result, checks, reads)
}

/// The file at `/name` as the kernel looks it up: one reference on `mount`.
fn look_up(workspace: &BoundWorkspace, mount: KernelMount, name: &str) -> u64 {
    let operation = workspace.operation().unwrap();
    let root = mount.root_serial();
    let mut facts = Arc::new(VisitFacts::default());
    loop {
        let visit = operation
            .workspace()
            .kernel_read_visit(
                operation.resident(),
                mount,
                root,
                None,
                KernelReadOperation::Lookup {
                    parent: root,
                    name: PathName::new(name).unwrap(),
                },
                facts.clone(),
            )
            .unwrap();
        let seen = operation
            .overlay()
            .kernel_observe_visit(operation.workspace().route(), Box::new(visit))
            .unwrap();
        match &seen.decision {
            Some(KernelReadDecision::Value(found)) => return found.inode.serial,
            Some(KernelReadDecision::Needs(needs)) => Arc::make_mut(&mut facts)
                .supply(&operation.workspace().base().unwrap(), needs, None)
                .unwrap(),
            other => panic!("lookup of {name}: {other:?}"),
        }
    }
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
    fold_back(TestStore::sqlite("foldverdicts", SEED), false, false);
}

/// The files the merge marked are carried too: one that gets its block back
/// after the fold-back and is renamed is still refused, at its new path.
#[test]
fn a_writeback_fold_back_carries_the_marked_files() {
    fold_back(TestStore::sqlite("foldmarked", SEED), true, false);
}

#[test]
fn a_later_delete_of_a_published_file_is_not_resurrected() {
    fold_back(TestStore::sqlite("folddelete", SEED), false, true);
}

#[test]
fn postgres_writeback_keeps_marker_verdicts_and_later_deletes() {
    for (label, renamed, delete) in [
        ("foldverdicts", false, false),
        ("foldmarked", true, false),
        ("folddelete", false, true),
    ] {
        let Some(store) = TestStore::postgres(label, SEED) else {
            return;
        };
        fold_back(store, renamed, delete);
    }
}

fn fold_back(store: TestStore, renamed: bool, delete: bool) {
    let service = store.open();
    let (workspace, branch) = ready(&store, &service, "armed");
    let workspace = Rc::new(workspace);
    let operation = workspace.operation().unwrap();
    let route = workspace.route();
    let mount = operation
        .overlay()
        .kernel_mount_named(route, 1, true)
        .unwrap();
    let late = workspace.clone();
    let serial = Rc::new(Cell::new(None));
    let seen = serial.clone();
    mark_phases(Some(Box::new(move |name, end| {
        if name == "install" && !end {
            seen.set(Some(look_up(&late, mount, "t.txt")));
        }
    })));
    let (first, checks, reads) = commit(&workspace);
    mark_phases(None);
    let failed = first.unwrap_err();
    assert!(matches!(failed.error, CommitError::LiveConflict { .. }));
    assert!(failed.published.is_some() && failed.locally_settled);
    assert!(workspace.broken().is_none());
    assert_eq!((checks, reads), (1, 1));
    operation
        .overlay()
        .kernel_forget_owner(route, mount, serial.get().unwrap(), 1, None)
        .unwrap();
    operation.overlay().kernel_revoke(route, mount).unwrap();
    drop(operation);
    let workspace = Rc::try_unwrap(workspace).ok().unwrap();
    write(&workspace, "/t.txt", b"their t\n");
    assert_eq!(
        workspace.pending_conflicts().unwrap(),
        Some(vec!["/a.txt".to_owned()]),
        "the fold-back keeps the conflicted path"
    );
    if delete {
        // The captured candidate includes the resolved file. A sibling
        // removes it while this mount writes unrelated bytes after capture.
        let other = service.bind(branch);
        apply(&other, &Op::Unlink("/a.txt".into())).unwrap();
        assert!(matches!(verdict(&commit(&other).0), Verdict::Committed(_)));
        service.unmount(other);
        write(&workspace, "/later", b"later");
        assert!(matches!(
            verdict(&commit(&workspace).0),
            Verdict::Committed(_)
        ));
        let tree = store.tree(branch);
        assert!(!tree.contains_key("/a.txt"));
        assert_eq!(tree["/later"], adversary::Node::File(b"later".to_vec()));
        assert_eq!(tree["/t.txt"], adversary::Node::File(b"their t\n".to_vec()));
        service.unmount(workspace);
        service.stop();
        return;
    }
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
    if store.postgres.is_some() {
        assert!(store.no_open_transaction());
    }
}
