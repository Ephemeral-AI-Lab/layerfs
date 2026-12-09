//! A Commit's optional caller (#1104): stored with the Commit and read back
//! by every read that returns its record (by identity, the read context of a
//! Branch and of the node, the first-parent window and the history listing),
//! part of its identity only when present, and refused when empty, longer
//! than 255 bytes or holding a control character. Each case runs on SQLite,
//! and on PostgreSQL when `LAYERFS_TEST_POSTGRES_URL` names a server (else
//! that half is NOT_RUN).
use crate::support;

use layerfs_history::error::HistoryError;
use layerfs_history::records::{
    CommitMeta, CommitOutcome, CommitRecord, CommitRequest, CommitVia, ForkRequest, ForkSource,
    StackInitialization, MAXIMUM_CALLER_BYTES,
};
use layerfs_history::{
    BranchId, CommitHistoryRequest, CommitId, ContextTarget, HistoryCatalog, HistoryCatalogConfig,
    NodeId, NodeRecord,
};
use support::{branch_id, name, root, stack, Temp};

/// Runs `case` on a fresh SQLite Store, then on a fresh PostgreSQL schema
/// when a server is named.
fn on_both(tag: &str, case: impl Fn(&dyn HistoryCatalog)) {
    let temp = Temp::new(tag);
    let sqlite = support::sqlite::create(
        &temp.join("store.sqlite"),
        &HistoryCatalogConfig {
            cursor_key: [63; 32],
            binding_key: b"commit-caller".to_vec(),
            incarnation: 1,
        },
    )
    .expect("catalog");
    case(&sqlite);
    if let Some(url) = support::pg::url() {
        let schema = support::pg::Schema::new(url, &tag.replace('-', "_"));
        let handles = schema.create(b"commit-caller", [63; 32]);
        case(&handles.history);
    }
}

/// Project `proj` with one Branch `work` at its genesis Layer.
fn project(history: &dyn HistoryCatalog) -> BranchId {
    let record = history
        .initialize_layerstack(&StackInitialization {
            logical: 1,
            stack: stack(1),
            name: name("proj"),
            scope: root(200),
            profile: root(201),
            genesis_root: root(1),
        })
        .unwrap();
    let branch = branch_id(1);
    history
        .fork(&ForkRequest {
            stack: stack(1),
            branch,
            name: name("work"),
            source: ForkSource::Layer(record.head_layer),
        })
        .unwrap();
    branch
}

/// A Commit of root `tag` by `caller`, made over the Branch as it is now.
fn over_now(
    history: &dyn HistoryCatalog,
    branch: BranchId,
    tag: u8,
    caller: Option<&str>,
) -> CommitRequest {
    let record = history.branch(branch).unwrap().unwrap();
    let expected_root = match record.head_commit {
        Some(head) => history.commit(head).unwrap().unwrap().root,
        None => history.layer(record.base_layer).unwrap().unwrap().root,
    };
    CommitRequest {
        branch,
        expected_head: record.head_commit,
        expected_base: record.base_layer,
        expected_root,
        candidate_root: root(tag),
        profile: root(201),
        scope: root(200),
        second_parent: None,
        meta: CommitMeta {
            caller: caller.map(str::to_owned),
            ..CommitMeta::new(CommitVia::Files)
        },
        force: false,
        required_head: None,
    }
}

fn committed(outcome: CommitOutcome) -> CommitRecord {
    match outcome {
        CommitOutcome::Committed { record, .. } => *record,
        other => panic!("not committed: {other:?}"),
    }
}

fn commit(
    history: &dyn HistoryCatalog,
    branch: BranchId,
    tag: u8,
    caller: Option<&str>,
) -> CommitRecord {
    committed(
        history
            .commit_branch(&over_now(history, branch, tag, caller))
            .unwrap(),
    )
}

/// The record of a Commit as a read context returns it.
fn context_commit(history: &dyn HistoryCatalog, target: ContextTarget) -> CommitRecord {
    match history.read_context(&name("proj"), &target).unwrap().node {
        Some(NodeRecord::Commit(record)) => *record,
        other => panic!("{target:?}: {other:?}"),
    }
}

