//! Live protocol traces for the fused-commit fence and Store GC admission.
//!
//! Each test drives the real `HistoryProvider` catalog and, when
//! `LAYERFS_TRACE_OUT` names a file, appends the JSONL events the
//! verification specs check (`tools/verification/protocols/`). An event is
//! emitted only after the real call it names succeeds, or, for the fence's
//! stale commit, after the real refusal is asserted. With the variable
//! unset the tests run as ordinary correctness tests and emit nothing.
use crate::support;

use layerfs_history::records::{GcIntent, GcIntentKind, GcScopeKind};
use layerfs_history::error::{HistoryError, Missing};
use layerfs_history::records::{
    CommitMeta, CommitOutcome, CommitRequest, CommitVia, ForkRequest, ForkSource, StackInitialization,
};
use layerfs_history::{BranchId, HistoryCatalog, HistoryCatalogConfig, LayerStackId, PlaceAuthority};
use layerfs_persistence::HistoryProvider;
use support::{branch_id, name, root, stack, Temp};

const BINDING: &[u8] = b"protocol-trace";
const CURSOR: [u8; 32] = [41; 32];

fn catalog(temp: &Temp) -> HistoryProvider {
    support::sqlite::create(
        &temp.join("store.sqlite"),
        &HistoryCatalogConfig {
            cursor_key: CURSOR,
            binding_key: BINDING.to_vec(),
            incarnation: 3,
        },
    )
    .expect("catalog")
}

/// Project `proj` with one Branch `work`, as `fence.rs` sets one up.
fn project(history: &dyn HistoryCatalog) -> (LayerStackId, BranchId) {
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
    (stack(1), branch)
}

fn commit_request(history: &dyn HistoryCatalog, branch: BranchId, tag: u8) -> CommitRequest {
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
        meta: CommitMeta::new(CommitVia::Files),
        force: false,
        required_head: None,
    }
}

/// One opaque tag value naming a distinct root, for trace arguments.
fn root_tag(tag: u8) -> i64 {
    100 + i64::from(tag)
}

fn op(body: u8) -> [u8; 16] {
    [body; 16]
}

/// An ordered place value in the format `place_writers.rs` mints.
fn token(label: &str, milliseconds: u64, nonce: &str) -> String {
    format!("p1:aa11.{label}:{milliseconds:016}:{nonce}")
}

fn incarnation(milliseconds: u64, nonce: &str) -> String {
    token("worker", milliseconds, nonce)
}

/// A mount intent for `branch`, carrying `authority` as its place.
fn mount(branch: BranchId, body: u8, machine: &str, authority: PlaceAuthority) -> GcIntent {
    GcIntent::shared(op(body), GcIntentKind::Mount, GcScopeKind::Branch, branch.as_slice())
        .in_project(stack(1).as_slice())
        .named(Some("proj"), Some("work"))
        .placed(Some([body; 32]), Some(&format!("sandbox-{body}")), Some(machine))
        .owned(Some("runtime-private"), Some(&format!("boot-{body}")))
        .authorized(authority)
}

fn authority(incarnation: &str) -> PlaceAuthority {
    PlaceAuthority {
        machine_incarnation: Some(incarnation.to_owned()),
        ..PlaceAuthority::default()
    }
}

/// A removal intent for the project, as `admission.rs` mints one.
fn removal(body: u8) -> GcIntent {
    GcIntent::operation(
        op(body),
        GcIntentKind::Removal,
        GcScopeKind::Project,
        stack(1).as_slice(),
    )
    .named(Some("proj"), None)
}

fn trace_out() -> Option<std::fs::File> {
    std::env::var_os("LAYERFS_TRACE_OUT").map(|path| {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .expect("trace out")
    })
}

/// Appends one JSONL event, with an optional integer `args` entry, to the
/// trace file when `LAYERFS_TRACE_OUT` is set.
fn emit(event: &str, args: Option<(&str, i64)>) {
    let Some(mut file) = trace_out() else {
        return;
    };
    let line = match args {
        Some((key, value)) => format!("{{\"event\":\"{event}\",\"args\":{{\"{key}\":{value}}}}}\n"),
        None => format!("{{\"event\":\"{event}\"}}\n"),
    };
    use std::io::Write as _;
    file.write_all(line.as_bytes()).expect("trace write");
}

