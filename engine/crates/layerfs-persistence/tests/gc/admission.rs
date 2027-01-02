//! #41 T6: admission (`gc_intent`) on SQLite. A mount/Init/merge holds its
//! scopes, a removal sees `MountsActive`/`Busy`/`Unresolved`, the epoch is
//! bumped once by the marker and a missing epoch row is `Conflict`.
use crate::support;

use layerfs_history::error::{HistoryError, Missing};
use layerfs_history::records::{
    GcDeletion, GcIntent, GcIntentKind, GcScopeKind, PathRemovalKind, PathRemovalRequest,
    StackInitialization,
};
use layerfs_history::{
    BranchId, CatalogId, HistoryCatalog, HistoryCatalogConfig, LayerStackId, PlaceAuthority,
    PlaceView,
};
use layerfs_persistence::{
    internals, with_place_view, PersistenceConfig, SqliteHandles, SqlitePersistenceProfile,
};
use support::{branch_id, checked, name, root, stack, Temp};

const BINDING: &[u8] = b"gc-admission";
const CURSOR: [u8; 32] = [47; 32];

fn config(path: &std::path::Path) -> PersistenceConfig {
    PersistenceConfig::sqlite(path).with_sqlite_profile(SqlitePersistenceProfile::Normal)
}

fn catalog(temp: &Temp) -> layerfs_persistence::HistoryProvider {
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

fn writable(path: &std::path::Path) -> layerfs_persistence::HistoryProvider {
    SqliteHandles::open_writable(config(path), BINDING, CURSOR)
        .expect("writable catalog")
        .history
}

/// Project `proj` with one Branch `work`.
fn project(history: &dyn HistoryCatalog) -> (LayerStackId, BranchId) {
    history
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
        .fork(&layerfs_history::records::ForkRequest {
            stack: stack(1),
            branch,
            name: name("work"),
            source: layerfs_history::records::ForkSource::Layer(
                history.layer_stack(stack(1)).unwrap().unwrap().head_layer,
            ),
        })
        .unwrap();
    (stack(1), branch)
}

fn op(body: u8) -> [u8; 16] {
    [body; 16]
}

fn mount(stack: LayerStackId, branch: BranchId, tag: u8) -> GcIntent {
    GcIntent::shared(
        op(tag),
        GcIntentKind::Mount,
        GcScopeKind::Branch,
        branch.as_slice(),
    )
    .in_project(stack.as_slice())
    .named(Some("proj"), Some("work"))
    .placed(
        Some([tag; 32]),
        Some(&format!("sandbox-{tag}")),
        Some(&format!("machine-{tag}")),
    )
    .owned(Some("runtime-a"), Some(&format!("boot-{tag}")))
}

fn init(stack: LayerStackId, tag: u8) -> GcIntent {
    GcIntent::shared(
        op(tag),
        GcIntentKind::Init,
        GcScopeKind::Project,
        stack.as_slice(),
    )
    .named(Some("proj"), None)
    .with_phase(Some("init"))
    .owned(Some("runtime-a"), Some(&format!("boot-{tag}")))
}

fn merge(stack: LayerStackId, branch: &str, tag: u8) -> GcIntent {
    GcIntent::shared(
        op(tag),
        GcIntentKind::Merge,
        GcScopeKind::Project,
        stack.as_slice(),
    )
    .named(Some("proj"), Some(branch))
    .with_phase(Some("merge"))
    .owned(Some("runtime-a"), Some(&format!("boot-{tag}")))
}

fn removal(stack: LayerStackId, body: u8) -> GcIntent {
    GcIntent::operation(
        op(body),
        GcIntentKind::Removal,
        GcScopeKind::Project,
        stack.as_slice(),
    )
    .named(Some("proj"), None)
}

#[test]
fn a_swapped_index_cannot_mark_another_live_stack() {
    let temp = Temp::new("swapped-index");
    let history = catalog(&temp);
    let (id, _) = project(&history);
    let stale = removal(id, 1).named(Some("other"), None);
    assert!(matches!(
        history.gc_delete_stack(id, 1_000, &stale),
        Err(HistoryError::Conflict(_))
    ));
    assert_eq!(history.stack_deleted_ms(id).unwrap(), None);
    assert_eq!(epoch(&temp.join("store.sqlite"), id), 0);
    let unnamed = removal(id, 2).named(None, None);
    assert_eq!(
        history.gc_delete_stack(id, 2_000, &unnamed).unwrap(),
        GcDeletion::Marked { deleted_ms: 2_000 }
    );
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

fn path_request(stack: LayerStackId) -> PathRemovalRequest {
    PathRemovalRequest {
        stack,
        path: b"a.txt".to_vec(),
        removed_ms: 1_000,
    }
}

#[test]
fn a_mount_blocks_all_three_removals_until_released() {
    let temp = Temp::new("admission-mount");
    let path = temp.join("store.sqlite");
    let history = catalog(&temp);
    let (project_id, branch) = project(&history);
    let mount = mount(project_id, branch, 1);
    history.gc_register(&mount).unwrap();

    let refusal = history
        .gc_remove_branch(branch, 1_000, &removal(project_id, 2))
        .unwrap_err();
    let HistoryError::MountsActive(state) = &refusal else {
        panic!("{refusal:?}");
    };
    assert_eq!(state.holders.len(), 1);
    assert_eq!(state.holders[0].kind, GcIntentKind::Mount);
    assert_eq!(state.holders[0].sandbox.as_deref(), Some("sandbox-1"));
    assert_eq!(state.holders[0].machine.as_deref(), Some("machine-1"));
    let expected_workspace = "01".repeat(32);
    assert_eq!(
        state.holders[0].workspace.as_deref(),
        Some(expected_workspace.as_str())
    );
    assert_eq!(state.holders[0].op, hex16(&op(1)));

    assert!(matches!(
        history
            .gc_delete_stack(project_id, 1_000, &removal(project_id, 3))
            .unwrap_err(),
        HistoryError::MountsActive(_)
    ));
    assert!(matches!(
        history
            .gc_remove_path(
                &path_request(project_id),
                &checked(&history, project_id),
                &removal(project_id, 4),
            )
            .unwrap_err(),
        HistoryError::MountsActive(_)
    ));

    history.gc_release(&op(1)).unwrap();
    let outcome = history
        .gc_remove_path(
            &path_request(project_id),
            &checked(&history, project_id),
            &removal(project_id, 4),
        )
        .unwrap();
    assert_eq!(outcome.kind, PathRemovalKind::Removed);
    assert_eq!(epoch(&path, project_id), 1);
    history
        .gc_remove_branch(branch, 2_000, &removal(project_id, 2))
        .unwrap();
    assert_eq!(epoch(&path, project_id), 2);
    assert!(matches!(
        history
            .gc_delete_stack(project_id, 3_000, &removal(project_id, 3))
            .unwrap(),
        GcDeletion::Marked { deleted_ms: 3_000 }
    ));
    assert_eq!(epoch(&path, project_id), 3);
}

#[test]
fn init_and_merge_are_project_holders() {
    let temp = Temp::new("admission-shared");
    let history = catalog(&temp);
    let (project_id, _branch) = project(&history);

    history.gc_register(&init(project_id, 5)).unwrap();
    let refusal = history
        .gc_delete_stack(project_id, 1_000, &removal(project_id, 6))
        .unwrap_err();
    let HistoryError::BusyOp(state) = &refusal else {
        panic!("an Init is a Busy operation, not a mount: {refusal:?}");
    };
    assert_eq!(state.kind, GcIntentKind::Init);
    assert_eq!(state.phase.as_deref(), Some("init"));
    history.gc_release(&op(5)).unwrap();

    history
        .gc_register(&merge(project_id, "merged", 7))
        .unwrap();
    let refusal = history
        .gc_remove_path(
            &path_request(project_id),
            &checked(&history, project_id),
            &removal(project_id, 8),
        )
        .unwrap_err();
    let HistoryError::BusyOp(state) = &refusal else {
        panic!("a merge is a Busy operation, not a mount: {refusal:?}");
    };
    assert_eq!(state.kind, GcIntentKind::Merge);
    assert_eq!(state.phase.as_deref(), Some("merge"));
    history.gc_release(&op(7)).unwrap();

    history
        .gc_remove_path(
            &path_request(project_id),
            &checked(&history, project_id),
            &removal(project_id, 8),
        )
        .unwrap();
}

/// #263: the marker is written only while every head of the project is one
/// the caller checked. A Commit after the check moves a head to a tree the
/// caller never saw: the marker is refused `Conflict` and nothing is
/// written. A Branch forked since at a checked head adds no unchecked tree:
/// the marker is written, whatever order the heads are named in.
#[test]
fn a_path_marker_refuses_a_head_the_caller_did_not_check() {
    let temp = Temp::new("admission-checked-heads");
    let path = temp.join("store.sqlite");
    let history = catalog(&temp);
    let (project_id, branch) = project(&history);
    assert_eq!(epoch(&path, project_id), 0);
    let was = checked(&history, project_id);
    assert_eq!(was.len(), 2, "main's head and `work`'s");

    // `work` commits after the caller's check: a tree the check never saw.
    support::pg::commit(&history, branch, 9);
    let refusal = history
        .gc_remove_path(&path_request(project_id), &was, &removal(project_id, 4))
        .unwrap_err();
    assert!(
        matches!(refusal, HistoryError::Conflict("project heads")),
        "{refusal:?}"
    );
    // Nothing was written: no marker, and the epoch did not move.
    let connection = rusqlite::Connection::open(&path).unwrap();
    let markers: i64 = connection
        .query_row("SELECT COUNT(*) FROM path_removed", [], |row| row.get(0))
        .unwrap();
    drop(connection);
    assert_eq!(markers, 0);
    assert_eq!(epoch(&path, project_id), 0);

    // The caller checks again; a Branch then forked at main's head, a
    // checked head, adds no unchecked tree, and the marker is written.
    let mut current = checked(&history, project_id);
    let head = history.layer_stack(project_id).unwrap().unwrap().head_layer;
    history
        .fork(&layerfs_history::records::ForkRequest {
            stack: project_id,
            branch: branch_id(2),
            name: name("late"),
            source: layerfs_history::records::ForkSource::Layer(head),
        })
        .unwrap();
    current.reverse();
    let outcome = history
        .gc_remove_path(&path_request(project_id), &current, &removal(project_id, 5))
        .unwrap();
    assert_eq!(outcome.kind, PathRemovalKind::Removed);
    assert_eq!(epoch(&path, project_id), 1);
}

/// #776 G3: a merge holds the project against Inits, removals and
/// compaction, but two merges conflict only when they target the same
/// Branch; each publishes under a compare-and-set on its own target.
#[test]
fn merges_into_different_branches_share_the_project() {
    let temp = Temp::new("admission-merges");
    let history = catalog(&temp);
    let (project_id, _branch) = project(&history);

    history.gc_register(&merge(project_id, "a", 9)).unwrap();
    history
        .gc_register(&merge(project_id, "b", 10))
        .expect("a merge into another Branch shares the project");

    let refusal = history
        .gc_register(&merge(project_id, "a", 11))
        .unwrap_err();
    let HistoryError::BusyOp(state) = &refusal else {
        panic!("a second merge into the same Branch is Busy: {refusal:?}");
    };
    assert_eq!(state.kind, GcIntentKind::Merge);
    assert_eq!(state.phase.as_deref(), Some("merge"));

    let refusal = history.gc_register(&init(project_id, 12)).unwrap_err();
    let HistoryError::BusyOp(state) = &refusal else {
        panic!("an Init during a live merge is Busy: {refusal:?}");
    };
    assert_eq!(state.kind, GcIntentKind::Merge);

    history.gc_release(&op(9)).unwrap();
    history.gc_release(&op(10)).unwrap();
    history.gc_register(&merge(project_id, "a", 11)).unwrap();
    history.gc_release(&op(11)).unwrap();
}

/// A merge or publish never refuses a mount, in either order: a write to one
/// Branch (a private Workspace's bind is a mount) lands while another Branch
/// publishes, and while a merge targets the mounted Branch itself. Both only
/// hold GC away; a removal still sees both.
#[test]
fn a_mount_shares_the_project_with_live_merges() {
    let temp = Temp::new("admission-mount-merge");
    let history = catalog(&temp);
    let (project_id, branch) = project(&history);

    // A publish of another Branch (`branch.publish` admits as a merge
    // naming its source) and a merge into the mounted Branch, both live.
    let publish = merge(project_id, "pager-pub-4", 20).with_phase(Some("publish"));
    history.gc_register(&publish).unwrap();
    history.gc_register(&merge(project_id, "work", 21)).unwrap();
    history
        .gc_register(&mount(project_id, branch, 22))
        .expect("a mount is admitted beside live merges");

    // A merge admits beside the live mount, as it always did.
    history
        .gc_register(&merge(project_id, "other", 23))
        .unwrap();

    // A removal still sees them: the mount first, as a holder.
    let refusal = history
        .gc_remove_branch(branch, 1_000, &removal(project_id, 24))
        .unwrap_err();
    assert!(
        matches!(refusal, HistoryError::MountsActive(_)),
        "{refusal:?}"
    );
    history.gc_release(&op(22)).unwrap();
    let refusal = history
        .gc_remove_branch(branch, 1_000, &removal(project_id, 24))
        .unwrap_err();
    let HistoryError::BusyOp(state) = &refusal else {
        panic!("a live merge is a Busy operation for a removal: {refusal:?}");
    };
    assert_eq!(state.kind, GcIntentKind::Merge);

    // An Init in the project still refuses a mount.
    for tag in [20, 21, 23] {
        history.gc_release(&op(tag)).unwrap();
    }
    history.gc_register(&init(project_id, 25)).unwrap();
    let refusal = history
        .gc_register(&mount(project_id, branch, 26))
        .unwrap_err();
    let HistoryError::BusyOp(state) = &refusal else {
        panic!("an Init refuses a mount: {refusal:?}");
    };
    assert_eq!(state.kind, GcIntentKind::Init);
    history.gc_release(&op(25)).unwrap();
    history.gc_register(&mount(project_id, branch, 26)).unwrap();
    history.gc_release(&op(26)).unwrap();
}

#[test]
fn a_live_operation_is_busy_and_an_uncertain_owner_is_unresolved() {
    let temp = Temp::new("admission-op");
    let history = catalog(&temp);
    let (project_id, branch) = project(&history);
    let catalog = CatalogId::derive(BINDING).unwrap();
    let compaction = GcIntent::operation(
        op(9),
        GcIntentKind::Compaction,
        GcScopeKind::Store,
        catalog.as_slice(),
    )
    .owned(Some("runtime-a"), Some("boot-9"))
    .with_phase(Some("mark"));
    history.gc_register(&compaction).unwrap();

    let refusal = history
        .gc_remove_branch(branch, 1_000, &removal(project_id, 10))
        .unwrap_err();
    let HistoryError::BusyOp(state) = &refusal else {
        panic!("{refusal:?}");
    };
    assert_eq!(state.kind, GcIntentKind::Compaction);
    assert_eq!(state.entity, "store");
    assert_eq!(state.phase.as_deref(), Some("mark"));
    assert_eq!(state.op, hex16(&op(9)));

    // A mount is refused while the operation is live.
    assert!(matches!(
        history
            .gc_register(&mount(project_id, branch, 11))
            .unwrap_err(),
        HistoryError::BusyOp(_)
    ));

    crate::legacy(&temp.join("store.sqlite"), &op(9), "uncertain", "");
    let refusal = history
        .gc_remove_branch(branch, 1_000, &removal(project_id, 10))
        .unwrap_err();
    assert!(matches!(refusal, HistoryError::Unresolved(_)));

    history.gc_release(&op(9)).unwrap();
    history
        .gc_remove_branch(branch, 2_000, &removal(project_id, 10))
        .unwrap();
}

#[test]
fn a_concurrent_mount_and_branch_remove_have_one_winner() {
    let temp = Temp::new("admission-race");
    let path = temp.join("store.sqlite");
    let history = catalog(&temp);
    let (project_id, branch) = project(&history);
    drop(history);

    let left = writable(&path);
    let right = writable(&path);
    let (mounted, removed) = std::thread::scope(|scope| {
        let mounted = scope.spawn(move || left.gc_register(&mount(project_id, branch, 12)));
        let removed =
            scope.spawn(move || right.gc_remove_branch(branch, 2_000, &removal(project_id, 13)));
        (mounted.join().unwrap(), removed.join().unwrap())
    });
    let wins = [&mounted, &removed]
        .iter()
        .filter(|result| result.is_ok())
        .count();
    assert_eq!(wins, 1, "{mounted:?} / {removed:?}");
    if let Err(error) = &removed {
        assert!(matches!(error, HistoryError::MountsActive(_)), "{error:?}");
    }
    if let Err(error) = &mounted {
        assert!(
            matches!(error, HistoryError::Missing(Missing::Branch)),
            "{error:?}"
        );
    }
}

#[test]
fn a_missing_epoch_row_is_conflict_and_release_is_idempotent() {
    let temp = Temp::new("admission-epoch");
    let path = temp.join("store.sqlite");
    let history = catalog(&temp);
    let (project_id, branch) = project(&history);

    let mount = mount(project_id, branch, 14);
    history.gc_register(&mount).unwrap();
    let listed = history
        .gc_intents(GcScopeKind::Branch, branch.as_slice())
        .unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].kind, GcIntentKind::Mount);
    history.gc_release(&op(14)).unwrap();
    assert!(history
        .gc_intents(GcScopeKind::Branch, branch.as_slice())
        .unwrap()
        .is_empty());
    history.gc_release(&op(14)).unwrap();

    let connection = rusqlite::Connection::open(&path).unwrap();
    connection
        .execute(
            "DELETE FROM project_epoch WHERE layer_stack_id = ?1",
            [project_id.as_slice()],
        )
        .unwrap();
    drop(connection);
    assert!(matches!(
        history
            .gc_remove_branch(branch, 3_000, &removal(project_id, 15))
            .unwrap_err(),
        HistoryError::Conflict("project epoch")
    ));
    assert!(matches!(
        history
            .gc_delete_stack(project_id, 3_000, &removal(project_id, 16))
            .unwrap_err(),
        HistoryError::Conflict("project epoch")
    ));
}

