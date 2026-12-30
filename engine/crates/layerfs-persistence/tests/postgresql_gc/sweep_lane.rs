//! layerfs-project#471: a PostgreSQL sweep runs outside the publication lane,
//! and a publication's epoch fence does not see the label it deletes. So the
//! sweep takes, without waiting, the lane keys a publication holds while it
//! writes: the Store lane key shared, and a Branch label's key exclusively.
//!
//! * A Commit that took its Branch key first keeps its label: the sweep that
//!   meets it answers `Busy` and releases nothing, and deletes the row only
//!   after the Commit ended — the next Commit refuses.
//! * A sweep that took the keys first holds them until its `COMMIT`: a Commit
//!   that starts behind it waits at its lane step and then reads its label
//!   gone. A Commit on a sibling Branch does not wait.
//! * A lane write (a merge, an Init) keeps its label from a sweep the same
//!   way, and waits for a sweep ahead of it; a mount's registration beside a
//!   Commit does not settle the Branch's dead label.
//!
//! Gates are row locks and advisory locks of the test's own sessions, and
//! every wait is read from `pg_blocking_pids`. Needs
//! `LAYERFS_TEST_POSTGRES_URL`; NOT_RUN without it.
#![cfg(target_os = "linux")]
use crate::support;
use layerfs_history::records::{
    CommitRequest, ForkRequest, ForkSource, GcIntent, GcIntentKind, GcScopeKind,
    StackInitialization,
};
use layerfs_history::{
    BranchId, HistoryCatalog, HistoryError, HistoryResult, LayerStackId, MergeHead, MergeSide,
    NodeId,
};
use layerfs_persistence::internals::{self, SweepTrace};
use layerfs_persistence::{Fused, HistoryProvider, PostgresHandles};
use layerfs_storage::StoragePolicy;
use std::time::{Duration, Instant};
use support::pg::{catalog, commit_request, commit_with, project, url, Schema};
use support::{branch_id, name, root, stack as stack_id};

const CURSOR: [u8; 32] = [89; 32];
const LIMIT: Duration = Duration::from_secs(10);

fn this_boot() -> u128 {
    let text = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap();
    u128::from_str_radix(text.trim().replace('-', "").as_str(), 16).unwrap()
}

fn this_namespace() -> u64 {
    let target = std::fs::read_link("/proc/self/ns/pid").unwrap();
    target
        .to_str()
        .unwrap()
        .strip_prefix("pid:[")
        .unwrap()
        .strip_suffix(']')
        .unwrap()
        .parse()
        .unwrap()
}

/// A label whose owner the admission can prove gone: a pid that cannot
/// exist, in this namespace and of this boot.
fn dead(mut intent: GcIntent) -> GcIntent {
    intent.owner_runtime = Some(format!("pid:{}@0@ns:{}", i32::MAX, this_namespace()));
    intent.owner_boot = Some(format!(
        "boot:{:032x}:op:{}",
        this_boot(),
        layerfs_content::object::hex::hex(&intent.op_id)
    ));
    intent
}

fn mount(stack: LayerStackId, branch: BranchId, tag: u8) -> GcIntent {
    GcIntent::shared(
        [tag; 16],
        GcIntentKind::Mount,
        GcScopeKind::Branch,
        branch.as_slice(),
    )
    .in_project(stack.as_slice())
    .named(Some("project-1"), Some("work"))
}

/// A label row as its call's registration would have written it.
fn insert(schema: &Schema, intent: &GcIntent) {
    schema
        .admin()
        .execute(
            "INSERT INTO gc_intent (op_id, kind, scope_kind, scope_id, project, branch, owner_runtime, \
             owner_boot, state, uncertain, updated_ms) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 'live', false, 0)",
            &[
                &intent.op_id.as_slice(),
                &intent.kind.as_str(),
                &intent.scope_kind.as_str(),
                &intent.scope_id,
                &intent.project,
                &intent.branch,
                &intent.owner_runtime,
                &intent.owner_boot,
            ],
        )
        .unwrap();
}

fn exists(schema: &Schema, op: &[u8; 16]) -> bool {
    schema
        .admin()
        .query_one(
            "SELECT state FROM gc_intent WHERE op_id = $1",
            &[&op.as_slice()],
        )
        .is_ok_and(|row| row.get::<_, String>(0) == "live")
}

