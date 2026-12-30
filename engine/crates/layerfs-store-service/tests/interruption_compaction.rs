//! Q18/Q19 empirical proof: interrupted publication custody and the holder +
//! publication-transaction exclusion of destructive Store compaction.
//!
//! The tests run on SQLite always and on PostgreSQL when
//! `LAYERFS_TEST_POSTGRES_URL` is set. They use public Store/Workspace ports,
//! a real provider catalog, real compactions and existing telemetry phase
//! markers only. Nothing here changes product behaviour.
//!
//! * Q19 holder: a live Workspace mount holder refuses a destructive Store
//!   compaction with `MountsActive`, on both backends; releasing the mount
//!   admits the rebuild and all retained bytes read back.
//! * Q19 paths: ordinary (separate) Commit, fused Commit and a private
//!   `file.*` write each keep their exact holder while paused in a
//!   publication path, so compaction refuses; after the call ends and the
//!   holder is released, compaction rebuilds the Store and every byte is
//!   intact.
//! * Q19 publication transaction without a holder: on PostgreSQL a commit
//!   transaction paused inside `branch` blocks a concurrent swap (`Busy`);
//!   on SQLite the held publication lane blocks a concurrent compaction
//!   until released.
//! * Q19 restart/socket-residue eviction: a dead owner's mount row is settled
//!   by compaction admission only when its owner is provably gone; an
//!   uncertain row is not evicted.
#[path = "support/verify/adversary.rs"]
#[allow(dead_code)]
mod adversary;

use adversary::{
    commit, commit_forced, history, verdict, write, Node, Service, TestStore, Verdict, CURSOR,
};
use layerfs_history::{CommitMeta, CommitRequest, CommitVia, GcIntent, GcIntentKind, GcScopeKind};
use layerfs_persistence::{CompactPath, CompactRequest, Handles};
use layerfs_protocol::sdk::SdkValue;
use layerfs_store_service::telemetry::{mark_phases, PhaseMark, Recording};
use std::{
    sync::{mpsc, Arc, Condvar, Mutex},
    thread,
    time::{Duration, Instant},
};

const WAIT: Duration = Duration::from_secs(20);