#[test]
fn an_intent_round_trips_its_place_authority() {
    let temp = Temp::new("admission-intent-authority");
    let path = temp.join("store.sqlite");
    let history = catalog(&temp);
    let (project_id, branch) = project(&history);

    let authority = PlaceAuthority {
        machine_incarnation: Some("worker:7".to_owned()),
        sandbox_generation: Some("sandbox:3".to_owned()),
    };
    let intent = mount(project_id, branch, 30).authorized(authority.clone());
    assert_eq!(intent.machine_incarnation.as_deref(), Some("worker:7"));
    assert_eq!(intent.sandbox_generation.as_deref(), Some("sandbox:3"));

    history.gc_register(&intent).unwrap();
    let listed = history
        .gc_intents(GcScopeKind::Branch, branch.as_slice())
        .unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].machine_incarnation, authority.machine_incarnation);
    assert_eq!(listed[0].sandbox_generation, authority.sandbox_generation);

    // The registration writes the tokens into the row's `evidence` column,
    // not just the memory value: the base Store format has no place columns.
    let connection = rusqlite::Connection::open(&path).unwrap();
    let evidence: Option<String> = connection
        .query_row(
            "SELECT evidence FROM gc_intent WHERE op_id = ?1",
            [op(30).as_slice()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        evidence.as_deref(),
        Some("place:v1;inc=worker:7;gen=sandbox:3")
    );
    history.gc_release(&op(30)).unwrap();
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
macro_rules! require_pid_namespace {
    () => {
        if cfg!(target_os = "linux") && std::fs::read_link("/proc/self/ns/pid").is_err() {
            eprintln!("NOT_RUN: /proc/self/ns/pid is unavailable on this host");
            return;
        }
    };
}

/// A mount whose owner is provably dead (the same boot and PID namespace, a
/// pid that does not run) no longer blocks a removal: the removal adopts the
/// row, while a live owner still reports a holder.
/// A `pid`/start/namespace token no process runs under: pid `i32::MAX` is
/// above every kernel's pid limit, and the namespace is this process's (none
/// on macOS, as its writers record it), so `OwnerView::dead` can prove the
/// owner gone.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn dead_runtime() -> String {
    runtime(i32::MAX.unsigned_abs(), 0, this_namespace())
}