#[test]
fn a_caller_round_trips_through_every_commit_read() {
    on_both("caller-reads", caller_reads);
}
fn caller_reads(history: &dyn HistoryCatalog) {
    let branch = project(history);
    let plain = commit(history, branch, 10, None);
    let caller_named = commit(history, branch, 11, Some("agent-a"));
    assert_eq!(plain.meta.caller, None);
    assert_eq!(caller_named.meta.caller.as_deref(), Some("agent-a"));
    // By identity.
    for record in [&plain, &caller_named] {
        assert_eq!(history.commit(record.id).unwrap().as_ref(), Some(record));
    }
    // The Branch snapshot and the read context of the Branch and the node.
    let snapshot = history.branch_snapshot(branch).unwrap().unwrap();
    assert_eq!(snapshot.branch.head_commit, Some(caller_named.id));
    assert_eq!(snapshot.head_root, Some(caller_named.root));
    assert_eq!(
        context_commit(history, ContextTarget::Branch(name("work"))),
        caller_named
    );
    for record in [&plain, &caller_named] {
        assert_eq!(
            &context_commit(history, ContextTarget::Node(NodeId::Commit(record.id))),
            record
        );
    }
    // The first-parent window and the history listing, newest first.
    let window: Vec<CommitRecord> = history
        .first_parent_window(caller_named.id, 8)
        .unwrap()
        .into_iter()
        .map(|row| row.unwrap().record)
        .collect();
    assert_eq!(window, vec![caller_named.clone(), plain.clone()]);
    let listed = history
        .commit_history(&CommitHistoryRequest {
            branch,
            start: None,
            cursor: None,
            limit: 16,
        })
        .unwrap()
        .records;
    assert_eq!(listed, vec![caller_named, plain]);
}

/// The caller is part of the identity only when present: a Commit without
/// one keeps the identity it had before callers existed.
#[test]
fn the_caller_is_part_of_the_identity_only_when_present() {
    on_both("caller-identity", caller_identity);
}
fn caller_identity(history: &dyn HistoryCatalog) {
    let branch = project(history);
    let derive = |record: &CommitRecord, caller: Option<&str>| {
        CommitId::derive(
            record.root,
            record.parent,
            record.base_layer,
            record.second_parent,
            &CommitMeta {
                caller: caller.map(str::to_owned),
                ..record.meta.clone()
            },
        )
    };
    let plain = commit(history, branch, 20, None);
    assert_eq!(derive(&plain, None), plain.id);
    let caller_named = commit(history, branch, 21, Some("agent-b"));
    assert_eq!(derive(&caller_named, Some("agent-b")), caller_named.id);
    let without = derive(&caller_named, None);
    let other = derive(&caller_named, Some("agent-c"));
    assert!(without != caller_named.id && other != caller_named.id && other != without);
}

/// An empty caller, one longer than 255 bytes or one with a control
/// character is refused and publishes nothing; 255 bytes is accepted.
#[test]
fn an_invalid_caller_is_refused() {
    on_both("caller-invalid", caller_invalid);
}
fn caller_invalid(history: &dyn HistoryCatalog) {
    let branch = project(history);
    let long = "a".repeat(MAXIMUM_CALLER_BYTES + 1);
    for caller in ["", long.as_str(), "agent\na", "agent\ta", "agent\u{7f}"] {
        let refused = history.commit_branch(&over_now(history, branch, 30, Some(caller)));
        assert!(
            matches!(refused, Err(HistoryError::InvalidInput("Commit caller"))),
            "{caller:?}: {refused:?}"
        );
        let now = history.branch(branch).unwrap().unwrap();
        assert_eq!(now.head_commit, None, "{caller:?}: nothing published");
    }
    // Multi-byte characters count by bytes: 85 three-byte characters fit.
    for (tag, caller) in [
        (31, "a".repeat(MAXIMUM_CALLER_BYTES)),
        (32, "\u{4e16}".repeat(85)),
    ] {
        let record = commit(history, branch, tag, Some(&caller));
        assert_eq!(record.meta.caller.as_deref(), Some(caller.as_str()));
        assert_eq!(history.commit(record.id).unwrap(), Some(record));
    }
}