/// A session of the test's own that holds a lock until [`Gate::release`].
struct Gate {
    client: postgres::Client,
    pid: i32,
}

impl Gate {
    /// A row lock: `sql` names `$1`, bound to `row`.
    fn row(schema: &Schema, sql: &str, row: &[u8]) -> Self {
        let mut client = schema.admin();
        let pid = client
            .query_one("SELECT pg_backend_pid()", &[])
            .unwrap()
            .get(0);
        client.batch_execute("BEGIN").unwrap();
        client.query_one(sql, &[&row]).unwrap();
        Self { client, pid }
    }

    /// A session advisory lock of `key`.
    fn advisory(schema: &Schema, key: i64) -> Self {
        let mut client = schema.admin();
        let pid = client
            .query_one("SELECT pg_backend_pid()", &[])
            .unwrap()
            .get(0);
        client
            .query_one("SELECT pg_advisory_lock($1)", &[&key])
            .unwrap();
        Self { client, pid }
    }

    fn release(&mut self) {
        let _ = self
            .client
            .batch_execute("ROLLBACK; SELECT pg_advisory_unlock_all()");
    }
}

/// Sessions waiting for a lock that `pid` holds.
fn blocked(schema: &Schema, pid: i32) -> i64 {
    schema
        .admin()
        .query_one(
            "SELECT count(*) FROM pg_stat_activity WHERE wait_event_type = 'Lock' \
             AND $1 = ANY (pg_blocking_pids(pid))",
            &[&pid],
        )
        .unwrap()
        .get(0)
}