/// This boot's id with a unique suffix for one operation.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn dead_boot(tag: u8) -> String {
    format!("boot:{:032x}:ws:{tag}", this_boot())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn dead_mount(stack: LayerStackId, branch: BranchId, tag: u8) -> GcIntent {
    GcIntent::shared(
        op(tag),
        GcIntentKind::Mount,
        GcScopeKind::Branch,
        branch.as_slice(),
    )
    .in_project(stack.as_slice())
    .named(Some("proj"), Some("work"))
    .placed(Some([tag; 32]), Some("sandbox"), Some("machine"))
    .owned(Some(&dead_runtime()), Some(&dead_boot(tag)))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn refused_sqlite_compaction_releases_only_the_dead_holder() {
    use layerfs_persistence::CompactRequest;

    require_pid_namespace!();
    let temp = Temp::new("admission-compact-dead-owner");
    let path = temp.join("store.sqlite");
    let history = catalog(&temp);
    let (stack, branch) = project(&history);
    let dead = dead_mount(stack, branch, 71);
    let live = mount(stack, branch, 72);
    history.gc_register(&dead).unwrap();
    history.gc_register(&live).unwrap();
    drop(history);

    let handles = SqliteHandles::open_writable(config(&path), BINDING, CURSOR).unwrap();
    let refusal = handles
        .compact(&CompactRequest {
            op_id: op(73),
            ..CompactRequest::default()
        })
        .expect_err("the live holder prevents compaction");
    assert!(
        matches!(refusal, HistoryError::MountsActive(_)),
        "{refusal:?}"
    );
    let rows = writable(&path)
        .gc_intents(GcScopeKind::Branch, branch.as_slice())
        .unwrap();
    assert_eq!(
        rows.iter().map(|row| row.op_id).collect::<Vec<_>>(),
        [live.op_id]
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_dead_mount_owner_is_settled_and_does_not_hold_the_scope() {
    require_pid_namespace!();
    let temp = Temp::new("admission-dead-owner");
    let history = catalog(&temp);
    let (project_id, branch) = project(&history);
    // The recorded owner does not run: the removal adopts its row instead of
    // reporting `MountsActive` forever after a `machine.stop`/SIGKILL.
    history
        .gc_register(&dead_mount(project_id, branch, 23))
        .unwrap();
    let live = mount(project_id, branch, 24);
    history.gc_register(&live).unwrap();
    let refusal = history
        .gc_remove_branch(branch, 1_000, &removal(project_id, 25))
        .expect_err("a live owner holds");
    assert!(
        matches!(refusal, HistoryError::MountsActive(_)),
        "{refusal:?}"
    );
    history.gc_release(&op(24)).unwrap();
    history
        .gc_remove_branch(branch, 2_000, &removal(project_id, 26))
        .unwrap();
    assert!(history
        .gc_intents(GcScopeKind::Branch, branch.as_slice())
        .unwrap()
        .is_empty());
}

/// Place evidence only adds proofs of death: an owner the namespace/boot
/// evidence proves gone is dead even when its recorded place is still
/// current, exactly as admission decided before place evidence existed.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_dead_owner_with_a_current_place_is_still_settled() {
    require_pid_namespace!();
    let temp = Temp::new("admission-dead-owner-place");
    let history = catalog(&temp);
    let (project_id, branch) = project(&history);
    let incarnation = token("worker", 10, "a");
    history
        .gc_register(
            &dead_mount(project_id, branch, 90).authorized(PlaceAuthority {
                machine_incarnation: Some(incarnation.clone()),
                sandbox_generation: None,
            }),
        )
        .unwrap();
    // The machine's current incarnation equals the recorded one: the place
    // alone would keep the row, but its owner is provably gone.
    let mut view = PlaceView::new();
    view.set_machine("machine", incarnation);
    with_place_view(Some(view), || {
        history.gc_remove_branch(branch, 1_000, &removal(project_id, 91))
    })
    .expect("the dead owner does not hold the Branch");
    assert!(history
        .gc_intents(GcScopeKind::Branch, branch.as_slice())
        .unwrap()
        .is_empty());
}

/// This boot's id, as the writers record it.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn this_boot() -> u128 {
    layerfs_os::process::boot().unwrap()
}

/// This process's PID namespace inode; macOS names none.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn this_namespace() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let target = std::fs::read_link("/proc/self/ns/pid").unwrap();
        let text = target.to_str().unwrap();
        Some(
            text.strip_prefix("pid:[")?
                .strip_suffix(']')?
                .parse()
                .unwrap(),
        )
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// An `owner_runtime` token as the writers record it: `@ns:` only where the
/// platform names a PID namespace.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn runtime(pid: u32, start: u64, namespace: Option<u64>) -> String {
    match namespace {
        Some(namespace) => format!("pid:{pid}@{start}@ns:{namespace}"),
        None => format!("pid:{pid}@{start}"),
    }
}

/// A mount whose recorded owner ran in `namespace` on `boot`.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn placed_mount(
    stack: LayerStackId,
    branch: BranchId,
    tag: u8,
    namespace: Option<u64>,
    boot: u128,
) -> GcIntent {
    GcIntent::shared(
        op(tag),
        GcIntentKind::Mount,
        GcScopeKind::Branch,
        branch.as_slice(),
    )
    .in_project(stack.as_slice())
    .named(Some("proj"), Some("work"))
    .placed(Some([tag; 32]), Some("sandbox"), Some("machine"))
    .owned(
        Some(&runtime(1, 1, namespace)),
        Some(&format!("boot:{boot:032x}:test:{tag}")),
    )
}