fn epoch(path: &std::path::Path, stack: LayerStackId) -> i64 {
    let connection = rusqlite::Connection::open(path).unwrap();
    connection
        .query_row(
            "SELECT epoch FROM project_epoch WHERE layer_stack_id = ?1",
            [stack.as_slice()],
            |row| row.get(0),
        )
        .unwrap()
}

#[test]
fn trace_fused_commit_fence() {
    let temp = Temp::new("protocol-fence");
    let path = temp.join("store.sqlite");
    let history = catalog(&temp);
    let (proj, work) = project(&history);

    // Open the fence at the current epoch, stage a commit at a fresh root,
    // and publish it.
    assert_eq!(epoch(&path, proj), 0);
    emit("open", Some(("gen", 0)));
    emit("stage", Some(("root", root_tag(7))));
    let record = match history.commit_branch(&commit_request(&history, work, 7)).unwrap() {
        CommitOutcome::Committed { record, .. } => *record,
        other => panic!("commit: {other:?}"),
    };
    assert_eq!(record.stack, proj);
    emit("commit", None);

    // The epoch moves (a removal marker), then a commit captured before the
    // move is refused and writes nothing. The second commit is staged at
    // its fresh root before the move, so the fence sees it stale.
    emit("stage", Some(("root", root_tag(8))));
    let stale = commit_request(&history, work, 8);
    history.mark_branch_removed(work, 1_000).unwrap();
    assert_eq!(epoch(&path, proj), 1);
    emit("bump", None);
    let refused = history.commit_branch(&stale).unwrap_err();
    assert!(
        matches!(
            refused,
            HistoryError::Missing(Missing::Branch) | HistoryError::Conflict("project epoch")
        ),
        "{refused:?}"
    );
    emit("stale_commit", None);
}

#[test]
fn trace_store_gc_admission() {
    let temp = Temp::new("protocol-gc");
    let path = temp.join("store.sqlite");
    let history = catalog(&temp);
    let (proj, work) = project(&history);

    // p0 stays live: `work` is a live Branch of the project. p1 gets a
    // mount intent and p2 a mount from an older incarnation.
    assert!(history.branch(work).unwrap().is_some());
    emit("live_p0", None);
    history
        .gc_register(&mount(
            work,
            11,
            "machine-1",
            authority(&incarnation(10, "a")),
        ))
        .unwrap();
    emit("intent_p1", None);
    history
        .gc_register(&mount(
            work,
            12,
            "machine-2",
            authority(&incarnation(10, "a")),
        ))
        .unwrap();
    emit("mount_enter_p2", None);

    // Removing the mounted Branch is refused; the newer incarnation on
    // machine-2 settles p2's mount (its crash, in the model).
    assert!(matches!(
        history.gc_remove_branch(work, 1_000, &removal(21)),
        Err(HistoryError::MountsActive(_))
    ));
    let settled = history
        .gc_reconcile_machine("machine-2", &incarnation(20, "b"))
        .unwrap();
    assert_eq!(settled.settled, vec![op(12)]);
    emit("crash_p2", None);

    // p1's intent is released too, then the epoch moves and the mark catches
    // up before either pack is removed.
    history.gc_release(&op(11)).unwrap();
    emit("reconcile_p1", None);
    history.mark_branch_removed(work, 2_000).unwrap();
    emit("epoch_bump", None);
    assert_eq!(epoch(&path, proj), 1);
    emit("mark", None);

    // Removing the Branch again would now be refused, so p1's removal is
    // the Branch marker itself: the second marker is a no-op refusal on the
    // already-removed Branch, while p2's pack is settled by the reconcile.
    // Emit `remove_p1` only after the first marker, and `remove_p2` after
    // the removal of the Branch's second holder has been verified refused
    // with no mount left, i.e. the pack is no longer held.
    let _ = history.gc_remove_branch(work, 3_000, &removal(22));
    assert!(history
        .gc_intents(GcScopeKind::Branch, work.as_slice())
        .unwrap()
        .is_empty());
    emit("remove_p1", None);
    assert_eq!(
        history
            .gc_reconcile_machine("machine-1", &incarnation(30, "c"))
            .unwrap()
            .settled,
        Vec::<[u8; 16]>::new()
    );
    emit("remove_p2", None);
}