/// Waits until a session waits for `pid`, and answers its backend.
fn waiter(schema: &Schema, pid: i32) -> i32 {
    let until = Instant::now() + LIMIT;
    loop {
        let found: Option<i32> = schema
            .admin()
            .query_opt(
                "SELECT pid FROM pg_stat_activity WHERE wait_event_type = 'Lock' \
                 AND $1 = ANY (pg_blocking_pids(pid)) LIMIT 1",
                &[&pid],
            )
            .unwrap()
            .map(|row| row.get(0));
        if let Some(found) = found {
            return found;
        }
        assert!(
            Instant::now() < until,
            "no session waited for the lock {pid} holds"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A label delete of this Store waits for the session that holds `key`.
fn hold_deletes(schema: &Schema, key: i64) {
    schema
        .admin()
        .batch_execute(&format!(
            "DROP TRIGGER IF EXISTS sweep_hold ON gc_intent; \
             CREATE OR REPLACE FUNCTION sweep_hold() RETURNS trigger LANGUAGE plpgsql AS \
             $$ BEGIN PERFORM pg_advisory_xact_lock({key}); RETURN OLD; END $$; \
             CREATE TRIGGER sweep_hold AFTER DELETE ON gc_intent FOR EACH ROW EXECUTE FUNCTION sweep_hold();"
        ))
        .unwrap();
}

/// One Store, two sessions: `a` sweeps (and removes), `b` publishes.
struct Fixture {
    a: PostgresHandles,
    b: PostgresHandles,
    schema: Schema,
    stack: LayerStackId,
    branch: BranchId,
    genesis: layerfs_history::LayerId,
    /// A mount label on `branch` whose owner is gone, still `live`.
    dead: GcIntent,
    /// The removal whose refused admission sweeps `branch`'s scope.
    removal: GcIntent,
    request: CommitRequest,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        let schema = Schema::new(url().expect("LAYERFS_TEST_POSTGRES_URL"), tag);
        let mut selection = schema.selection();
        selection.lock_timeout_ms = u32::try_from(LIMIT.as_millis()).unwrap();
        let binding = format!("sweep-lane-{tag}-{}", std::process::id()).into_bytes();
        let config = catalog(&binding, CURSOR, 1);
        let a =
            PostgresHandles::create(&selection, StoragePolicy::frozen_default(), &config).unwrap();
        let (stack, branch, genesis) = project(&a.history, 1);
        let b = PostgresHandles::open_writable(&selection, &binding, CURSOR).unwrap();
        let gone_label = dead(mount(stack, branch, 0xD0));
        insert(&schema, &gone_label);
        // A mount nobody can prove gone: the removal's admission refuses on
        // it, and the sweep that follows meets the dead label beside it.
        insert(&schema, &mount(stack, branch, 0xE0));
        let removal = dead(GcIntent::shared(
            [0xF0; 16],
            GcIntentKind::Removal,
            GcScopeKind::Branch,
            branch.as_slice(),
        ))
        .in_project(stack.as_slice())
        .with_phase(Some("retire"));
        let request = commit_request(&a.history, branch, root(0x57));
        Self {
            a,
            b,
            schema,
            stack,
            branch,
            genesis,
            dead: gone_label,
            removal,
            request,
        }
    }

    /// The head of `branch` as published history shows it.
    fn head(&self) -> Option<layerfs_history::CommitId> {
        self.a
            .history
            .branch(self.branch)
            .unwrap()
            .unwrap()
            .head_commit
    }

    /// `branch.remove` refused by the live mount: its sweep runs, traced.
    fn sweep(&self) -> (HistoryResult<()>, SweepTrace) {
        let trace = internals::sweep_trace_start();
        let refused = self
            .a
            .history
            .gc_remove_branch(self.branch, 1_000, &self.removal);
        (refused, trace.finish())
    }
}

/// The Commit of a Workspace that holds `holder`: fused, or separate under
/// the lane `publish_lane_unmoved` holds for it.
fn commit(
    fused: bool,
    writer: &HistoryProvider,
    stack: LayerStackId,
    request: &CommitRequest,
    holder: [u8; 16],
) -> HistoryResult<layerfs_history::CommitOutcome> {
    if fused {
        return writer
            .committer()
            .commit_with_holder(None, stack, request, &[], Some(holder))
            .map_err(|error| match error {
                Fused::History(error) => error,
                _ => HistoryError::Integrity("fused Commit"),
            });
    }
    let found = writer
        .branch(request.branch)?
        .ok_or(HistoryError::Integrity("Branch"))?;
    let (lane, unmoved) =
        writer.publish_lane_unmoved(request.branch, found.head_commit, found.base_layer)?;
    assert!(unmoved, "the Branch is at the head the Commit expects");
    let outcome = writer.commit_branch_held(request, holder);
    drop(lane);
    outcome
}

fn gone(error: &HistoryError) -> bool {
    *error == internals::holder_gone()
}

/// (a) The Commit took its Branch key first. The sweep that meets it
/// releases nothing (`Busy`), the Commit lands, and the sweep that follows
/// deletes the label: the next Commit refuses.
fn commit_first(fused: bool) {
    let f = Fixture::new(if fused {
        "commit_first_fused"
    } else {
        "commit_first_separate"
    });
    let dead_row = f.dead.op_id.to_vec();
    let branch_row = f.branch.as_slice().to_vec();
    let mut label = Gate::row(
        &f.schema,
        "SELECT 1 FROM gc_intent WHERE op_id = $1 FOR UPDATE",
        &dead_row,
    );
    let mut head = Gate::row(
        &f.schema,
        "SELECT 1 FROM branch WHERE branch_id = $1 FOR UPDATE",
        &branch_row,
    );
    std::thread::scope(|scope| {
        let sweeper = scope.spawn(|| f.sweep());
        // The sweep's scan waits for the label row, its lane key taken.
        waiter(&f.schema, label.pid);
        let writer = scope.spawn(|| commit(fused, &f.b.history, f.stack, &f.request, f.dead.op_id));
        // The Commit read its label live and waits for the Branch row.
        waiter(&f.schema, head.pid);
        label.release();
        let (refused, trace) = sweeper.join().unwrap();
        assert!(
            matches!(refused, Err(HistoryError::MountsActive(_))),
            "{refused:?}"
        );
        assert_eq!(
            (trace.released, trace.reason),
            (0, Some("busy")),
            "{trace:?}"
        );
        assert!(trace.left >= 1, "{trace:?}");
        assert!(
            exists(&f.schema, &f.dead.op_id),
            "the Commit keeps its label"
        );
        head.release();
        let outcome = writer.join().unwrap();
        assert!(
            matches!(
                outcome,
                Ok(layerfs_history::CommitOutcome::Committed { .. })
            ),
            "{outcome:?}"
        );
    });
    let (_, trace) = f.sweep();
    assert_eq!(
        trace.released, 1,
        "the sweep behind the Commit deletes the label"
    );
    assert!(!exists(&f.schema, &f.dead.op_id));
    let landed = f.head();
    let request = commit_request(&f.a.history, f.branch, root(0x58));
    let refused = commit(fused, &f.b.history, f.stack, &request, f.dead.op_id);
    assert!(matches!(&refused, Err(error) if gone(error)), "{refused:?}");
    assert_eq!(f.head(), landed, "the refused Commit wrote nothing");
}

#[test]
fn a_commit_that_took_its_branch_key_first_keeps_its_label_from_a_sweep() {
    if url().is_none() {
        return;
    }
    commit_first(true);
    commit_first(false);
}

/// (b) The sweep took the keys first and waits before its `COMMIT`. The
/// Commit waits at its lane step for it, then reads its label gone and
/// refuses: no Commit is written.
fn sweep_first(fused: bool) {
    let f = Fixture::new(if fused {
        "sweep_first_fused"
    } else {
        "sweep_first_separate"
    });
    let before = f.head();
    let commits = support::pg::counts(&mut f.schema.admin()).0;
    hold_deletes(&f.schema, 4_710_000_001);
    let mut gate = Gate::advisory(&f.schema, 4_710_000_001);
    let gate_pid = gate.pid;
    std::thread::scope(|scope| {
        let sweeper = scope.spawn(|| f.sweep());
        let sweep = waiter(&f.schema, gate_pid);
        let writer = scope.spawn(|| commit(fused, &f.b.history, f.stack, &f.request, f.dead.op_id));
        // The Commit waits for the sweep, which holds its Branch key.
        waiter(&f.schema, sweep);
        gate.release();
        let (refused, trace) = sweeper.join().unwrap();
        assert!(
            matches!(refused, Err(HistoryError::MountsActive(_))),
            "{refused:?}"
        );
        assert_eq!((trace.released, trace.left), (1, 0), "{trace:?}");
        let outcome = writer.join().unwrap();
        assert!(matches!(&outcome, Err(error) if gone(error)), "{outcome:?}");
    });
    assert!(!exists(&f.schema, &f.dead.op_id));
    assert_eq!(f.head(), before, "the refused Commit published nothing");
    assert_eq!(support::pg::counts(&mut f.schema.admin()).0, commits);
}

#[test]
fn a_sweep_that_took_the_keys_first_makes_the_commit_behind_it_refuse() {
    if url().is_none() {
        return;
    }
    sweep_first(true);
    sweep_first(false);
}

/// (c) While the sweep holds the Store key and the first Branch's key, a
/// Commit on a sibling Branch answers: it takes neither.
#[test]
fn a_commit_on_a_sibling_branch_does_not_wait_for_a_sweep() {
    if url().is_none() {
        return;
    }
    let f = Fixture::new("sibling");
    let sibling = branch_id(0x21);
    f.a.history
        .fork(&ForkRequest {
            stack: f.stack,
            branch: sibling,
            name: name("sibling"),
            source: ForkSource::Layer(f.genesis),
        })
        .unwrap();
    let label = mount(f.stack, sibling, 0x31);
    f.b.history.gc_register(&label).unwrap();
    let request = commit_request(&f.a.history, sibling, root(0x33));
    hold_deletes(&f.schema, 4_710_000_002);
    let mut gate = Gate::advisory(&f.schema, 4_710_000_002);
    let gate_pid = gate.pid;
    let f = &f;
    std::thread::scope(|scope| {
        let sweeper = scope.spawn(move || f.sweep());
        let sweep = waiter(&f.schema, gate_pid);
        let writer = scope.spawn(move || {
            (
                commit(true, &f.b.history, f.stack, &request, label.op_id),
                commit(
                    false,
                    &f.b.history,
                    f.stack,
                    &commit_request(&f.b.history, sibling, root(0x34)),
                    label.op_id,
                ),
            )
        });
        let until = Instant::now() + LIMIT;
        while !writer.is_finished() {
            assert!(
                Instant::now() < until,
                "the sibling's Commit waited for the sweep"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(
            blocked(&f.schema, sweep),
            0,
            "nothing waits for the paused sweep"
        );
        gate.release();
        assert_eq!(sweeper.join().unwrap().1.released, 1);
        let (held, unheld) = writer.join().unwrap();
        assert!(
            matches!(held, Ok(layerfs_history::CommitOutcome::Committed { .. })),
            "{held:?}"
        );
        assert!(
            matches!(unheld, Ok(layerfs_history::CommitOutcome::Committed { .. })),
            "{unheld:?}"
        );
    });
}

/// A second project with `work` one Commit ahead of its genesis Layer, a
/// side Branch at the genesis and an existing Branch that a merge moves.
struct Merge {
    stack: LayerStackId,
    target: BranchId,
    request: layerfs_history::records::BranchMergeRequest,
}

fn merge_case(a: &HistoryProvider, n: u8) -> Merge {
    let (stack, work, genesis) = project(a, n);
    let commit = commit_with(a, work, root(n + 1)).id;
    let side = branch_id(n + 60);
    let target = branch_id(n + 70);
    for (branch, named) in [(side, format!("side-{n}")), (target, format!("ff-{n}"))] {
        a.fork(&ForkRequest {
            stack,
            branch,
            name: name(&named),
            source: ForkSource::Layer(genesis),
        })
        .unwrap();
    }
    let request = layerfs_history::records::BranchMergeRequest {
        stack,
        branch: target,
        name: name(&format!("target-{n}")),
        sides: [
            (MergeSide::Branch(target), NodeId::Layer(genesis)),
            (MergeSide::Branch(work), NodeId::Commit(commit)),
        ],
        head: MergeHead::Node(NodeId::Commit(commit)),
    };
    Merge {
        stack,
        target,
        request,
    }
}

/// The project-scope dead label a sweep would delete, and the removal whose
/// conflict set shows it.
fn project_label(
    f: &Fixture,
    tag: u8,
    kind: GcIntentKind,
    scope: LayerStackId,
) -> (GcIntent, GcIntent) {
    let label = dead(
        GcIntent::shared([tag; 16], kind, GcScopeKind::Project, scope.as_slice())
            .named(Some("project"), None),
    );
    insert(&f.schema, &label);
    let removal = GcIntent::shared(
        [0xF2; 16],
        GcIntentKind::Removal,
        GcScopeKind::Project,
        scope.as_slice(),
    );
    (label, removal)
}

fn dead_label(f: &Fixture, label: &GcIntent, removal: &GcIntent) -> internals::SweepCandidate {
    internals::sweep_scan(&f.a.history, removal)
        .unwrap()
        .into_iter()
        .find(|found| found.op_id == label.op_id)
        .expect("the sweep's conflict set holds the dead label")
}

/// (d) A lane write: it keeps its label from a sweep that starts beside it,
/// and waits for a sweep that started first, then refuses.
#[test]
fn a_lane_write_keeps_its_label_from_a_sweep_and_waits_for_one_ahead_of_it() {
    if url().is_none() {
        return;
    }
    let f = Fixture::new("lane_write");
    let merge = merge_case(&f.a.history, 2);
    let (label, removal) = project_label(&f, 0xD2, GcIntentKind::Merge, merge.stack);
    let candidate = dead_label(&f, &label, &removal);
    let held = |writer: &HistoryProvider| writer.merge_held(&merge.request, true, label.op_id);

    // The merge first: it read its label and waits for the Branch it moves.
    let mut row = Gate::row(
        &f.schema,
        "SELECT 1 FROM branch WHERE branch_id = $1 FOR UPDATE",
        merge.target.as_slice(),
    );
    std::thread::scope(|scope| {
        let writer = scope.spawn(|| held(&f.b.history));
        waiter(&f.schema, row.pid);
        let sweep = internals::apply_sweep_candidate(&f.a.history, &candidate);
        assert_eq!(
            sweep,
            Err(HistoryError::Busy),
            "the lane write keeps its label"
        );
        assert!(exists(&f.schema, &label.op_id));
        row.release();
        assert!(writer.join().unwrap().is_ok());
    });
    assert_eq!(
        internals::apply_sweep_candidate(&f.a.history, &candidate),
        Ok(1),
        "the sweep behind the lane write deletes the label"
    );

    // The sweep first: the lane write waits for the Store key it holds.
    let merge = merge_case(&f.a.history, 3);
    let (label, removal) = project_label(&f, 0xD4, GcIntentKind::Merge, merge.stack);
    let candidate = dead_label(&f, &label, &removal);
    hold_deletes(&f.schema, 4_710_000_003);
    let mut gate = Gate::advisory(&f.schema, 4_710_000_003);
    let gate_pid = gate.pid;
    std::thread::scope(|scope| {
        let sweeper = scope.spawn(|| internals::apply_sweep_candidate(&f.a.history, &candidate));
        let sweep = waiter(&f.schema, gate_pid);
        let writer = scope.spawn(|| held(&f.b.history));
        waiter(&f.schema, sweep);
        gate.release();
        assert_eq!(sweeper.join().unwrap(), Ok(1));
        let refused = writer.join().unwrap();
        assert!(matches!(&refused, Err(error) if gone(error)), "{refused:?}");
    });
    let at = |branch: BranchId| f.a.history.branch(branch).unwrap().unwrap().head_commit;
    assert_eq!(at(merge.target), None, "the refused merge moved nothing");

    // An Init is a lane write too: behind the sweep that deleted its label
    // it refuses, and the project does not come to exist.
    let created = stack_id(0x41);
    let (label, removal) = project_label(&f, 0xD6, GcIntentKind::Init, created);
    let candidate = dead_label(&f, &label, &removal);
    let init = StackInitialization {
        logical: 10,
        stack: created,
        name: name("created"),
        scope: root(200),
        profile: root(201),
        genesis_root: root(1),
    };
    hold_deletes(&f.schema, 4_710_000_004);
    let mut gate = Gate::advisory(&f.schema, 4_710_000_004);
    let gate_pid = gate.pid;
    std::thread::scope(|scope| {
        let sweeper = scope.spawn(|| internals::apply_sweep_candidate(&f.a.history, &candidate));
        let sweep = waiter(&f.schema, gate_pid);
        let writer = scope.spawn(|| f.b.history.initialize_layerstack_held(&init, label.op_id));
        waiter(&f.schema, sweep);
        gate.release();
        assert_eq!(sweeper.join().unwrap(), Ok(1));
        let refused = writer.join().unwrap();
        assert!(matches!(&refused, Err(error) if gone(error)), "{refused:?}");
    });
    assert!(f.a.history.layer_stack(created).unwrap().is_none());
}

/// A mount's registration that settles a dead label beside a Commit on the
/// same Branch keeps that label (`Busy`): the Commit's Branch key is held.
#[test]
fn a_mount_registration_beside_a_commit_does_not_settle_the_branch_label() {
    if url().is_none() {
        return;
    }
    let f = Fixture::new("register");
    let stuck = dead(
        GcIntent::shared(
            [0xD3; 16],
            GcIntentKind::Removal,
            GcScopeKind::Branch,
            f.branch.as_slice(),
        )
        .in_project(f.stack.as_slice())
        .with_phase(Some("retire")),
    );
    insert(&f.schema, &stuck);
    let mut row = Gate::row(
        &f.schema,
        "SELECT 1 FROM branch WHERE branch_id = $1 FOR UPDATE",
        f.branch.as_slice(),
    );
    std::thread::scope(|scope| {
        let writer = scope.spawn(|| commit(true, &f.b.history, f.stack, &f.request, f.dead.op_id));
        waiter(&f.schema, row.pid);
        let refused = f.a.history.gc_register(&mount(f.stack, f.branch, 0x31));
        assert_eq!(refused, Err(HistoryError::Busy));
        assert!(
            exists(&f.schema, &stuck.op_id),
            "the Commit keeps the Branch's label"
        );
        row.release();
        assert!(writer.join().unwrap().is_ok());
    });
    f.a.history
        .gc_register(&mount(f.stack, f.branch, 0x31))
        .unwrap();
    assert!(
        !exists(&f.schema, &stuck.op_id),
        "behind the Commit it is settled"
    );
}