/// A same-boot owner in another PID namespace cannot be probed soundly from
/// this one: `/proc` may be a view of one namespace, and another user's
/// processes can be unreadable. It therefore stays explicitly and boundedly
/// live — reported as a holder naming its Sandbox and machine, never adopted
/// — until the owner releases it or an operator performs a checked drop.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_cross_namespace_owner_stays_conservatively_live() {
    let temp = Temp::new("admission-cross-namespace");
    let history = catalog(&temp);
    let (project_id, branch) = project(&history);
    // On this boot, in a namespace this process cannot observe.
    history
        .gc_register(&placed_mount(
            project_id,
            branch,
            31,
            Some(4_000_000_000),
            this_boot(),
        ))
        .unwrap();
    let refusal = history
        .gc_remove_branch(branch, 1_000, &removal(project_id, 32))
        .expect_err("an unobservable owner holds");
    let HistoryError::MountsActive(state) = &refusal else {
        panic!("{refusal:?}");
    };
    assert_eq!(state.holders.len(), 1);
    assert_eq!(state.holders[0].sandbox.as_deref(), Some("sandbox"));
    assert_eq!(state.holders[0].machine.as_deref(), Some("machine"));

    // The owning call is gone; the operator settles the row, and only then
    // does the Branch go.
    crate::legacy(&temp.join("store.sqlite"), &op(31), "uncertain", "");
    assert!(matches!(
        history.gc_remove_branch(branch, 2_000, &removal(project_id, 33)),
        Err(HistoryError::Unresolved(_))
    ));
    history.gc_release(&op(31)).unwrap();
    history
        .gc_remove_branch(branch, 3_000, &removal(project_id, 34))
        .unwrap();
    assert!(history
        .gc_intents(GcScopeKind::Branch, branch.as_slice())
        .unwrap()
        .is_empty());
}

/// A SQLite Store is admitted only by processes on the machine that holds the
/// file, so an owner recorded on an earlier boot cannot still be running: its
/// intent is adopted rather than reported as a live holder forever.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn an_earlier_boot_is_settled_on_a_local_store() {
    require_pid_namespace!();
    let temp = Temp::new("admission-earlier-boot");
    let history = catalog(&temp);
    let (project_id, branch) = project(&history);
    let earlier = this_boot().wrapping_add(1);
    history
        .gc_register(&placed_mount(
            project_id,
            branch,
            33,
            this_namespace(),
            earlier,
        ))
        .unwrap();
    history
        .gc_remove_branch(branch, 1_000, &removal(project_id, 34))
        .unwrap();
    assert!(history
        .gc_intents(GcScopeKind::Branch, branch.as_slice())
        .unwrap()
        .is_empty());
}

/// A Linux record names the pid's PID namespace. One without it (an older
/// writer's) proves nothing, not even from an earlier boot of a local Store,
/// so its owner keeps holding the Branch.
#[cfg(target_os = "linux")]
#[test]
fn a_linux_owner_without_a_namespace_is_not_proof_of_death() {
    let temp = Temp::new("admission-no-namespace");
    let history = catalog(&temp);
    let (project_id, branch) = project(&history);
    let earlier = this_boot().wrapping_add(1);
    history
        .gc_register(&placed_mount(project_id, branch, 44, None, earlier))
        .unwrap();
    let refusal = history
        .gc_remove_branch(branch, 1_000, &removal(project_id, 45))
        .expect_err("an owner without a namespace holds");
    assert!(
        matches!(refusal, HistoryError::MountsActive(_)),
        "{refusal:?}"
    );
    history.gc_release(&op(44)).unwrap();
}

/// #776 G2: a writer that could not read its start time recorded 0. A process
/// running under the recorded pid is then no proof of death, so the live
/// owner (this test process) keeps holding the Branch.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_zero_start_with_a_running_pid_is_not_proof_of_death() {
    require_pid_namespace!();
    let temp = Temp::new("admission-zero-start");
    let history = catalog(&temp);
    let (project_id, branch) = project(&history);
    let runtime = runtime(std::process::id(), 0, this_namespace());
    let boot = format!("boot:{:032x}:test:35", this_boot());
    let mount = placed_mount(project_id, branch, 35, this_namespace(), this_boot())
        .owned(Some(&runtime), Some(&boot));
    history.gc_register(&mount).unwrap();
    let refusal = history
        .gc_remove_branch(branch, 1_000, &removal(project_id, 36))
        .expect_err("a running owner with an unread start holds");
    assert!(
        matches!(refusal, HistoryError::MountsActive(_)),
        "{refusal:?}"
    );
    history.gc_release(&op(35)).unwrap();
}

/// macOS names a boot by `kern.bootsessionuuid`, or by `kern.boottime` when
/// that cannot be read: an owner recorded in the other form may run on this
/// boot, so a local Store does not adopt it as an earlier boot's.
#[cfg(target_os = "macos")]
#[test]
fn a_boot_id_of_the_other_form_is_not_an_earlier_boot() {
    let temp = Temp::new("admission-boot-form");
    let history = catalog(&temp);
    let (project_id, branch) = project(&history);
    let here = this_boot();
    let other_form = if here >> 64 == 0 { u128::MAX } else { 1 };
    history
        .gc_register(&placed_mount(project_id, branch, 42, None, other_form))
        .unwrap();
    let refusal = history
        .gc_remove_branch(branch, 1_000, &removal(project_id, 43))
        .expect_err("an owner of another boot-id form holds");
    assert!(
        matches!(refusal, HistoryError::MountsActive(_)),
        "{refusal:?}"
    );
    history.gc_release(&op(42)).unwrap();
}

/// A process this one may not read (another user's on macOS, or Linux under
/// `hidepid`) is no proof of death: the refusal says it exists, so its owner
/// keeps holding the Branch.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn an_unreadable_owner_is_not_proof_of_death() {
    require_pid_namespace!();
    if !layerfs_os::process::stat(1)
        .is_err_and(|error| error.kind() == std::io::ErrorKind::PermissionDenied)
    {
        eprintln!("NOT_RUN: pid 1 is readable on this host");
        return;
    }
    let temp = Temp::new("admission-unreadable-owner");
    let history = catalog(&temp);
    let (project_id, branch) = project(&history);
    history
        .gc_register(&placed_mount(
            project_id,
            branch,
            40,
            this_namespace(),
            this_boot(),
        ))
        .unwrap();
    let refusal = history
        .gc_remove_branch(branch, 1_000, &removal(project_id, 41))
        .expect_err("an unreadable owner holds");
    assert!(
        matches!(refusal, HistoryError::MountsActive(_)),
        "{refusal:?}"
    );
    history.gc_release(&op(40)).unwrap();
}

/// A pid the kernel cannot answer for is no proof of death: `/proc` names no
/// such process and signal 0 cannot confirm it (as for a process `hidepid`
/// hides), so its owner keeps holding the Branch. Needs no special `/proc`.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn an_owner_the_kernel_cannot_answer_for_is_not_proof_of_death() {
    require_pid_namespace!();
    let temp = Temp::new("admission-unanswered-owner");
    let history = catalog(&temp);
    let (project_id, branch) = project(&history);
    let runtime = runtime(u32::MAX, 1, this_namespace());
    let boot = format!("boot:{:032x}:test:46", this_boot());
    let mount = placed_mount(project_id, branch, 46, this_namespace(), this_boot())
        .owned(Some(&runtime), Some(&boot));
    history.gc_register(&mount).unwrap();
    let refusal = history
        .gc_remove_branch(branch, 1_000, &removal(project_id, 47))
        .expect_err("an owner nothing answers for holds");
    assert!(
        matches!(refusal, HistoryError::MountsActive(_)),
        "{refusal:?}"
    );
    history.gc_release(&op(46)).unwrap();
}

/// #776 G2: a zero (or `unknown`) recorded boot is missing evidence, not an
/// earlier boot: a local SQLite Store does not adopt it.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn an_unread_boot_is_not_an_earlier_boot() {
    require_pid_namespace!();
    let temp = Temp::new("admission-zero-boot");
    let history = catalog(&temp);
    let (project_id, branch) = project(&history);
    history
        .gc_register(&placed_mount(project_id, branch, 37, this_namespace(), 0))
        .unwrap();
    // pid 1 runs here under another start time, so either row would be
    // adopted if its boot were taken as this one or an earlier one.
    let runtime = runtime(1, 1, this_namespace());
    let unknown = placed_mount(project_id, branch, 38, this_namespace(), 1)
        .owned(Some(&runtime), Some("boot:unknown:test:38"));
    history.gc_register(&unknown).unwrap();
    let refusal = history
        .gc_remove_branch(branch, 1_000, &removal(project_id, 39))
        .expect_err("owners with no boot evidence hold");
    let HistoryError::MountsActive(state) = &refusal else {
        panic!("{refusal:?}");
    };
    assert_eq!(state.holders.len(), 2);
    history.gc_release(&op(37)).unwrap();
    history.gc_release(&op(38)).unwrap();
}

