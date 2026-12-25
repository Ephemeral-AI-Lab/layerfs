//! layerfs-project#407: `first_parent_within` answers what its default loop
//! reads, on a history with a fork from the middle of a run, a fork from that
//! fork and a merge: a Commit is within `steps` of a head exactly when it is
//! fewer than `steps` first-parent nodes below it, and a second parent or a
//! Commit of a Branch that forked away never is. The PostgreSQL half reports
//! NOT_RUN without `LAYERFS_TEST_POSTGRES_URL`.
#![cfg(any(target_os = "macos", target_os = "linux"))]

use crate::support;

use layerfs_content::ObjectId;
use layerfs_history::catalog::first_parent_within_serial;
use layerfs_history::records::{CommitOutcome, ForkRequest, ForkSource};
use layerfs_history::{BranchId, CommitId, HistoryCatalog, HistoryCatalogConfig, NodeId};

const BINDING: &[u8] = b"first-parent-within";
const CURSOR: [u8; 32] = [54; 32];

/// The step counts every pair is asked at.
const STEPS: [usize; 7] = [0, 1, 5, 7, 8, 12, 50];

fn branch(n: u16) -> BranchId {
    let mut body = [0x40; 16];
    body[..2].copy_from_slice(&n.to_be_bytes());
    BranchId::from_authority(body)
}

fn commits(history: &dyn HistoryCatalog, on: BranchId, tag: &[u8], count: u64) -> Vec<CommitId> {
    (1..=count)
        .map(|n| {
            let root = ObjectId::for_bytes(&[tag, &n.to_be_bytes()].concat());
            let request = support::pg::commit_request(history, on, root);
            match history.commit_branch(&request).unwrap() {
                CommitOutcome::Committed { record, .. } => record.id,
                other => panic!("commit: {other:?}"),
            }
        })
        .collect()
}

/// A run of 12 Commits; a Branch forked from its 5th with 6 of its own; a
/// Branch forked from that Branch's 3rd with 3 of its own; then a merge on
/// the first run whose second parent is the 6th Commit of the second.
struct History {
    first: Vec<CommitId>,
    second: Vec<CommitId>,
    third: Vec<CommitId>,
    merged: CommitId,
}

fn history_of(history: &dyn HistoryCatalog) -> History {
    let (stack, work, _) = support::pg::project(history, 1);
    let first = commits(history, work, b"one/", 12);
    let mut names = 0;
    let mut fork = |from: BranchId, commit: CommitId| {
        names += 1;
        let new = branch(names);
        history
            .fork(&ForkRequest {
                stack,
                branch: new,
                name: support::name(&format!("b{names}")),
                source: ForkSource::Commit {
                    branch: from,
                    commit,
                },
            })
            .unwrap();
        new
    };
    let second_branch = fork(work, first[4]);
    let second = commits(history, second_branch, b"two/", 6);
    let third_branch = fork(second_branch, second[2]);
    let third = commits(history, third_branch, b"three/", 3);
    let root = ObjectId::for_bytes(b"merge/");
    let mut request = support::pg::commit_request(history, work, root);
    request.second_parent = Some(NodeId::Commit(second[5]));
    let CommitOutcome::Committed { record, .. } = history.commit_branch(&request).unwrap() else {
        panic!("merge Commit");
    };
    History {
        first,
        second,
        third,
        merged: record.id,
    }
}

fn check(history: &dyn HistoryCatalog, made: &History) {
    let History {
        first,
        second,
        third,
        merged,
    } = made;
    let (a12, a5, a4, a1) = (first[11], first[4], first[3], first[0]);
    let (m6, m1) = (second[5], second[0]);
    let t3 = third[2];
    // (head, Commit, first-parent nodes between them)
    for (head, commit, distance) in [
        (a12, a12, 0),
        (a12, a5, 7),
        (a12, a1, 11),
        (m6, a5, 6),
        (m6, m1, 5),
        (m6, a4, 7),
        (m6, a1, 10),
        (t3, third[0], 2),
        (t3, second[2], 3),
        (t3, a5, 6),
        (t3, a1, 10),
        (*merged, a12, 1),
        (*merged, a5, 8),
    ] {
        for steps in [distance, distance + 1] {
            assert_eq!(
                history.first_parent_within(head, commit, steps).unwrap(),
                steps > distance,
                "{head} -> {commit} in {steps}"
            );
        }
    }
    // a second parent and a Commit of a Branch that forked away are off the
    // chain, and so is a Commit above the head
    for (head, commit) in [
        (*merged, m6),
        (a12, m1),
        (m6, a12),
        (a5, a12),
        (t3, a12),
        (t3, m6),
    ] {
        assert!(!history.first_parent_within(head, commit, 50).unwrap());
    }
    // every pair answers as the default loop reads it
    let mut all = vec![*merged];
    all.extend(first.iter().chain(second).chain(third).copied());
    for head in &all {
        for commit in &all {
            for steps in STEPS {
                assert_eq!(
                    history.first_parent_within(*head, *commit, steps).unwrap(),
                    first_parent_within_serial(history, *head, *commit, steps).unwrap(),
                    "{head} -> {commit} in {steps}"
                );
            }
        }
    }
    // a Commit without a row is missing, as the default reports it
    let mut absent = [0x5a; 33];
    absent[0] = 0x12;
    let absent = CommitId::from_bytes(absent).expect("a Commit id");
    for error in [
        history.first_parent_within(a12, absent, 8).unwrap_err(),
        first_parent_within_serial(history, a12, absent, 8).unwrap_err(),
    ] {
        assert!(matches!(
            error.cause(),
            layerfs_history::HistoryError::Missing(_)
        ));
    }
}

#[test]
fn sqlite_within_equals_the_default() {
    let temp = support::Temp::new("fpwithin");
    let history = support::sqlite::create(
        &temp.join("store.sqlite"),
        &HistoryCatalogConfig {
            cursor_key: CURSOR,
            binding_key: BINDING.to_vec(),
            incarnation: 3,
        },
    )
    .expect("catalog");
    check(&history, &history_of(&history));
}

#[test]
fn postgresql_within_equals_the_default() {
    let Some(url) = support::pg::url() else {
        return;
    };
    let schema = support::pg::Schema::new(url, "fpwithin");
    let handles = schema.create(BINDING, CURSOR);
    check(&handles.history, &history_of(&handles.history));
}