/// A bounded pause at the start of a telemetry phase, with a sender so an
/// unwind can never leave the worker held past its own limit.
#[derive(Clone)]
struct PhaseGate {
    state: Arc<(Mutex<GateState>, Condvar)>,
}
#[derive(Default)]
struct GateState {
    entered: bool,
    released: bool,
}
impl PhaseGate {
    fn new() -> Self {
        Self {
            state: Arc::new((Mutex::new(GateState::default()), Condvar::new())),
        }
    }
    fn block(&self) {
        let (lock, cv) = &*self.state;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        if state.released {
            return;
        }
        state.entered = true;
        cv.notify_all();
        let deadline = Instant::now() + WAIT;
        while !state.released {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            state = cv
                .wait_timeout(state, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
    fn mark(self, phases: &'static [&'static str]) -> PhaseMark {
        Box::new(move |name, end| {
            if !end && phases.contains(&name) {
                self.block();
            }
        })
    }
    fn wait_entered(&self, limit: Duration) -> bool {
        let (lock, cv) = &*self.state;
        let deadline = Instant::now() + limit;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        while !state.entered {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            state = cv
                .wait_timeout(state, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        true
    }
    fn release(&self) {
        let (lock, cv) = &*self.state;
        lock.lock().unwrap_or_else(|e| e.into_inner()).released = true;
        cv.notify_all();
    }
}

fn seed() -> &'static [(&'static str, &'static [u8])] {
    &[("/seed", b"seed\n")]
}

fn make_dead_bytes(store: &TestStore) {
    let svc = Service::open(store, store.selection.clone());
    let branch = store.fork("trash");
    let workspace = svc.bind(branch);
    write(&workspace, "/dead", &vec![b'x'; 512 * 1024]);
    assert!(matches!(
        verdict(&commit(&workspace)),
        Verdict::Committed(_)
    ));
    svc.unmount(workspace);
    svc.call("branch.remove", vec![("branch", SdkValue::text("trash"))])
        .expect("trash branch removed");
    svc.stop();
}

fn compact(
    store: &TestStore,
    selection: &layerfs_persistence::StoreSelection,
    op: u8,
) -> Result<CompactPath, String> {
    let request = CompactRequest {
        op_id: [op; 16],
        ..CompactRequest::default()
    };
    let result = match Handles::open_writable(selection, &store.binding, CURSOR).unwrap() {
        Handles::Sqlite(handles) => handles.compact(&request),
        Handles::Postgres(handles) => {
            let result = handles.compact(&request);
            handles.close();
            result
        }
    };
    match result {
        Ok(receipt) => Ok(receipt.path),
        Err(error) => Err(format!("{error:?}")),
    }
}

fn compact_store(store: &TestStore, op: u8) -> Result<CompactPath, String> {
    compact(store, &store.selection, op)
}

fn read_file(store: &TestStore, branch: layerfs_history::BranchId, path: &str) -> Vec<u8> {
    match store.tree(branch).get(path) {
        Some(Node::File(bytes)) => bytes.clone(),
        other => panic!("expected file at {path}: {other:?}"),
    }
}

fn dead_tokens() -> (String, String) {
    let mut child = std::process::Command::new("true")
        .spawn()
        .expect("spawn true to obtain a dead pid");
    let pid = child.id();
    let _ = child.wait();
    let mut runtime = format!("pid:{pid}@0");
    if let Some(namespace) = layerfs_os::process::pid_namespace() {
        runtime.push_str(&format!("@ns:{namespace}"));
    }
    let boot = layerfs_os::process::boot().expect("boot id");
    (runtime, format!("boot:{boot:032x}:q19-dead"))
}

/// Q19 holder: a live mount holder refuses compaction; after unmount it is
/// admitted and a real destructive rebuild retains every reachable byte.
#[test]
fn q19_live_holder_excludes_destructive_compaction() {
    for store in TestStore::both("q19-holder", seed()) {
        make_dead_bytes(&store);
        let svc = Service::open(&store, store.selection.clone());
        let branch = store.fork("held");
        let workspace = svc.bind(branch);
        write(&workspace, "/held", b"held bytes\n");
        assert!(matches!(
            verdict(&commit(&workspace)),
            Verdict::Committed(_)
        ));
        let workspace_id = workspace.identity();
        let error = compact_store(&store, 0x11).expect_err("compaction under a live mount");
        assert!(
            error.contains("MountsActive"),
            "{:?}: expected MountsActive, got {error}",
            store.kind
        );
        assert!(
            error.contains(&layerfs_protocol::sdk::hex(workspace_id.as_slice())),
            "{:?}: holder does not name the exact workspace: {error}",
            store.kind
        );
        assert_eq!(read_file(&store, branch, "/held"), b"held bytes\n");
        svc.unmount(workspace);
        svc.stop();
        assert_eq!(
            compact_store(&store, 0x12).expect("compaction after last unmount"),
            CompactPath::Rebuild,
            "{:?}: dead bytes were not rebuilt",
            store.kind
        );
        assert_eq!(read_file(&store, branch, "/held"), b"held bytes\n");
        assert_eq!(read_file(&store, branch, "/seed"), b"seed\n");
        let failures = store.integrity_failures();
        assert!(failures.is_empty(), "{:?}: audit {failures:?}", store.kind);
    }
}

/// Q19 paths: ordinary separate Commit, fused Commit and private `file.*`
/// write each pause inside their publication path while their exact holder is
/// recorded; compaction must refuse until the call and its holder end.
#[test]
fn q19_ordinary_fused_and_private_paths_exclude_compaction() {
    for store in TestStore::both("q19-paths", seed()) {
        make_dead_bytes(&store);
        for (n, (label, fused)) in [("separate", false), ("fused", true)]
            .into_iter()
            .enumerate()
        {
            let svc = Service::open(&store, store.selection.clone());
            let branch = store.fork(&format!("p-{label}"));
            let workspace = svc.bind(branch);
            write(
                &workspace,
                "/payload",
                format!("{label} bytes\n").as_bytes(),
            );
            let gate = PhaseGate::new();
            let target: &'static [&'static str] = if fused {
                &["publish.fused"]
            } else {
                &["publish"]
            };
            let before = svc.service.store.fused_counts();
            let result = thread::scope(|scope| {
                let workspace_ref = &workspace;
                let gate_worker = gate.clone();
                let worker = scope.spawn(move || {
                    let _recording = Recording::start();
                    mark_phases(Some(gate_worker.mark(target)));
                    let result = if fused {
                        commit(workspace_ref)
                    } else {
                        commit_forced(workspace_ref)
                    };
                    mark_phases(None);
                    result
                });
                assert!(
                    gate.wait_entered(WAIT),
                    "{:?}/{label}: publication phase {target:?} not reached",
                    store.kind
                );
                let (cmp_tx, cmp_rx) = mpsc::channel();
                let op = 0x20 + n as u8;
                let store_ref = &store;
                let cmp = scope.spawn(move || {
                    let result = compact_store(store_ref, op);
                    let _ = cmp_tx.send(result.clone());
                    result
                });
                let early = cmp_rx.recv_timeout(Duration::from_secs(2));
                let early_answered = early.is_ok();
                gate.release();
                let worker_result = worker.join().unwrap();
                let compact_result = match early {
                    Ok(result) => {
                        let joined = cmp.join().unwrap();
                        assert_eq!(joined, result);
                        result
                    }
                    Err(_) => {
                        let result = cmp_rx
                            .recv_timeout(WAIT)
                            .expect("compaction answers after release");
                        let _ = cmp.join().unwrap();
                        result
                    }
                };
                let error =
                    compact_result.expect_err("compaction while a publication path is paused");
                assert!(
                    error.contains("MountsActive") || error.contains("Busy"),
                    "{:?}/{label}: compaction must be refused: {error}",
                    store.kind
                );
                println!(
                    "Q19_PATH {:?}/{label} early={early_answered} compact={error}",
                    store.kind
                );
                worker_result
            });
            assert!(
                matches!(result, Ok(ref success) if matches!(success.history, Some(layerfs_history::CommitOutcome::Committed { .. }))),
                "{:?}/{label}: Commit result {:?}",
                store.kind,
                result.as_ref().map(|_| "ok")
            );
            let after = svc.service.store.fused_counts();
            if fused {
                assert_eq!(
                    after.0,
                    before.0 + 1,
                    "{:?}/fused: path was not fused",
                    store.kind
                );
            } else {
                assert_eq!(
                    (after.0, after.1),
                    (before.0, before.1),
                    "{:?}/separate: path unexpectedly used fused dispatch",
                    store.kind
                );
            }
            assert_eq!(
                read_file(&store, branch, "/payload"),
                format!("{label} bytes\n").as_bytes()
            );
            svc.unmount(workspace);
            svc.stop();
        }

        // Private `file.write`: one private Workspace per call, bound by name.
        let svc = Service::open(&store, store.selection.clone());
        let branch_name = "private";
        store.fork(branch_name);
        let gate = PhaseGate::new();
        let content = "private file write bytes\n";
        let result = thread::scope(|scope| {
            let gate_worker = gate.clone();
            let svc_ref = &svc;
            let worker = scope.spawn(move || {
                let _recording = Recording::start();
                mark_phases(Some(gate_worker.mark(&["publish", "publish.fused"])));
                let result = svc_ref.call(
                    "file.write",
                    vec![
                        ("branch", SdkValue::text(branch_name)),
                        ("path", SdkValue::text("/private.txt")),
                        ("content", SdkValue::text(content)),
                    ],
                );
                mark_phases(None);
                result
            });
            assert!(
                gate.wait_entered(WAIT),
                "{:?}/private: publication phase not reached",
                store.kind
            );
            let (cmp_tx, cmp_rx) = mpsc::channel();
            let store_ref = &store;
            let cmp = scope.spawn(move || {
                let result = compact_store(store_ref, 0x30);
                let _ = cmp_tx.send(result.clone());
                result
            });
            let early = cmp_rx.recv_timeout(Duration::from_secs(2));
            let early_answered = early.is_ok();
            gate.release();
            let written = worker.join().unwrap();
            let compact_result = match early {
                Ok(result) => {
                    let joined = cmp.join().unwrap();
                    assert_eq!(joined, result);
                    result
                }
                Err(_) => {
                    let result = cmp_rx
                        .recv_timeout(WAIT)
                        .expect("private compaction answers after release");
                    let _ = cmp.join().unwrap();
                    result
                }
            };
            let error = compact_result.expect_err("compaction while private holder lived");
            assert!(
                error.contains("MountsActive") || error.contains("Busy"),
                "{:?}/private: {error}",
                store.kind
            );
            println!(
                "Q19_PRIVATE {:?}/private early={early_answered} compact={error}",
                store.kind
            );
            written
        });
        assert!(result.is_ok(), "{:?}/private: {result:?}", store.kind);
        let branch = store.branch(branch_name);
        assert_eq!(
            read_file(&store, branch, "/private.txt"),
            content.as_bytes()
        );
        svc.stop();
        assert_eq!(
            compact_store(&store, 0x31).expect("compaction after the private call"),
            CompactPath::Rebuild,
            "{:?}/private: compaction after holder release",
            store.kind
        );
        assert_eq!(
            read_file(&store, branch, "/private.txt"),
            content.as_bytes()
        );
        assert_eq!(read_file(&store, branch, "/seed"), b"seed\n");
    }
}

/// Q19 publication transaction without any mount holder:
/// * PostgreSQL: a commit transaction held inside its `branch` update blocks
///   a compaction swap (`Busy`); after release the commit lands and a later
///   compaction rebuilds with every byte intact.
/// * SQLite: the held publication lane blocks compaction until released.
#[test]
fn q19_publication_transaction_excludes_swap_without_holder() {
    if let Some(store) = TestStore::postgres("q19-pubswap", seed()) {
        make_dead_bytes(&store);
        let source = store.fork("source");
        let svc = Service::open(&store, store.selection.clone());
        let source_ws = svc.bind(source);
        write(&source_ws, "/candidate", b"candidate bytes\n");
        assert!(matches!(
            verdict(&commit(&source_ws)),
            Verdict::Committed(_)
        ));
        let source_root = source_ws.snapshot().unwrap().effective_root;
        svc.unmount(source_ws);
        svc.stop();
        let target_separate = store.fork("target-separate");
        let target_fused = store.fork("target-fused");

        let (_, schema) = store.postgres.clone().unwrap();
        let handles = Handles::open_writable(&store.selection, &store.binding, CURSOR).unwrap();
        let committer = match &handles {
            Handles::Sqlite(h) => h.history.committer(),
            Handles::Postgres(h) => h.history.committer(),
        };
        let stack = store.stack;
        let mut admin = store.admin();
        admin
            .batch_execute(&format!(
                "CREATE OR REPLACE FUNCTION {schema}.q19_block_branch() RETURNS trigger \
                 LANGUAGE plpgsql AS $$ BEGIN \
                   PERFORM pg_advisory_xact_lock(918273, 4321); \
                   RETURN NEW; END $$; \
                 DROP TRIGGER IF EXISTS q19_block_branch ON {schema}.branch; \
                 CREATE TRIGGER q19_block_branch BEFORE UPDATE ON {schema}.branch \
                   FOR EACH ROW EXECUTE FUNCTION {schema}.q19_block_branch();"
            ))
            .unwrap();
        let mut holder = store.admin();

        for (fused, target) in [(false, target_separate), (true, target_fused)] {
            holder
                .batch_execute("SELECT pg_advisory_lock(918273, 4321)")
                .unwrap();
            let snapshot = history(&handles).branch_snapshot(target).unwrap().unwrap();
            let request = CommitRequest {
                branch: snapshot.branch.id,
                expected_head: snapshot.branch.head_commit,
                expected_base: snapshot.branch.base_layer,
                expected_root: snapshot.effective_root,
                candidate_root: source_root,
                profile: snapshot.profile,
                scope: snapshot.scope,
                second_parent: None,
                meta: CommitMeta::new(CommitVia::Workspace),
                force: false,
                required_head: None,
            };
            let selection = store.with_lock_timeout(&store.selection, 300);
            let (answered_tx, answered_rx) = mpsc::channel();
            let result = thread::scope(|scope| {
                let request_ref = &request;
                let handles_ref = &handles;
                let committer_ref = &committer;
                let answered_tx = answered_tx.clone();
                let worker = scope.spawn(move || {
                    let result = if fused {
                        committer_ref
                            .commit(None, stack, request_ref, &[])
                            .map(|outcome| format!("{outcome:?}"))
                            .map_err(|e| format!("{e:?}"))
                    } else {
                        history(handles_ref)
                            .commit_branch(request_ref)
                            .map(|outcome| format!("{outcome:?}"))
                            .map_err(|e| format!("{e:?}"))
                    };
                    let _ = answered_tx.send(result.clone());
                    result
                });
                let at_the_lock = adversary::wait_until(WAIT, || {
                    let waits = "SELECT EXISTS (SELECT 1 FROM pg_locks \
                         WHERE locktype='advisory' AND classid=918273 AND objid=4321 \
                         AND database=(SELECT oid FROM pg_database \
                                       WHERE datname=current_database()) \
                         AND NOT granted)";
                    admin.query_one(waits, &[]).unwrap().get(0)
                });
                assert!(
                    at_the_lock && answered_rx.try_recv().is_err(),
                    "fused={fused}: commit did not pause inside its transaction"
                );
                let busy = compact(&store, &selection, 0x40 + u8::from(fused))
                    .expect_err("compaction swap inside a live publication transaction");
                assert!(
                    busy.contains("Busy"),
                    "fused={fused}: expected Busy, got {busy}"
                );
                assert!(
                    answered_rx.try_recv().is_err(),
                    "fused={fused}: commit answered while the swap attempt ran"
                );
                holder
                    .batch_execute("SELECT pg_advisory_unlock(918273, 4321)")
                    .unwrap();
                let outcome = answered_rx
                    .recv_timeout(Duration::from_secs(20))
                    .expect("commit answers after release");
                let joined = worker.join().unwrap();
                assert_eq!(
                    outcome.is_ok(),
                    joined.is_ok(),
                    "fused={fused}: worker/channel disagreement"
                );
                assert!(
                    outcome.is_ok(),
                    "fused={fused}: commit refused after release: {outcome:?}"
                );
                outcome
            });
            assert!(result.is_ok(), "fused={fused}: {result:?}");
        }
        admin
            .batch_execute(&format!(
                "DROP TRIGGER IF EXISTS q19_block_branch ON {schema}.branch"
            ))
            .unwrap();
        drop(handles);
        let receipt = compact_store(&store, 0x45).expect("compaction after both commits");
        assert_eq!(receipt, CompactPath::Rebuild);
        assert_eq!(
            read_file(&store, target_separate, "/candidate"),
            b"candidate bytes\n"
        );
        assert_eq!(
            read_file(&store, target_fused, "/candidate"),
            b"candidate bytes\n"
        );
        let failures = store.integrity_failures();
        assert!(failures.is_empty(), "audit {failures:?}");
    }

    // SQLite: the publication lane is the directory writer lock; a held
    // publication lane makes compaction wait until it is released.
    if let Some(store) = TestStore::both("q19-lane", seed())
        .into_iter()
        .find(|store| store.kind == adversary::Kind::Sqlite)
    {
        make_dead_bytes(&store);
        let probe = store.fork("probe");
        let lane_handles =
            Handles::open_writable(&store.selection, &store.binding, CURSOR).unwrap();
        let lane = history(&lane_handles).publish_lane().unwrap();
        let (tx, rx) = mpsc::channel();
        let result = thread::scope(|scope| {
            scope.spawn(|| {
                let result = compact_store(&store, 0x50);
                let _ = tx.send(result.clone());
            });
            assert!(
                rx.recv_timeout(Duration::from_millis(300)).is_err(),
                "SQLite compaction completed while the publication lane was held"
            );
            drop(lane);
            drop(lane_handles);
            rx.recv_timeout(Duration::from_secs(20))
                .expect("compaction answers after lane release")
        });
        let joined = result;
        assert!(
            joined.is_ok()
                || joined
                    .as_ref()
                    .is_err_and(|e| e.contains("Busy") || e.contains("Conflict")),
            "SQLite compaction after lane release: {joined:?}"
        );
        if joined.is_ok() {
            assert_eq!(read_file(&store, probe, "/seed"), b"seed\n");
        }
        let failures = store.integrity_failures();
        assert!(failures.is_empty(), "audit {failures:?}");
    }
}

/// Q19 restart/socket residue: a dead owner's mount row is adopted only when
/// its owner is provably dead; an uncertain row is retained. Compaction admits
/// after dead eviction and rebuilds, preserving every readable byte.
#[test]
fn q19_dead_holder_eviction_and_uncertain_refusal() {
    for store in TestStore::both("q19-evict", seed()) {
        make_dead_bytes(&store);
        let branch = store.fork("restart");
        let (runtime, boot) = dead_tokens();
        let dead = GcIntent::shared(
            [0xd1; 16],
            GcIntentKind::Mount,
            GcScopeKind::Branch,
            branch.as_slice().to_vec(),
        )
        .in_project(store.stack.as_slice())
        .named(Some("adv"), Some("restart"))
        .owned(Some(&runtime), Some(&boot));
        let handles = Handles::open_writable(&store.selection, &store.binding, CURSOR).unwrap();
        history(&handles).gc_register(&dead).unwrap();
        handles.close();
        drop(handles);

        // The dead owner's row is adopted by compaction admission, which then
        // performs the real rebuild.
        assert_eq!(
            compact_store(&store, 0x60).expect("compaction adopts a provably dead holder"),
            CompactPath::Rebuild,
            "{:?}: dead holder eviction",
            store.kind
        );
        let closed = Handles::open_read_only(&store.selection, &store.binding, CURSOR).unwrap();
        let rows = history(&closed)
            .gc_intents(GcScopeKind::Branch, branch.as_slice())
            .unwrap();
        assert!(
            rows.is_empty(),
            "{:?}: dead holder row survived: {rows:?}",
            store.kind
        );
        closed.close();

        // An explicitly uncertain holder stays, even with a dead owner pid.
        let (runtime2, boot2) = dead_tokens();
        let uncertain = GcIntent::shared(
            [0xd2; 16],
            GcIntentKind::Mount,
            GcScopeKind::Branch,
            branch.as_slice().to_vec(),
        )
        .in_project(store.stack.as_slice())
        .named(Some("adv"), Some("restart"))
        .owned(Some(&runtime2), Some(&boot2))
        .uncertain();
        let handles = Handles::open_writable(&store.selection, &store.binding, CURSOR).unwrap();
        history(&handles).gc_register(&uncertain).unwrap();
        handles.close();
        drop(handles);
        let error = compact_store(&store, 0x61).expect_err("uncertain holder must stay");
        assert!(
            error.contains("Unresolved")
                || error.contains("BusyOp")
                || error.contains("MountsActive"),
            "{:?}: uncertain holder refusal {error}",
            store.kind
        );
        // Release it explicitly as an operator would, then compaction works.
        let handles = Handles::open_writable(&store.selection, &store.binding, CURSOR).unwrap();
        history(&handles).gc_release(&uncertain.op_id).unwrap();
        handles.close();
        drop(handles);
        assert!(compact_store(&store, 0x62).is_ok());
        assert_eq!(read_file(&store, branch, "/seed"), b"seed\n");
    }
}