/// A provably dead owner does not let an observer delete an uncertain row: the
/// row stays `Unresolved` until the owning call (or an operator) releases it.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_dead_uncertain_owner_stays_unresolved_until_released() {
    require_pid_namespace!();
    let temp = Temp::new("admission-dead-uncertain");
    let history = catalog(&temp);
    let (project_id, branch) = project(&history);
    history
        .gc_register(&dead_mount(project_id, branch, 27))
        .expect("admit the dead mount");
    crate::legacy(&temp.join("store.sqlite"), &op(27), "uncertain", "");

    // The owner is provably dead, but the row is uncertain: settling it would
    // erase the evidence that its operation may not have finished.
    let refusal = history
        .gc_remove_branch(branch, 1_000, &removal(project_id, 28))
        .expect_err("an uncertain dead owner is Unresolved, not adopted");
    let HistoryError::Unresolved(state) = &refusal else {
        panic!("{refusal:?}");
    };
    assert_eq!(state.op, hex16(&op(27)));
    let listed = history
        .gc_intents(GcScopeKind::Branch, branch.as_slice())
        .expect("intents");
    assert_eq!(listed.len(), 1);
    assert!(
        listed[0].uncertain,
        "the removed call leaves the row uncertain"
    );

    assert!(history
        .gc_register(&dead_mount(project_id, branch, 27))
        .is_err());
    assert!(history.gc_drop_holder(&listed[0], false).unwrap());
    history
        .gc_remove_branch(branch, 2_000, &removal(project_id, 29))
        .expect("removal after settlement");
    assert!(history
        .gc_intents(GcScopeKind::Branch, branch.as_slice())
        .expect("intents")
        .is_empty());
}

/// A retry reuses the operation id with fresh owner evidence. The stored row
/// must carry the retry's evidence: otherwise a concurrent GC call would
/// settle the retried, live operation as dead instead of reporting `Busy`.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_retried_live_op_replaces_its_dead_predecessors_evidence() {
    require_pid_namespace!();
    let temp = Temp::new("admission-retry");
    let path = temp.join("store.sqlite");
    let history = catalog(&temp);
    let (project_id, _branch) = project(&history);

    // The predecessor's process died while holding this operation identity.
    let dead = init(project_id, 35).owned(Some(&dead_runtime()), Some(&dead_boot(35)));
    history.gc_register(&dead).expect("admit the dead op");

    // The same operation identity retries from this live process.
    let live = init(project_id, 35);
    history.gc_register(&live).expect("retry the op");

    // A concurrent removal sees the retried owner, not the dead predecessor:
    // the row holds the project scope and is `Busy`, never adopted.
    let refusal = history
        .gc_delete_stack(project_id, 1_000, &removal(project_id, 36))
        .expect_err("a live retry holds the scope");
    let HistoryError::BusyOp(state) = &refusal else {
        panic!("{refusal:?}");
    };
    assert_eq!(state.kind, GcIntentKind::Init);
    assert_eq!(state.entity, "proj");
    assert_eq!(state.op, hex16(&op(35)));

    // The stored row itself carries the retry's ownership evidence.
    let connection = rusqlite::Connection::open(&path).unwrap();
    let (runtime, boot): (String, String) = connection
        .query_row(
            "SELECT owner_runtime, owner_boot FROM gc_intent WHERE op_id = ?1",
            [op(35).as_slice()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(Some(runtime.as_str()), live.owner_runtime.as_deref());
    assert_eq!(Some(boot.as_str()), live.owner_boot.as_deref());
    history.gc_release(&op(35)).expect("release");
}

/// An ordered place value in the format the records mint, minted by home
/// `aa11`.
fn token(label: &str, milliseconds: u64, nonce: &str) -> String {
    format!("p1:aa11.{label}:{milliseconds:016}:{nonce}")
}

/// A mount placed at `machine`/`sandbox` carrying `authority`.
fn authority_mount(
    stack: LayerStackId,
    branch: BranchId,
    tag: u8,
    machine: &str,
    sandbox: &str,
    authority: PlaceAuthority,
) -> GcIntent {
    GcIntent::shared(
        op(tag),
        GcIntentKind::Mount,
        GcScopeKind::Branch,
        branch.as_slice(),
    )
    .in_project(stack.as_slice())
    .named(Some("proj"), Some("work"))
    .placed(Some([tag; 32]), Some(sandbox), Some(machine))
    .owned(Some("runtime-a"), Some(&format!("boot-{tag}")))
    .authorized(authority)
}

/// A newer machine incarnation proves the older placement dead while its
/// owner evidence is inconclusive: a removal's admission given the machine's
/// current incarnation settles the older row, and the newer place still holds
/// the Branch. Admitting the newer mount itself settles nothing, as before
/// place evidence.
#[test]
fn a_newer_machine_incarnation_settles_the_older_mount_at_removal() {
    let temp = Temp::new("admission-machine-incarnation");
    let history = catalog(&temp);
    let (project_id, branch) = project(&history);
    history
        .gc_register(&authority_mount(
            project_id,
            branch,
            80,
            "machine-80",
            "sandbox-80",
            PlaceAuthority {
                machine_incarnation: Some(token("worker", 10, "a")),
                sandbox_generation: None,
            },
        ))
        .expect("admit the stale mount");
    history
        .gc_register(&authority_mount(
            project_id,
            branch,
            81,
            "machine-80",
            "sandbox-81",
            PlaceAuthority {
                machine_incarnation: Some(token("worker", 20, "b")),
                sandbox_generation: None,
            },
        ))
        .expect("admit the current mount");

    // The registration scans only conflicting operations: both rows stay.
    let listed = history
        .gc_intents(GcScopeKind::Branch, branch.as_slice())
        .expect("intents");
    assert_eq!(listed.len(), 2);

    let view = || {
        let mut view = PlaceView::new();
        view.set_machine("machine-80", token("worker", 20, "b"));
        Some(view)
    };
    let refusal = with_place_view(view(), || {
        history.gc_remove_branch(branch, 1_000, &removal(project_id, 82))
    })
    .expect_err("the current incarnation holds the Branch");
    let HistoryError::MountsActive(state) = &refusal else {
        panic!("{refusal:?}");
    };
    assert_eq!(state.holders.len(), 1);
    assert_eq!(state.holders[0].op, hex16(&op(81)));
    history
        .gc_release(&op(81))
        .expect("release the current place");
    with_place_view(view(), || {
        history.gc_remove_branch(branch, 2_000, &removal(project_id, 83))
    })
    .expect("the stale place no longer holds");
    assert!(history
        .gc_intents(GcScopeKind::Branch, branch.as_slice())
        .expect("intents")
        .is_empty());
}

/// A newer Sandbox generation proves the older generation dead: a recreated
/// Sandbox cannot revive the old intent. A removal's admission given the
/// Sandbox's current generation settles it; the newer generation still holds
/// the Branch.
#[test]
fn a_newer_sandbox_generation_settles_the_older_mount_at_removal() {
    let temp = Temp::new("admission-sandbox-generation");
    let history = catalog(&temp);
    let (project_id, branch) = project(&history);
    history
        .gc_register(&authority_mount(
            project_id,
            branch,
            84,
            "machine-84",
            "sandbox-84",
            PlaceAuthority {
                machine_incarnation: None,
                sandbox_generation: Some(token("sandbox", 10, "a")),
            },
        ))
        .expect("admit the older generation");
    history
        .gc_register(&authority_mount(
            project_id,
            branch,
            85,
            "machine-84",
            "sandbox-84",
            PlaceAuthority {
                machine_incarnation: None,
                sandbox_generation: Some(token("sandbox", 20, "b")),
            },
        ))
        .expect("admit the newer generation");

    let listed = history
        .gc_intents(GcScopeKind::Branch, branch.as_slice())
        .expect("intents");
    assert_eq!(listed.len(), 2);

    let view = || {
        let mut view = PlaceView::new();
        view.set_sandbox_generation("machine-84", "sandbox-84", token("sandbox", 20, "b"));
        Some(view)
    };
    let refusal = with_place_view(view(), || {
        history.gc_remove_branch(branch, 1_000, &removal(project_id, 86))
    })
    .expect_err("the live generation holds the Branch");
    let HistoryError::MountsActive(state) = &refusal else {
        panic!("{refusal:?}");
    };
    assert_eq!(state.holders.len(), 1);
    assert_eq!(state.holders[0].op, hex16(&op(85)));
    history
        .gc_release(&op(85))
        .expect("release the live Sandbox");
    with_place_view(view(), || {
        history.gc_remove_branch(branch, 2_000, &removal(project_id, 87))
    })
    .expect("the retired generation no longer holds");
}

/// An operation id as the holder report prints it.
fn hex16(bytes: &[u8; 16]) -> String {
    let mut out = String::with_capacity(32);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// #862 item 3: SQLite clean Branch mount registration takes 3 statements / 1 tx
/// (`BEGIN IMMEDIATE`, conditional `mount_insert`, `COMMIT`), release takes
/// 3 statements / 1 tx, and all non-clean cases (missing Branch, conflicting
/// live op, dead-row settlement, retained `done` op) fall through cleanly
/// inside the same transaction.
#[test]
fn sqlite_mount_register_fast_path_counts_and_fallbacks() {
    let temp = Temp::new("sqlite-mount-fast-path");
    let handles = SqliteHandles::create(
        config(&temp.join("store.sqlite")),
        layerfs_storage::StoragePolicy::frozen_default(),
        &HistoryCatalogConfig {
            cursor_key: CURSOR,
            binding_key: BINDING.to_vec(),
            incarnation: 3,
        },
    )
    .unwrap();
    let (project_id, branch) = project(&handles.history);

    // Warm statement cache with one mount/release cycle.
    handles
        .history
        .gc_register(&mount(project_id, branch, 1))
        .unwrap();
    handles.history.gc_release(&op(1)).unwrap();

    let before = handles.diagnostics().unwrap();
    handles
        .history
        .gc_register(&mount(project_id, branch, 2))
        .unwrap();
    let after_reg = handles.diagnostics().unwrap();
    handles.history.gc_release(&op(2)).unwrap();
    let after_rel = handles.diagnostics().unwrap();

    assert_eq!(
        (
            after_reg.statements - before.statements,
            after_reg.transactions - before.transactions,
            after_reg.commits - before.commits,
        ),
        (3, 1, 1),
        "SQLite clean mount register must be 3 statements / 1 tx"
    );
    assert_eq!(
        (
            after_rel.statements - after_reg.statements,
            after_rel.transactions - after_reg.transactions,
            after_rel.commits - after_reg.commits,
        ),
        (3, 1, 1),
        "SQLite owner release stays at 3 statements / 1 tx"
    );

    // At a stable population of 64, check for peer closures only once.
    for tag in 10..74 {
        handles
            .history
            .gc_register(&mount(project_id, branch, tag))
            .unwrap();
    }
    for statements in [4, 3] {
        let before = handles.diagnostics().unwrap();
        handles
            .history
            .gc_register(&mount(project_id, branch, 74))
            .unwrap();
        let after = handles.diagnostics().unwrap();
        assert_eq!(after.statements - before.statements, statements);
        handles.history.gc_release(&op(74)).unwrap();
    }
    for tag in 10..74 {
        handles.history.gc_release(&op(tag)).unwrap();
    }

    // Fallback 1: missing Branch returns Missing::Branch.
    let missing = BranchId::from_authority([0xEE; 16]);
    let err = handles
        .history
        .gc_register(&mount(project_id, missing, 3))
        .unwrap_err();
    assert!(matches!(err, HistoryError::Missing(_)), "{err:?}");

    // Fallback 2: live conflicting operation returns BusyOp.
    let live_op = removal(project_id, 4);
    handles.history.gc_register(&live_op).unwrap();
    let err = handles
        .history
        .gc_register(&mount(project_id, branch, 5))
        .unwrap_err();
    assert!(matches!(err, HistoryError::BusyOp(_)), "{err:?}");
    handles.history.gc_release(&op(4)).unwrap();

    // Fallback 3: retained `done` op id is still refused.
    handles
        .history
        .gc_register(&mount(project_id, branch, 6))
        .unwrap();
    crate::legacy(&temp.join("store.sqlite"), &op(6), "done", "repaired");
    let err = handles
        .history
        .gc_register(&mount(project_id, branch, 6))
        .unwrap_err();
    assert!(matches!(err, HistoryError::Conflict(_)), "{err:?}");
}
// --- #814: the failure-path sweep -----------------------------------------

/// Strip SQL line comments and collapse whitespace; the parity comparison.
fn normalised(sql: &str) -> String {
    let mut text = String::new();
    for line in sql.lines() {
        let line = line.split("--").next().unwrap_or("");
        text.push_str(line);
        text.push(' ');
    }
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A `_locked` text with the three additions removed, ready to compare with
/// its plain text (`evidence, updated_ms` collapses back to `evidence`).
fn locked_to_plain(sql: &str) -> String {
    normalised(sql)
        .replace(" ORDER BY op_id", "")
        .replace(&format!(" LIMIT {}", internals::sweep_batch_size()), "")
        .replace(" FOR UPDATE", "")
        .replace("evidence, updated_ms", "evidence")
        .replace(" ;", ";")
}

/// 8a/text_parity: every generated `_locked` text strips to its own plain
/// text, keeps the locking clauses, and keeps the plain three binds.
#[test]
fn text_parity() {
    for name in [
        "ops_branch",
        "ops_project",
        "ops_store",
        "all_branch",
        "all_project",
        "all_store",
    ] {
        let plain = internals::sweep_plain_text(&format!("gc_intent_{name}")).unwrap();
        let locked = internals::sweep_locked_text(&format!("gc_intent_{name}")).unwrap();
        assert_eq!(
            locked_to_plain(locked),
            normalised(plain),
            "{name}: locked text does not strip to its plain text"
        );
        assert!(locked.contains("ORDER BY op_id"), "{name}");
        assert!(
            locked.contains(&format!("LIMIT {}", internals::sweep_batch_size())),
            "{name}"
        );
        assert!(locked.contains("FOR UPDATE"), "{name}");
        assert!(!locked.contains("$4"), "{name}: the scan keeps three binds");
        assert!(!locked.contains("RETURNING"), "{name}");
    }

    // The SQLite tuple delete carries the guard, the four-member tuple and
    // the counted-write `RETURNING`; the PostgreSQL text is a different text
    // and is pinned by 8a/release_tuple_pg.
    let sqlite = internals::sqlite_release_tuple_text();
    let tuple_sql = normalised(sqlite);
    assert!(
        tuple_sql.contains("state <> 'done' AND uncertain = 0"),
        "{tuple_sql}"
    );
    assert!(tuple_sql.contains("owner_runtime IS $2"));
    assert!(tuple_sql.contains("evidence IS $4"));
    assert!(tuple_sql.contains("RETURNING op_id"));
    assert!(sqlite.contains("$4") && !sqlite.contains("$5"));
    assert!(!sqlite.contains("updated_ms"));
}

/// 8a/cross_variant: the six `_locked` texts are the generated family, each
/// byte-identical to what the resolver returns for its key; no second copy
/// exists in the tree.
#[test]
fn cross_variant() {
    let rendered = internals::sweep_rendered_texts();
    assert_eq!(rendered.len(), 6);
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let pg_dir = root.join("sql/postgresql/gc/intent_scope");
    let sqlite_dir = root.join("sql/sqlite/gc/intent_scope");

    let mut seen = Vec::new();
    for entry in std::fs::read_dir(&pg_dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap().to_owned();
        if name.ends_with("_locked.sql") {
            seen.push(name);
        }
    }
    seen.sort();
    assert_eq!(
        seen,
        vec![
            "all_branch_locked.sql",
            "all_project_locked.sql",
            "all_store_locked.sql",
            "ops_branch_locked.sql",
            "ops_project_locked.sql",
            "ops_store_locked.sql",
        ],
        "exactly the six generated texts live under sql/**"
    );

    for (key, text) in &rendered {
        let stem = key
            .strip_prefix("gc_intent_")
            .and_then(|rest| rest.strip_suffix("_locked"))
            .unwrap();
        let file = pg_dir.join(format!("{stem}_locked.sql"));
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            *text,
            "{file:?} drifted from the resolver"
        );
        // Each rendering still strips to its own plain text.
        let plain = internals::sweep_plain_text(&format!("gc_intent_{stem}")).unwrap();
        assert_eq!(locked_to_plain(text), normalised(plain), "{stem}");
    }

    for entry in std::fs::read_dir(&sqlite_dir).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        assert!(
            !name.ends_with("_locked.sql"),
            "no locked body belongs under sql/sqlite/**"
        );
    }
    for file in [
        "src/backend/postgresql/history/statements.rs",
        "src/internals.rs",
        "src/gc/admission/sweep.rs",
    ] {
        let text = std::fs::read_to_string(root.join(file)).unwrap();
        assert!(
            !text.contains("FROM gc_intent"),
            "{file} carries a second copy of a locked body"
        );
    }
}

/// 14/bounded_scan_sqlite: N = 3 x batch dead rows beside the live foreign
/// holder; the refusal cleans all of them in bounded batches (each at most
/// one batch), and the live holder survives.
#[cfg(target_os = "linux")]
#[test]
fn bounded_scan_sqlite() {
    require_pid_namespace!();
    let temp = Temp::new("sweep-bounded");
    let history = catalog(&temp);
    let (project_id, branch) = project(&history);
    // The live foreign-namespace mount is the holder the refusal reports; it
    // also consumes a scan slot, so it is inserted first.
    history
        .gc_register(&placed_mount(
            project_id,
            branch,
            200,
            Some(4_000_000_000),
            this_boot(),
        ))
        .unwrap();
    let dead = internals::sweep_batch_size() * 3;
    for tag in 1..=u8::try_from(dead).unwrap() {
        history
            .gc_register(&dead_mount(project_id, branch, tag))
            .unwrap();
    }
    let trace = internals::sweep_trace_start();
    let refusal = history
        .gc_remove_branch(branch, 1_000, &removal(project_id, 250))
        .expect_err("the live holder refuses");
    let trace = trace.finish();
    assert!(
        matches!(refusal, HistoryError::MountsActive(_)),
        "{refusal:?}"
    );
    let listed = history
        .gc_intents(GcScopeKind::Branch, branch.as_slice())
        .unwrap();
    assert_eq!(listed.len(), 1, "the dead rows are gone");
    assert_eq!(listed[0].op_id, op(200));

    assert_eq!(trace.released, dead, "{trace:?}");
    assert!(trace.reason.is_none(), "{trace:?}");
    assert!(trace.batches.len() >= 3, "the scan was batched: {trace:?}");
    assert!(trace
        .batches
        .iter()
        .all(|batch| batch.examined <= internals::sweep_batch_size()));
    assert!(trace
        .batches
        .iter()
        .all(|batch| !batch.statement.contains("FOR UPDATE")));
}

#[cfg(target_os = "linux")]
fn debt_samples(metrics: &layerfs_persistence::gc::metrics::CompactMetrics) -> Vec<(String, u64)> {
    metrics
        .samples()
        .into_iter()
        .filter(|sample| sample.name == "gc_debt_rows")
        .map(|sample| {
            (
                sample.label("reason").unwrap_or("").to_owned(),
                sample.value,
            )
        })
        .collect()
}

/// 15/debt_metric_sqlite: a sweep that releases everything records no debt,
/// a cap-truncated sweep records exactly the rows it left with `too-many`,
/// and the closed reason set stays closed.
#[cfg(target_os = "linux")]
#[test]
fn debt_metric_sqlite() {
    use layerfs_persistence::gc::metrics::{CompactMetricsCapture, GcDebtReason};

    require_pid_namespace!();
    // (i) Every candidate is released: no sample.
    let temp = Temp::new("sweep-debt-clear");
    let history = catalog(&temp);
    let (project_id, branch) = project(&history);
    history
        .gc_register(&placed_mount(
            project_id,
            branch,
            200,
            Some(4_000_000_000),
            this_boot(),
        ))
        .unwrap();
    history
        .gc_register(&dead_mount(project_id, branch, 1))
        .unwrap();
    let capture = CompactMetricsCapture::start();
    let refusal = history
        .gc_remove_branch(branch, 1_000, &removal(project_id, 201))
        .expect_err("the live holder refuses");
    let metrics = capture.finish();
    assert!(
        matches!(refusal, HistoryError::MountsActive(_)),
        "{refusal:?}"
    );
    let listed = history
        .gc_intents(GcScopeKind::Branch, branch.as_slice())
        .unwrap();
    assert_eq!(listed.len(), 1);
    assert!(
        debt_samples(&metrics).is_empty(),
        "{:?}",
        debt_samples(&metrics)
    );

    // (ii) Above the cap: the sweep stops at the cap, releases the rest only
    // up to it, and records exactly the rows it left.
    let temp = Temp::new("sweep-debt-cap");
    let history = catalog(&temp);
    let (project_id, branch) = project(&history);
    history
        .gc_register(&placed_mount(
            project_id,
            branch,
            200,
            Some(4_000_000_000),
            this_boot(),
        ))
        .unwrap();
    let cap = internals::sweep_candidate_cap();
    let dead = cap + 8;
    for tag in 1..=u8::try_from(dead).unwrap() {
        history
            .gc_register(&dead_mount(project_id, branch, tag))
            .unwrap();
    }
    let capture = CompactMetricsCapture::start();
    let capped = history
        .gc_remove_branch(branch, 2_000, &removal(project_id, 201))
        .expect_err("the live holder refuses");
    let metrics = capture.finish();
    assert!(
        matches!(capped, HistoryError::MountsActive(_)),
        "{capped:?}"
    );
    let left = dead + 1 - cap;
    let debt = debt_samples(&metrics);
    assert_eq!(debt, vec![("too-many".to_owned(), left as u64)], "{debt:?}");
    let listed = history
        .gc_intents(GcScopeKind::Branch, branch.as_slice())
        .unwrap();
    assert_eq!(listed.len(), 1 + left);

    // (iii) The label set is closed.
    assert_eq!(
        [
            GcDebtReason::Busy.as_str(),
            GcDebtReason::Unknown.as_str(),
            GcDebtReason::TooMany.as_str(),
            GcDebtReason::RowChanged.as_str(),
        ],
        ["busy", "unknown", "too-many", "row-changed"]
    );
}

/// 7/path_epoch_conflict: the SQLite marker writes `path_removed` and then
/// refuses on the epoch bump; the whole-marker sweep still persists the
/// admission's adoption and I2/I4 hold.
#[cfg(target_os = "linux")]
#[test]
fn path_epoch_conflict() {
    require_pid_namespace!();
    let temp = Temp::new("sweep-path-epoch");
    let path = temp.join("store.sqlite");
    let history = catalog(&temp);
    let (project_id, branch) = project(&history);
    history
        .gc_register(&dead_mount(project_id, branch, 60))
        .unwrap();
    let connection = rusqlite::Connection::open(&path).unwrap();
    connection
        .execute(
            "DELETE FROM project_epoch WHERE layer_stack_id = ?1",
            [project_id.as_slice()],
        )
        .unwrap();
    drop(connection);

    let refusal = history
        .gc_remove_path(
            &path_request(project_id),
            &checked(&history, project_id),
            &removal(project_id, 61),
        )
        .expect_err("the missing epoch row refuses the marker");
    assert!(
        matches!(refusal, HistoryError::Conflict("project epoch")),
        "{refusal:?}"
    );
    assert!(history
        .gc_intents(GcScopeKind::Branch, branch.as_slice())
        .unwrap()
        .is_empty());
    let connection = rusqlite::Connection::open(&path).unwrap();
    let count = |table: &str| -> i64 {
        connection
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap()
    };
    assert_eq!(count("path_removed"), 0, "I2: no marker survives");
    assert_eq!(count("project_epoch"), 0, "I4: no epoch row recreated");
}

/// #1415: a release that met SQLite's write lock ran nothing. Its row holds
/// the scope for every handle until an admission on this handle
/// deletes it. A rollback leaves it for the next admission.
#[test]
fn a_conflicting_admission_retires_its_own_busy_release() {
    let temp = Temp::new("admission-busy");
    let path = temp.join("store.sqlite");
    let history = catalog(&temp);
    let (project_id, branch) = project(&history);
    let sibling = branch_id(2);
    let head = history.layer_stack(project_id).unwrap().unwrap().head_layer;
    history
        .fork(&layerfs_history::records::ForkRequest {
            stack: project_id,
            branch: sibling,
            name: name("sibling"),
            source: layerfs_history::records::ForkSource::Layer(head),
        })
        .unwrap();
    history
        .gc_register_writer(mount(project_id, sibling, 8), None)
        .unwrap();
    history
        .gc_register_writer(mount(project_id, branch, 1), None)
        .unwrap();
    let held = || {
        history
            .gc_intents(GcScopeKind::Branch, branch.as_slice())
            .unwrap()
    };

    let other = rusqlite::Connection::open(&path).unwrap();
    other
        .busy_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    assert_eq!(history.gc_release(&op(1)), Err(HistoryError::Busy));
    other.execute_batch("ROLLBACK").unwrap();
    drop(other);
    assert_eq!(held().len(), 1);
    assert!(!held()[0].uncertain);
    assert!(matches!(
        writable(&path)
            .gc_remove_branch(branch, 1_000, &removal(project_id, 2))
            .unwrap_err(),
        HistoryError::MountsActive(_)
    ));

    assert!(matches!(
        history
            .gc_remove_branch(branch_id(9), 1_000, &removal(project_id, 3))
            .unwrap_err(),
        HistoryError::Missing(Missing::Branch)
    ));
    assert_eq!(held().len(), 1, "a write that rolled back deleted nothing");

    history
        .gc_remove_branch(branch, 1_000, &removal(project_id, 4))
        .expect("the conflict check retires this handle's inactive row");
    assert!(held().is_empty());
    assert!(matches!(
        history.gc_remove_branch(sibling, 1_000, &removal(project_id, 5)),
        Err(HistoryError::MountsActive(_))
    ));
    history.gc_release(&op(8)).unwrap();
}

/// Only a matching live writer label carries the handle's release proof.
#[test]
fn busy_release_does_not_retire_uncertain_or_refreshed_labels() {
    let temp = Temp::new("busy-generation");
    let path = temp.join("store.sqlite");
    let history = catalog(&temp);
    let (project_id, branch) = project(&history);
    let row = mount(project_id, branch, 1);
    history.gc_register_writer(row.clone(), None).unwrap();
    history.gc_register(&row).unwrap();
    history.gc_release(&row.op_id).unwrap();
    let list = || {
        history
            .gc_intents(GcScopeKind::Branch, branch.as_slice())
            .unwrap()
    };
    assert!(list().is_empty());

    writable(&path).gc_register(&row).unwrap();
    let reopened = writable(&path);
    assert!(matches!(
        reopened.gc_register(&mount(project_id, branch_id(9), 7)),
        Err(HistoryError::Missing(Missing::Branch))
    ));
    reopened.gc_release(&row.op_id).unwrap();
    // Cross-handle closes outlive the local registration call. Cross a
    // tracking growth boundary with a live sibling beside those stale IDs.
    history.gc_register(&row).unwrap();
    for tag in 10..=80 {
        history
            .gc_register(&mount(project_id, branch, tag))
            .unwrap();
        reopened.gc_release(&op(tag)).unwrap();
    }
    assert_eq!(list().len(), 1);
    history.gc_release(&row.op_id).unwrap();
    assert!(list().is_empty());

    // Reuse the same workspace and boot key with a fresh operation ID.
    // Each admission retires the inactive row and preserves both siblings.
    let other = rusqlite::Connection::open(&path).unwrap();
    for tag in [3, 4] {
        history
            .gc_register_writer(mount(project_id, branch, tag), None)
            .unwrap();
    }
    let mut next = row;
    for tag in [5, 6] {
        if tag == 5 {
            history.gc_register(&next).unwrap();
        } else {
            history.gc_register_writer(next.clone(), None).unwrap();
        }
        assert_eq!(list().len(), 3);
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        assert_eq!(history.gc_release(&next.op_id), Err(HistoryError::Busy));
        other.execute_batch("ROLLBACK").unwrap();
        if tag == 5 {
            // A legacy refresh can keep artifact but writes numeric zero.
            other
                .execute(
                    "UPDATE gc_intent SET generation=0 WHERE owner_boot='boot-1'",
                    [],
                )
                .unwrap();
            assert!(matches!(
                history.gc_remove_branch(branch, 1_000, &removal(project_id, 2)),
                Err(HistoryError::MountsActive(ref blocked)) if blocked.holders.len() == 3
            ));
            other
                .execute(
                    "UPDATE gc_intent SET generation=NULL WHERE owner_boot='boot-1'",
                    [],
                )
                .unwrap();
        }
        next.op_id = op(tag);
    }
    let (label, _) = history.gc_register_writer(next, None).unwrap();
    for tag in [3, 4] {
        assert!(list().iter().any(|r| r.op_id == op(tag)));
        history.gc_release(&op(tag)).unwrap();
    }
    assert_eq!(list().len(), 1);
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    assert_eq!(history.gc_release(&label.op), Err(HistoryError::Busy));
    other.execute_batch("ROLLBACK").unwrap();
    crate::legacy(&path, &label.op, "uncertain", "");
    let remove = || history.gc_remove_branch(branch, 1_000, &removal(project_id, 2));
    assert!(matches!(remove(), Err(HistoryError::Unresolved(_))));

    // An older writer can refresh the generation without updating artifact.
    for generation in [0, label.generation.wrapping_add(1)] {
        assert_eq!(
            other
                .execute(
                    "UPDATE gc_intent SET state='live', uncertain=0, generation=?1 WHERE op_id=?2",
                    rusqlite::params![generation, label.op.as_slice()],
                )
                .unwrap(),
            1
        );
        assert!(matches!(remove(), Err(HistoryError::MountsActive(_))));
    }
    // Re-registering through this same handle must protect the new generation.
    let (replacement, _) = history
        .gc_register_writer(mount(project_id, branch, 6), None)
        .unwrap();
    assert_ne!(replacement, label);
    assert!(matches!(remove(), Err(HistoryError::MountsActive(_))));
    history.gc_release(&replacement.op).unwrap();
    remove().unwrap();
}

/// A Busy owner release is not proof for operator repair. Another
/// connection can also refresh the same ID after the refusal.
#[test]
fn ordinary_writes_and_repair_leave_busy_releases_alone() {
    let temp = Temp::new("repair-busy");
    let path = temp.join("store.sqlite");
    let history = catalog(&temp);
    let (project_id, branch) = project(&history);
    let list = || {
        history
            .gc_intents(GcScopeKind::Branch, branch.as_slice())
            .unwrap()
    };
    for tag in 1..=2 {
        history
            .gc_register_writer(mount(project_id, branch, tag), None)
            .unwrap();
    }
    let other = rusqlite::Connection::open(&path).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    assert_eq!(history.gc_release(&op(1)), Err(HistoryError::Busy));
    other.execute_batch("ROLLBACK").unwrap();
    // A regular catalog write through a sibling view does no admission work.
    let head = history.layer_stack(project_id).unwrap().unwrap().head_layer;
    history
        .held_by(None)
        .fork(&layerfs_history::records::ForkRequest {
            stack: project_id,
            branch: branch_id(3),
            name: name("sibling"),
            source: layerfs_history::records::ForkSource::Layer(head),
        })
        .unwrap();
    let before = list();
    assert_eq!(
        before.len(),
        2,
        "ordinary writes must leave both rows alone"
    );
    let observed = before.iter().find(|row| row.op_id == op(1)).unwrap();
    assert!(matches!(
        history.gc_drop_holder(observed, false),
        Err(HistoryError::Conflict(_))
    ));
    assert_eq!(list(), before);
    // The cleanup in this admission rolls back beside the other live mount.
    let Err(HistoryError::MountsActive(blocked)) =
        history.gc_remove_branch(branch, 1_000, &removal(project_id, 4))
    else {
        panic!("the active sibling must exclude removal");
    };
    assert_eq!(blocked.holders.len(), 1);
    assert_eq!(blocked.holders[0].op, hex16(&op(2)));
    assert_eq!(list(), before);

    let refreshed = mount(project_id, branch, 1).owned(Some("other"), Some("new-boot"));
    writable(&path).gc_register_writer(refreshed, None).unwrap();
    let current = list();
    assert_ne!(current, before);
    history.gc_release(&op(1)).unwrap();
    assert_eq!(list(), current, "late close must preserve the new owner");
    assert!(matches!(
        history.gc_drop_holder(observed, true),
        Err(HistoryError::Conflict(_))
    ));
    assert_eq!(list(), current);
    let target = before.iter().find(|row| row.op_id == op(2)).unwrap();
    assert!(history.gc_drop_holder(target, true).unwrap());
    let remaining = list();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].owner_runtime.as_deref(), Some("other"));
    let still_held = || {
        assert!(matches!(
            history.gc_remove_branch(branch, 1_000, &removal(project_id, 4)),
            Err(HistoryError::MountsActive(_))
        ));
    };
    still_held();
    assert_eq!(list(), remaining);

    // A successful repair followed by reuse of the ID cannot transfer
    // any local ownership to the replacement either.
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    assert_eq!(history.gc_release(&op(1)), Err(HistoryError::Busy));
    other.execute_batch("ROLLBACK").unwrap();
    assert!(history.gc_drop_holder(&remaining[0], true).unwrap());
    let replacement = mount(project_id, branch, 1).owned(Some("third"), Some("third-boot"));
    writable(&path).gc_register(&replacement).unwrap();
    history.gc_release(&op(1)).unwrap();
    still_held();
    // A fresh insert by an older binary has no stamp at all.
    other
        .execute("UPDATE gc_intent SET artifact=NULL, generation=0", [])
        .unwrap();
    history.gc_release(&op(1)).unwrap();
    still_held();
    history.gc_register(&mount(project_id, branch, 3)).unwrap();
    assert!(list()
        .iter()
        .any(|row| row.owner_runtime.as_deref() == Some("third")));
}
