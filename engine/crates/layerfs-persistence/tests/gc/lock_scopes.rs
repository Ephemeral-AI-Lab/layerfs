//! Scoped OS `flock` custody for GC intents: Branch/Project lifetimes,
//! pre-registered removal borrow, and unchanged legacy `gc_intent` verdicts.
#![cfg(any(target_os = "macos", target_os = "linux"))]

use crate::support;
use layerfs_history::error::HistoryError;
use layerfs_history::records::ForkRequest;
use layerfs_history::{
    records::{GcIntent, GcIntentKind, GcScopeKind, StackInitialization},
    BranchId, ForkSource, HistoryCatalog, HistoryCatalogConfig, LayerStackId,
};
use layerfs_persistence::{HistoryProvider, Lifetime};
use rusqlite::Connection;
use std::{fs, os::unix::fs::PermissionsExt, path::PathBuf};
use support::{branch_id, name, root, stack, Temp};

const CURSOR: [u8; 32] = [47; 32];
const BINDING: &[u8] = b"gc-lock-scopes";

fn make_catalog(temp: &Temp) -> HistoryProvider {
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

fn seed_project(history: &HistoryProvider) -> (LayerStackId, BranchId, BranchId) {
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
    let b1 = branch_id(1);
    let b2 = branch_id(2);
    history
        .fork(&ForkRequest {
            stack: stack(1),
            branch: b1,
            name: name("work"),
            source: ForkSource::Layer(history.layer_stack(stack(1)).unwrap().unwrap().head_layer),
        })
        .unwrap();
    history
        .fork(&ForkRequest {
            stack: stack(1),
            branch: b2,
            name: name("work2"),
            source: ForkSource::Layer(history.layer_stack(stack(1)).unwrap().unwrap().head_layer),
        })
        .unwrap();
    (stack(1), b1, b2)
}

fn mount_intent(stack: LayerStackId, branch: BranchId, tag: u8) -> GcIntent {
    GcIntent::shared(
        [tag; 16],
        GcIntentKind::Mount,
        GcScopeKind::Branch,
        branch.as_slice(),
    )
    .in_project(stack.as_slice())
    .named(Some("proj"), Some("work"))
    .owned(Some("pid:1@0"), Some(&format!("boot-scoped-{tag}")))
}

#[test]
fn scoped_guards_track_registration_release_and_exact_scope() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let temp = Temp::new("gc-lock-scopes");
    let path = temp.join("store.sqlite");
    let history = make_catalog(&temp);
    let (stack_id, b1, b2) = seed_project(&history);
    let store_s = Lifetime::store_shared(&path).unwrap();

    // Sibling Branch mounts: both register and both hold Branch S.
    let m1 = mount_intent(stack_id, b1, 1);
    let m2 = mount_intent(stack_id, b2, 2);
    history.gc_register(&m1).unwrap();
    history.gc_register(&m2).unwrap();
    assert!(matches!(
        store_s.branch(b1.as_slice(), false),
        Err(layerfs_persistence::LifetimeError::Busy)
    ));
    assert!(matches!(
        store_s.branch(b2.as_slice(), false),
        Err(layerfs_persistence::LifetimeError::Busy)
    ));

    // Releasing op1 drops op1's Branch flock while sibling op2's Branch flock stays.
    history.gc_release(&m1.op_id).unwrap();
    drop(store_s.branch(b1.as_slice(), false).unwrap());
    assert!(matches!(
        store_s.branch(b2.as_slice(), false),
        Err(layerfs_persistence::LifetimeError::Busy)
    ));
    history.gc_release(&m2.op_id).unwrap();
    drop(store_s.branch(b2.as_slice(), false).unwrap());

    // Project-scoped Init holds Project S until `gc_release`.
    let init = GcIntent::shared(
        [9; 16],
        GcIntentKind::Init,
        GcScopeKind::Project,
        stack_id.as_slice(),
    )
    .named(Some("proj"), None);
    history.gc_register(&init).unwrap();
    assert!(matches!(
        store_s.project(stack_id.as_slice(), false),
        Err(layerfs_persistence::LifetimeError::Busy)
    ));
    history.gc_release(&init.op_id).unwrap();
    drop(store_s.project(stack_id.as_slice(), false).unwrap());
    drop(store_s);
}

#[test]
fn pre_registered_removal_borrows_active_entry_without_self_contention() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let temp = Temp::new("gc-lock-removal-borrow");
    let path = temp.join("store.sqlite");
    let history = make_catalog(&temp);
    let (stack_id, b1, b2) = seed_project(&history);

    // Pre-register a Branch removal intent (`branch.remove`'s retire phase).
    let removal = GcIntent::operation(
        [21; 16],
        GcIntentKind::Removal,
        GcScopeKind::Branch,
        b1.as_slice(),
    )
    .in_project(stack_id.as_slice())
    .named(Some("proj"), Some("work"));
    history.gc_register(&removal).unwrap();

    // While pre-registered its Branch X flock is held.
    let s = Lifetime::store_shared(&path).unwrap();
    assert!(matches!(
        s.branch(b1.as_slice(), false),
        Err(layerfs_persistence::LifetimeError::Busy)
    ));
    drop(s);

    // Marker borrows its exact active entry rather than re-flocking X on another OFD.
    history.gc_remove_branch(b1, 1_000, &removal).unwrap();
    assert!(
        history.branch(b1).unwrap().is_none(),
        "Branch marked removed"
    );

    // Sibling Branch unaffected.
    let s = Lifetime::store_shared(&path).unwrap();
    drop(s.branch(b2.as_slice(), false).unwrap());

    history.gc_release(&removal.op_id).unwrap();
    let s = Lifetime::store_shared(&path).unwrap();
    drop(s.branch(b1.as_slice(), false).unwrap());
    drop(s);
}

#[test]
fn legacy_unmarked_rows_keep_admission_uncertain_and_done_verdicts() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let temp = Temp::new("gc-lock-legacy-rows");
    let path = temp.join("store.sqlite");
    let history = make_catalog(&temp);
    let (stack_id, b1, _b2) = seed_project(&history);

    // Insert legacy unmarked rows with raw SQL: they hold no OS flock at all.
    let legacy_op = [77u8; 16];
    {
        let c = Connection::open(&path).unwrap();
        c.execute(
            "INSERT INTO gc_intent(op_id,kind,scope_kind,scope_id,state,uncertain,updated_ms) \
             VALUES(?1,'mount','branch',?2,'live',0,10)",
            rusqlite::params![legacy_op.as_slice(), b1.as_slice()],
        )
        .unwrap();
        c.close().unwrap();
    }
    let removal = GcIntent::operation(
        [78; 16],
        GcIntentKind::Removal,
        GcScopeKind::Branch,
        b1.as_slice(),
    )
    .in_project(stack_id.as_slice());
    // Live legacy mount row refuses removal with MountsActive and holder details
    // even though no flock backs that row.
    match history.gc_remove_branch(b1, 1_100, &removal).unwrap_err() {
        HistoryError::MountsActive(state) => {
            assert_eq!(state.holders.len(), 1);
        }
        other => panic!("expected MountsActive from legacy unmarked row, got {other:?}"),
    }
    // Repair verbs on legacy rows behave as before.
    assert!(history.gc_mark_uncertain(&legacy_op).unwrap());
    assert!(history.gc_release_done(&legacy_op, "test:legacy").unwrap());
    assert!(
        !history.gc_release_done(&legacy_op, "test:legacy").unwrap(),
        "done row not retained twice"
    );
    let done = history.gc_done_intents(0, 10).unwrap();
    assert!(done.items.iter().any(|r| r.op_id == legacy_op));
    // With the live row retained as `done`, removal proceeds.
    history.gc_remove_branch(b1, 1_200, &removal).unwrap();
}

#[test]
fn unregistered_branch_removal_creates_child_lock_files() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let temp = Temp::new("gc-lock-unreg-branch-rem");
    let path = temp.join("store.sqlite");
    let history = make_catalog(&temp);
    let (stack_id, b1, _b2) = seed_project(&history);

    let b_lock = PathBuf::from(format!(
        "{}.branch-{}.lock",
        path.display(),
        layerfs_content::object::hex::hex(b1.as_slice())
    ));
    let s_lock = PathBuf::from(format!(
        "{}.project-{}.lock",
        path.display(),
        layerfs_content::object::hex::hex(stack_id.as_slice())
    ));
    assert!(!b_lock.exists() && !s_lock.exists());

    // No pre-creation probes: `removal_guard` itself must create both files.
    let b_rem = GcIntent::operation(
        [31; 16],
        GcIntentKind::Removal,
        GcScopeKind::Branch,
        b1.as_slice(),
    )
    .in_project(stack_id.as_slice())
    .named(None, None);
    history.gc_remove_branch(b1, 1_300, &b_rem).unwrap();
    assert!(history.branch(b1).unwrap().is_none());

    for p in [&b_lock, &s_lock] {
        let m = fs::symlink_metadata(p).expect("removal_guard created child lock side file");
        assert!(m.is_file() && !m.file_type().is_symlink() && m.len() == 0);
        assert_eq!(m.permissions().mode() & 0o777, 0o600);
    }
    let s = Lifetime::store_shared(&path).unwrap();
    drop(s.branch(b1.as_slice(), false).unwrap());
    drop(s.project(stack_id.as_slice(), false).unwrap());
}

#[test]
fn unregistered_project_delete_creates_child_lock_file() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let temp = Temp::new("gc-lock-unreg-proj-del");
    let path = temp.join("store.sqlite");
    let history = make_catalog(&temp);
    seed_project(&history);
    let stack2 = stack(2);
    history
        .initialize_layerstack(&StackInitialization {
            logical: 2,
            stack: stack2,
            name: name("proj2"),
            scope: root(210),
            profile: root(211),
            genesis_root: root(2),
        })
        .unwrap();

    let p2_lock = PathBuf::from(format!(
        "{}.project-{}.lock",
        path.display(),
        layerfs_content::object::hex::hex(stack2.as_slice())
    ));
    assert!(!p2_lock.exists());

    // No pre-creation probes: delete_stack's `removal_guard` creates it.
    let p_rem = GcIntent::operation(
        [32; 16],
        GcIntentKind::Removal,
        GcScopeKind::Project,
        stack2.as_slice(),
    )
    .named(None, None);
    history.gc_delete_stack(stack2, 1_400, &p_rem).unwrap();

    let m = fs::symlink_metadata(&p2_lock)
        .expect("delete_stack removal_guard created Project side file");
    assert!(m.is_file() && !m.file_type().is_symlink() && m.len() == 0);
    assert_eq!(m.permissions().mode() & 0o777, 0o600);
    let s = Lifetime::store_shared(&path).unwrap();
    drop(s.project(stack2.as_slice(), false).unwrap());
}

#[test]
fn orphan_locks_release_child_fds_after_committed_cleanup() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    use layerfs_persistence::LifetimeError;

    let temp = Temp::new("gc-orphan-child-locks");
    let path = temp.join("store.sqlite");
    let history = make_catalog(&temp);
    let (stack_id, b1, b2) = seed_project(&history);
    let m1 = mount_intent(stack_id, b1, 41);
    let m2 = mount_intent(stack_id, b2, 42);
    history.gc_register(&m1).unwrap();
    history.gc_register(&m2).unwrap();

    // Refuse SQL release with Busy via raw SQLite write lock (orphans queued).
    let other = Connection::open(&path).unwrap();
    other.busy_timeout(std::time::Duration::ZERO).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    assert_eq!(history.gc_release(&m1.op_id), Err(HistoryError::Busy));
    assert_eq!(history.gc_release(&m2.op_id), Err(HistoryError::Busy));
    other.execute_batch("ROLLBACK").unwrap();
    drop(other);

    let s = Lifetime::store_shared(&path).unwrap();
    assert!(matches!(
        s.branch(b1.as_slice(), false),
        Err(LifetimeError::Busy)
    ));
    assert!(matches!(
        s.branch(b2.as_slice(), false),
        Err(LifetimeError::Busy)
    ));

    // A rolled-back write restores orphans and must not retire their flocks.
    let missing_rem = GcIntent::operation(
        [43; 16],
        GcIntentKind::Removal,
        GcScopeKind::Branch,
        branch_id(9).as_slice(),
    )
    .in_project(stack_id.as_slice())
    .named(None, None);
    assert!(history
        .gc_remove_branch(branch_id(9), 1_000, &missing_rem)
        .is_err());
    assert!(matches!(
        s.branch(b1.as_slice(), false),
        Err(LifetimeError::Busy)
    ));
    assert!(matches!(
        s.branch(b2.as_slice(), false),
        Err(LifetimeError::Busy)
    ));

    // A committed history write deletes both orphan SQL rows and retires their
    // ActiveLocks child guards while this `HistoryProvider` remains alive.
    history
        .initialize_layerstack(&StackInitialization {
            logical: 3,
            stack: stack(3),
            name: name("proj3"),
            scope: root(230),
            profile: root(231),
            genesis_root: root(3),
        })
        .unwrap();
    assert!(history
        .gc_intents(GcScopeKind::Branch, b1.as_slice())
        .unwrap()
        .is_empty());
    assert!(history
        .gc_intents(GcScopeKind::Branch, b2.as_slice())
        .unwrap()
        .is_empty());
    drop(s.branch(b1.as_slice(), false).unwrap());
    drop(s.branch(b2.as_slice(), false).unwrap());
    assert!(
        history.branch(b1).unwrap().is_some(),
        "provider still alive"
    );
    drop(s);
    drop(history);
}

fn force_busy_release(history: &HistoryProvider, path: &std::path::Path, op_id: &[u8; 16]) {
    let other = Connection::open(path).unwrap();
    other.busy_timeout(std::time::Duration::ZERO).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    assert_eq!(history.gc_release(op_id), Err(HistoryError::Busy));
    other.execute_batch("ROLLBACK").unwrap();
    drop(other);
}

fn assert_branch_x_busy(s: &Lifetime, branch: BranchId, expect_busy: bool) {
    let got = s.branch(branch.as_slice(), false);
    match (expect_busy, got) {
        (true, Err(layerfs_persistence::LifetimeError::Busy)) => {}
        (false, Ok(g)) => drop(g),
        (true, other) => panic!("expected Branch X Busy, got {other:?}"),
        (false, Err(e)) => panic!("expected Branch X lockable, got {e:?}"),
    }
}

#[test]
fn same_op_reregistration_after_busy_release_keeps_child_locks() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    use layerfs_persistence::LifetimeError;

    // Case A: old entry lived in ActiveLocks when release went Busy.
    {
        let temp = Temp::new("gc-reop-active");
        let path = temp.join("store.sqlite");
        let history = make_catalog(&temp);
        let (stack_id, b1, b2) = seed_project(&history);
        let m1 = mount_intent(stack_id, b1, 61);
        history.gc_register(&m1).unwrap();
        force_busy_release(&history, &path, &m1.op_id);

        // Same op_id registers again on the next write and commits.
        history.gc_register(&m1).unwrap();
        let rows = history
            .gc_intents(GcScopeKind::Branch, b1.as_slice())
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].op_id, m1.op_id);

        // Live child lock of the re-registration must still be held: Branch X refuses Busy.
        let s = Lifetime::store_shared(&path).unwrap();
        assert!(matches!(
            s.branch(b1.as_slice(), false),
            Err(LifetimeError::Busy)
        ));
        // Sibling Branch b2 is untouched and lockable X.
        assert_branch_x_busy(&s, b2, false);

        // Releasing for real after cleanup drops the held child lock and closes its fds.
        history.gc_release(&m1.op_id).unwrap();
        assert_branch_x_busy(&s, b1, false);
        drop(s);
        drop(history);
    }

    // Case B: old registration had fallen back to SQL (no ActiveLocks entry).
    {
        let temp = Temp::new("gc-reop-sql-fallback");
        let path = temp.join("store.sqlite");
        let history = make_catalog(&temp);
        let (stack_id, b1, _b2) = seed_project(&history);
        let s = Lifetime::store_shared(&path).unwrap();
        // External X on b1 child side file forces child `Busy` fallback at registration.
        let blocker = s.branch(b1.as_slice(), false).unwrap();
        let m1 = mount_intent(stack_id, b1, 62);
        history.gc_register(&m1).unwrap();
        assert_branch_x_busy(&s, b1, true); // blocker holds X
        drop(blocker);
        assert_branch_x_busy(&s, b1, false); // fallback registered no child flock

        force_busy_release(&history, &path, &m1.op_id);
        // Next write re-registers same op_id while child locks are now free:
        // new child guards land in ActiveLocks and must survive COMMIT retirement.
        history.gc_register(&m1).unwrap();
        assert_eq!(
            history
                .gc_intents(GcScopeKind::Branch, b1.as_slice())
                .unwrap()
                .len(),
            1
        );
        assert_branch_x_busy(&s, b1, true);
        history.gc_release(&m1.op_id).unwrap();
        assert_branch_x_busy(&s, b1, false);
        drop(s);
        drop(history);
    }

    // Edge: old orphan holds an exclusive child lock; re-register's child acquire gets Busy
    // -> SQL fallback -> commit -> release_orphan cleans old orphan entry and closes its fds.
    {
        let temp = Temp::new("gc-reop-x-orphan");
        let path = temp.join("store.sqlite");
        let history = make_catalog(&temp);
        let (stack_id, b1, _b2) = seed_project(&history);
        let rem = GcIntent::operation(
            [63u8; 16],
            GcIntentKind::Removal,
            GcScopeKind::Branch,
            b1.as_slice(),
        )
        .in_project(stack_id.as_slice())
        .named(Some("proj"), Some("work"));
        history.gc_register(&rem).unwrap();
        force_busy_release(&history, &path, &rem.op_id);

        let s = Lifetime::store_shared(&path).unwrap();
        // Exclusive X child guard held by old orphan refuses any Branch X probe right now.
        assert_branch_x_busy(&s, b1, true);
        // Re-register different scope under same op_id? Use a Removal on same b1:
        // acquire_guards X meets old X on another OFD -> Busy -> SQL fallback -> commit -> release_orphan.
        history.gc_register(&rem).unwrap();
        // Old orphan's child fds were closed (no leaked X guard in ActiveLocks): Branch X probe acquires once SQL row is released or removed.
        // SQL row of `rem` is live again -> explicit gc_release retires it cleanly (no leaked entry).
        history.gc_release(&rem.op_id).unwrap();
        assert_branch_x_busy(&s, b1, false);
        drop(s);
        drop(history);
    }
}

#[test]
fn same_op_reregistration_rollback_restores_old_orphan_until_commit() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    use layerfs_persistence::LifetimeError;

    let temp = Temp::new("gc-reop-rollback");
    let path = temp.join("store.sqlite");
    let history = make_catalog(&temp);
    let (stack_id, b1, _b2) = seed_project(&history);
    let m1 = mount_intent(stack_id, b1, 64);
    history.gc_register(&m1).unwrap();
    force_busy_release(&history, &path, &m1.op_id);

    // First commit a same-op re-registration so this test also pins the commit
    // custody fix on heads where ActiveLocks replace is missing (R3 red here).
    history.gc_register(&m1).unwrap();
    let s = Lifetime::store_shared(&path).unwrap();
    assert!(matches!(
        s.branch(b1.as_slice(), false),
        Err(LifetimeError::Busy)
    ));

    // Make that re-registered live entry a Busy orphan once more.
    force_busy_release(&history, &path, &m1.op_id);
    assert_branch_x_busy(&s, b1, true);

    // Same op_id re-registration that rolls back inside SQL validation (Branch absent
    // -> `admit_ran` stays false, so failure sweep does not run).
    let ghost_branch = branch_id(99);
    let mut retry = mount_intent(stack_id, ghost_branch, 64);
    retry.op_id = m1.op_id;
    assert!(history.gc_register(&retry).is_err());
    assert_branch_x_busy(&s, b1, true); // previous orphan entry and its b1 lock restored

    // A later committed write deletes the orphan SQL row and retires the restored guard.
    history
        .initialize_layerstack(&StackInitialization {
            logical: 4,
            stack: stack(4),
            name: name("proj4"),
            scope: root(240),
            profile: root(241),
            genesis_root: root(4),
        })
        .unwrap();
    assert_branch_x_busy(&s, b1, false);
    assert!(history
        .gc_intents(GcScopeKind::Branch, b1.as_slice())
        .unwrap()
        .is_empty());
    drop(s);
    drop(history);
}

#[test]
fn same_op_reregistration_conflict_rollback_sweep_leaves_no_orphan_guard_leak() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let temp = Temp::new("gc-reop-sweep");
    let path = temp.join("store.sqlite");
    let history = make_catalog(&temp);
    let (stack_id, b1, _b2) = seed_project(&history);
    let m1 = mount_intent(stack_id, b1, 65);
    history.gc_register(&m1).unwrap();
    force_busy_release(&history, &path, &m1.op_id);

    // Raw legacy removal row (no OS flock) conflicts with Mount admission after validate_scope
    // (admit_ran=true), so failure sweep runs its own committing write.
    let conflict_op = [66u8; 16];
    {
        let c = Connection::open(&path).unwrap();
        c.execute(
            "INSERT INTO gc_intent(op_id,kind,scope_kind,scope_id,state,uncertain,updated_ms) \
             VALUES(?1,?2,'branch',?3,'live',0,10)",
            rusqlite::params![
                conflict_op.as_slice(),
                GcIntentKind::Removal.as_str(),
                b1.as_slice()
            ],
        )
        .unwrap();
        c.close().unwrap();
    }
    assert!(history.gc_register(&m1).is_err());
    {
        let c = Connection::open(&path).unwrap();
        c.execute(
            "DELETE FROM gc_intent WHERE op_id = ?1",
            [conflict_op.as_slice()],
        )
        .unwrap();
        c.close().unwrap();
    }
    // Once SQL cleanup has committed, no stale child guard may remain for that op.
    // (An explicit release of m1 is a committed write too; use an unrelated write.)
    history
        .initialize_layerstack(&StackInitialization {
            logical: 5,
            stack: stack(5),
            name: name("proj5"),
            scope: root(250),
            profile: root(251),
            genesis_root: root(5),
        })
        .unwrap();
    let s = Lifetime::store_shared(&path).unwrap();
    assert_branch_x_busy(&s, b1, false);
    drop(s);
    drop(history);
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const CHILD_ROLE_ENV: &str = "LFS_PR4A_R5_S2_ROLE";
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const TEST_S2_1: &str = "lock_scopes::busy_orphan_release_marks_token_orphan_before_publishing_id";
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const TEST_S2_2: &str =
    "lock_scopes::same_op_rollback_after_concurrent_orphan_cleanup_does_not_resurrect";
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const TEST_S2_TURNOVER: &str =
    "lock_scopes::stale_busy_release_after_same_op_turnover_does_not_delete_new_generation";
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const TEST_SQL_ORPHAN: &str =
    "lock_scopes::sql_only_stale_busy_release_after_guarded_turnover_does_not_strand_locks";
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const TEST_SQL_TAIL: &str =
    "lock_scopes::successful_sql_only_release_tail_does_not_remove_new_generation_locks";

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod r5_ptrace {
    use super::*;
    use nix::libc;
    use std::{
        io::{self, BufRead, Write},
        os::unix::{io::RawFd, net::UnixStream},
        process::{Child, Command, Stdio},
        time::{Duration, Instant},
    };

    fn ptrace_call(req: libc::c_uint, pid: i32, addr: usize, data: usize) -> libc::c_long {
        // SAFETY: caller passes a valid ptrace request for our traced child thread
        // and data/addr arguments matching that request's ABI.
        unsafe {
            libc::ptrace(
                req,
                pid as libc::pid_t,
                addr as *mut libc::c_void,
                data as *mut libc::c_void,
            )
        }
    }

    fn wait_one(tid: i32) -> libc::c_int {
        let mut status = 0;
        // SAFETY: `tid` is our own ptrace-attached thread and `status` is valid stack memory.
        let w = unsafe { libc::waitpid(tid, &mut status, libc::__WALL) };
        assert!(
            w > 0,
            "waitpid({tid}) failed: {}",
            io::Error::last_os_error()
        );
        status
    }

    fn fd_write_line(fd: RawFd, msg: &str) {
        let mut buf = msg.as_bytes().to_vec();
        buf.push(b'\n');
        // SAFETY: `buf` is a valid contiguous slice for `write` on our socket fd.
        let n = unsafe { libc::write(fd, buf.as_ptr().cast(), buf.len()) };
        assert_eq!(n as usize, buf.len(), "fd write line {msg}");
    }

    fn fd_read_line(fd: RawFd) -> String {
        let mut out = Vec::new();
        loop {
            let mut b = [0u8; 1];
            // SAFETY: `b` is a valid 1-byte stack buffer for `read` on our socket fd.
            let n = unsafe { libc::read(fd, b.as_mut_ptr().cast(), 1) };
            assert!(n > 0, "fd read ended or timed out after {out:?}: {n}");
            if b[0] == b'\n' {
                return String::from_utf8(out).expect("utf8 line");
            }
            out.push(b[0]);
            assert!(out.len() < 4096, "line too long");
        }
    }

    struct ChildGuard {
        child: Option<Child>,
        tid: i32,
    }

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let Some(mut child) = self.child.take() else {
                return;
            };
            if child.try_wait().ok().flatten().is_some() {
                return;
            }
            let _ = child.kill();
            ptrace_call(libc::PTRACE_KILL, self.tid, 0, 0);
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                let mut st = 0;
                // SAFETY: non-blocking bounded reap of our tracee tid on valid stack status.
                unsafe { libc::waitpid(self.tid, &mut st, libc::__WALL | libc::WNOHANG) };
                if child.try_wait().ok().flatten().is_some() {
                    return;
                }
                if Instant::now() >= deadline {
                    return;
                }
                std::thread::yield_now();
            }
        }
    }

    struct Session {
        guard: ChildGuard,
        tid: i32,
        lines: io::BufReader<UnixStream>,
        sock: UnixStream,
    }

    fn child_trace_start() {
        // SAFETY: gettid and raise(SIGSTOP) act on the calling test thread; parent traces us.
        let tid = unsafe { libc::syscall(libc::SYS_gettid) } as i32;
        fd_write_line(0, &tid.to_string());
        assert_eq!(
            ptrace_call(libc::PTRACE_TRACEME, 0, 0, 0),
            0,
            "PTRACE_TRACEME"
        );
        unsafe { libc::raise(libc::SIGSTOP) };
    }

    fn spawn_session(test_full_name: &str, role: &str) -> Session {
        let (parent_sock, child_sock) = UnixStream::pair().unwrap();
        parent_sock
            .set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        child_sock
            .set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        let child_fd: std::os::fd::OwnedFd = child_sock.into();
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test_full_name, "--nocapture", "--test-threads=1"])
            .env(CHILD_ROLE_ENV, role)
            .stdin(Stdio::from(child_fd))
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let sock = parent_sock.try_clone().unwrap();
        let mut lines = io::BufReader::new(parent_sock);
        let mut line = String::new();
        lines.read_line(&mut line).unwrap();
        let tid: i32 = line.trim().parse().expect("child tid line");
        let guard = ChildGuard {
            child: Some(child),
            tid,
        };
        let status = wait_one(tid);
        assert!(libc::WIFSTOPPED(status) && libc::WSTOPSIG(status) == libc::SIGSTOP);
        assert_eq!(
            ptrace_call(
                libc::PTRACE_SETOPTIONS,
                tid,
                0,
                libc::PTRACE_O_TRACESYSGOOD as usize,
            ),
            0
        );
        Session {
            guard,
            tid,
            lines,
            sock,
        }
    }

    impl Session {
        fn cont(&self, sig: i32) {
            ptrace_call(libc::PTRACE_CONT, self.tid, 0, sig as usize);
        }

        fn cont_to_sig(&self, want_sig: i32) {
            self.cont(0);
            let status = wait_one(self.tid);
            assert!(
                libc::WIFSTOPPED(status) && libc::WSTOPSIG(status) == want_sig,
                "expected stop signal {want_sig}, status={status:#x}"
            );
        }

        fn send(&self, msg: &str) {
            (&self.sock)
                .write_all(format!("{msg}\n").as_bytes())
                .expect("send to child");
        }

        fn recv(&mut self) -> String {
            let mut line = String::new();
            let n = self.lines.read_line(&mut line).expect("child line read");
            assert!(n > 0, "child closed channel while waiting for line");
            line.trim_end().to_owned()
        }

        fn reap_traced(mut self) {
            loop {
                let status = wait_one(self.tid);
                if libc::WIFEXITED(status) || libc::WIFSIGNALED(status) {
                    break;
                }
                assert!(libc::WIFSTOPPED(status));
                let sig = libc::WSTOPSIG(status);
                let pass = if sig == libc::SIGTRAP { 0 } else { sig };
                ptrace_call(libc::PTRACE_CONT, self.tid, 0, pass as usize);
            }
            let status = self.guard.child.as_mut().unwrap().wait().unwrap();
            assert!(status.success(), "child exited non-zero: {status}");
            self.guard.child = None;
        }
    }

    fn init_stack(tag: u8) -> StackInitialization {
        StackInitialization {
            logical: u64::from(tag),
            stack: stack(tag),
            name: name(&format!("proj{tag}")),
            scope: root(100 + tag),
            profile: root(150 + tag),
            genesis_root: root(tag.wrapping_add(50)),
        }
    }

    fn check_cleaned_and_branch_x_lockable(
        path: &std::path::Path,
        history: &HistoryProvider,
        b1: BranchId,
        op_id: &[u8; 16],
    ) {
        assert!(history
            .gc_intents(GcScopeKind::Branch, b1.as_slice())
            .unwrap()
            .is_empty());
        let c = Connection::open(path).unwrap();
        let n: i64 = c
            .query_row(
                "SELECT count(*) FROM gc_intent WHERE op_id = ?1",
                [op_id.as_slice()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 0, "orphan SQL row still present");
        drop(c);
        let s = Lifetime::store_shared(path).unwrap();
        assert_branch_x_busy(&s, b1, false);
        drop(s);
        assert!(
            history.branch(b1).unwrap().is_some(),
            "provider still alive"
        );
    }

    fn symbol_runtime_addr(child_pid: u32, kind: &str) -> u64 {
        let data = std::fs::read("/proc/self/exe").unwrap();
        let u16_at = |o: usize| u16::from_le_bytes(data[o..o + 2].try_into().unwrap());
        let u32_at = |o: usize| u32::from_le_bytes(data[o..o + 4].try_into().unwrap());
        let u64_at = |o: usize| u64::from_le_bytes(data[o..o + 8].try_into().unwrap());
        let phoff = u64_at(0x20) as usize;
        let phentsize = u16_at(0x36) as usize;
        let phnum = u16_at(0x38) as usize;
        let mut seg_vaddr = None;
        for i in 0..phnum {
            let p = phoff + i * phentsize;
            if u32_at(p) == 1 && u64_at(p + 8) == 0 {
                seg_vaddr = Some(u64_at(p + 16));
                break;
            }
        }
        let seg_vaddr = seg_vaddr.expect("PT_LOAD offset 0 segment");
        let shoff = u64_at(0x28) as usize;
        let shentsize = u16_at(0x3a) as usize;
        let shnum = u16_at(0x3c) as usize;
        let mut found = None;
        for i in 0..shnum {
            let s = shoff + i * shentsize;
            if u32_at(s + 4) != 2 {
                continue;
            }
            let sym_off = u64_at(s + 24) as usize;
            let sym_size = u64_at(s + 32) as usize;
            let str_sec = shoff + (u32_at(s + 40) as usize) * shentsize;
            let str_off = u64_at(str_sec + 24) as usize;
            let str_size = u64_at(str_sec + 32) as usize;
            let entsize = u64_at(s + 56) as usize;
            let mut k = 0;
            while k + 24 <= sym_size {
                let e = sym_off + k;
                k += entsize;
                if u16_at(e + 6) == 0 || data[e + 4] & 0xf != 2 {
                    continue;
                }
                let st_name = u32_at(e) as usize;
                if st_name >= str_size {
                    continue;
                }
                let start = str_off + st_name;
                let mut end = start;
                while end < str_off + str_size && data[end] != 0 {
                    end += 1;
                }
                let sym_name = std::str::from_utf8(&data[start..end]).unwrap_or("");
                let hit = if kind == "mark_orphan_and_push" {
                    sym_name.contains("mark_orphan") && sym_name.contains("admission")
                } else if kind == "sqlite_release" {
                    sym_name.contains("admission6sqlite7release")
                } else {
                    sym_name.contains("Admission5enter")
                        || (sym_name.contains("admission") && sym_name.contains("5enter"))
                };
                if hit {
                    let val = u64_at(e + 8);
                    assert!(val != 0 && u64_at(e + 16) > 0, "bad symbol {sym_name}");
                    assert!(found.is_none(), "multiple candidate symbols for {kind}");
                    found = Some(val);
                }
            }
        }
        let st_value = found.expect("target function symbol present in test binary .symtab");

        let exe = std::fs::read_link(format!("/proc/{child_pid}/exe")).unwrap();
        let maps = std::fs::read_to_string(format!("/proc/{child_pid}/maps")).unwrap();
        for ln in maps.lines() {
            let parts: Vec<&str> = ln.split_whitespace().collect();
            if parts.len() >= 6 && parts[2] == "00000000" && parts[5] == exe.to_string_lossy() {
                let base = u64::from_str_radix(parts[0].split('-').next().unwrap(), 16).unwrap();
                return base - seg_vaddr + st_value;
            }
        }
        panic!("no offset-0 mapping for {exe:?} in /proc/{child_pid}/maps");
    }

    fn read_word(tid: i32, addr: u64) -> libc::c_long {
        // SAFETY: `__errno_location` returns a valid thread-local errno pointer.
        unsafe { *libc::__errno_location() = 0 };
        let r = ptrace_call(libc::PTRACE_PEEKTEXT, tid, addr as usize, 0);
        // SAFETY: reading this thread's errno slot after `ptrace`.
        let err = unsafe { *libc::__errno_location() };
        assert_eq!(err, 0, "PTRACE_PEEKTEXT failed: {r}");
        r
    }

    fn write_word(tid: i32, addr: u64, word: libc::c_long) {
        let r = ptrace_call(libc::PTRACE_POKETEXT, tid, addr as usize, word as usize);
        assert_eq!(
            r,
            0,
            "PTRACE_POKETEXT failed: {}",
            io::Error::last_os_error()
        );
    }

    fn regs_of(tid: i32) -> libc::user_regs_struct {
        // SAFETY: user_regs_struct is plain-old-data zero-initializable and filled by GETREGS.
        let mut regs: libc::user_regs_struct = unsafe { std::mem::zeroed() };
        let p = (&mut regs as *mut libc::user_regs_struct) as usize;
        assert_eq!(ptrace_call(libc::PTRACE_GETREGS, tid, 0, p), 0);
        regs
    }

    fn stop_at_breakpoint(sess: &Session, bp_addr: u64) {
        let orig_word = read_word(sess.tid, bp_addr);
        assert_ne!(orig_word & 0xff, 0xcc);
        write_word(sess.tid, bp_addr, (orig_word & !0xff) | 0xcc);
        sess.cont(0);
        loop {
            let st = wait_one(sess.tid);
            assert!(
                libc::WIFSTOPPED(st),
                "child exited before breakpoint: {st:#x}"
            );
            assert_eq!(
                libc::WSTOPSIG(st),
                libc::SIGTRAP,
                "expected breakpoint SIGTRAP"
            );
            if regs_of(sess.tid).rip == bp_addr + 1 {
                break;
            }
        }
        write_word(sess.tid, bp_addr, orig_word);
        let mut regs = regs_of(sess.tid);
        regs.rip = bp_addr;
        put_regs(sess.tid, &regs);
    }

    fn put_regs(tid: i32, regs: &libc::user_regs_struct) {
        let p = (regs as *const libc::user_regs_struct) as usize;
        assert_eq!(ptrace_call(libc::PTRACE_SETREGS, tid, 0, p), 0);
    }

    pub(super) fn s2_1_child() {
        child_trace_start();
        let temp = Temp::new("gc-s2-1-orphan-order");
        let path = temp.join("store.sqlite");
        let history = make_catalog(&temp);
        let (stack_id, b1, _b2) = seed_project(&history);
        let m1 = mount_intent(stack_id, b1, 71);
        history.gc_register(&m1).unwrap();

        let other = Connection::open(&path).unwrap();
        other.busy_timeout(Duration::ZERO).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();

        let history_b = history.held_by(None);
        let b_handle = std::thread::spawn(move || loop {
            let cmd = fd_read_line(0);
            if cmd == "clean1" {
                other.execute_batch("ROLLBACK").unwrap();
                history_b.initialize_layerstack(&init_stack(30)).unwrap();
                fd_write_line(0, "clean1-ok");
            } else if cmd == "quit" {
                return;
            } else {
                panic!("unexpected B command: {cmd:?}");
            }
        });

        // SAFETY: raises SIGSTOP on this ptraced test thread; parent resumes with signal 0.
        unsafe { libc::raise(libc::SIGSTOP) };
        let rel = history.gc_release(&m1.op_id);
        assert_eq!(rel, Err(HistoryError::Busy));
        history.initialize_layerstack(&init_stack(31)).unwrap();
        check_cleaned_and_branch_x_lockable(&path, &history, b1, &m1.op_id);
        fd_write_line(0, "child-done");
        b_handle.join().unwrap();
    }

    pub(super) fn s2_1_parent() {
        let mut sess = spawn_session(TEST_S2_1, "s2_1");
        let child_pid = sess.guard.child.as_ref().unwrap().id();
        sess.cont_to_sig(libc::SIGSTOP);
        let mark_addr = symbol_runtime_addr(child_pid, "mark_orphan_and_push");
        stop_at_breakpoint(&sess, mark_addr);
        sess.send("clean1");
        assert_eq!(sess.recv(), "clean1-ok");
        sess.cont(0);
        assert_eq!(sess.recv(), "child-done");
        sess.send("quit");
        sess.reap_traced();
    }

    pub(super) fn s2_2_child() {
        child_trace_start();
        let temp = Temp::new("gc-s2-2-rollback-race");
        let path = temp.join("store.sqlite");
        let history = make_catalog(&temp);
        let (stack_id, b1, _b2) = seed_project(&history);
        let m1 = mount_intent(stack_id, b1, 72);
        history.gc_register(&m1).unwrap();
        force_busy_release(&history, &path, &m1.op_id);

        let history_b = history.held_by(None);
        let b_handle = std::thread::spawn(move || loop {
            let cmd = fd_read_line(0);
            if cmd == "commit-b" {
                history_b.initialize_layerstack(&init_stack(32)).unwrap();
                fd_write_line(0, "commit-b-ok");
            } else if cmd == "quit" {
                return;
            } else {
                panic!("unexpected B command: {cmd:?}");
            }
        });

        // SAFETY: raises SIGSTOP on this ptraced test thread; parent resumes with signal 0.
        unsafe { libc::raise(libc::SIGSTOP) };
        let ghost_branch = branch_id(99);
        let mut retry = mount_intent(stack_id, ghost_branch, 72);
        retry.op_id = m1.op_id;
        let reg = history.gc_register(&retry);
        assert!(reg.is_err(), "missing ghost Branch registration must fail");
        check_cleaned_and_branch_x_lockable(&path, &history, b1, &m1.op_id);
        fd_write_line(0, "child-done");
        b_handle.join().unwrap();
    }

    pub(super) fn s2_2_parent() {
        let mut sess = spawn_session(TEST_S2_2, "s2_2");
        let child_pid = sess.guard.child.as_ref().unwrap().id();
        sess.cont_to_sig(libc::SIGSTOP);
        // Stop A at `Admission::enter` entry inside `provider.write` (`run_decided`), after
        // `register_guard` replaced the map entry but before A takes any turn, lane or `orphans` lock.
        let enter_addr = symbol_runtime_addr(child_pid, "Admission5enter");
        stop_at_breakpoint(&sess, enter_addr);
        sess.send("commit-b");
        assert_eq!(sess.recv(), "commit-b-ok");
        sess.cont(0);
        assert_eq!(sess.recv(), "child-done");
        sess.send("quit");
        sess.reap_traced();
    }

    pub(super) fn turnover_child() {
        child_trace_start();
        let temp = Temp::new("gc-s2-turnover-race");
        let path = temp.join("store.sqlite");
        let history = make_catalog(&temp);
        let (stack_id, b1, _b2) = seed_project(&history);
        let m1 = mount_intent(stack_id, b1, 73);
        let op_id = m1.op_id;
        history.gc_register(&m1).unwrap();

        let other = Connection::open(&path).unwrap();
        other.busy_timeout(Duration::ZERO).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();

        let (turn_tx, turn_rx) = std::sync::mpsc::channel();
        let (write_tx, write_rx) = std::sync::mpsc::channel();
        let (rel_tx, rel_rx) = std::sync::mpsc::channel();

        let history_b = history.held_by(None);
        let b_handle = std::thread::spawn(move || loop {
            let cmd = fd_read_line(0);
            if cmd == "turnover" {
                other.execute_batch("ROLLBACK").unwrap();
                history_b.gc_release(&op_id).unwrap();
                history_b
                    .gc_register(&mount_intent(stack_id, b1, 73))
                    .unwrap();
                turn_tx.send(()).unwrap();
                fd_write_line(0, "turnover-ok");
            } else if cmd == "unrelated" {
                history_b.initialize_layerstack(&init_stack(34)).unwrap();
                write_tx.send(()).unwrap();
                fd_write_line(0, "write-ok");
            } else if cmd == "release-new" {
                history_b.gc_release(&op_id).unwrap();
                rel_tx.send(()).unwrap();
                fd_write_line(0, "release-ok");
            } else if cmd == "quit" {
                return;
            } else {
                panic!("unexpected B command: {cmd:?}");
            }
        });

        // SAFETY: raises SIGSTOP on this ptraced test thread; parent resumes with signal 0.
        unsafe { libc::raise(libc::SIGSTOP) };
        let rel = history.gc_release(&op_id);
        assert_eq!(rel, Err(HistoryError::Busy));
        turn_rx
            .recv_timeout(Duration::from_secs(20))
            .expect("B turnover finished before A resumed");

        fd_write_line(0, "a-released");
        write_rx
            .recv_timeout(Duration::from_secs(20))
            .expect("B unrelated committed write finished");

        let c = Connection::open(&path).unwrap();
        let n: i64 = c
            .query_row(
                "SELECT count(*) FROM gc_intent WHERE op_id = ?1",
                [op_id.as_slice()],
                |r| r.get(0),
            )
            .unwrap();
        drop(c);
        let s = Lifetime::store_shared(&path).unwrap();
        let probe = s.branch(b1.as_slice(), false);
        let x_still_busy = matches!(probe, Err(layerfs_persistence::LifetimeError::Busy));
        drop(probe);
        assert!(
            n == 1 && x_still_busy,
            "stale Busy release cleanup touched new generation: row_count={n} (want 1), branch_x_still_busy={x_still_busy} (want true)"
        );
        assert_eq!(
            history
                .gc_intents(GcScopeKind::Branch, b1.as_slice())
                .unwrap()
                .len(),
            1,
            "T2 gc_intents row still present"
        );

        fd_write_line(0, "go-release");
        rel_rx
            .recv_timeout(Duration::from_secs(20))
            .expect("B explicit release of new generation finished");
        assert!(history
            .gc_intents(GcScopeKind::Branch, b1.as_slice())
            .unwrap()
            .is_empty());
        assert_branch_x_busy(&s, b1, false);
        drop(s);
        assert!(
            history.branch(b1).unwrap().is_some(),
            "provider still alive"
        );
        fd_write_line(0, "child-done");
        b_handle.join().unwrap();
    }

    pub(super) fn turnover_parent() {
        let mut sess = spawn_session(TEST_S2_TURNOVER, "turnover");
        let child_pid = sess.guard.child.as_ref().unwrap().id();
        sess.cont_to_sig(libc::SIGSTOP);
        // Entry of `mark_orphan_and_push` on R7 (`mark_orphan` on R6 `src/`): inside
        // `authority::release`'s `inspect_err` after `provider.write` returned `Busy`,
        // strictly before any `orphans` push. A holds no turn, lane or `orphans` lock.
        let mark_addr = symbol_runtime_addr(child_pid, "mark_orphan_and_push");
        stop_at_breakpoint(&sess, mark_addr);
        sess.send("turnover");
        assert_eq!(sess.recv(), "turnover-ok");
        sess.cont(0);
        assert_eq!(sess.recv(), "a-released");
        sess.send("unrelated");
        assert_eq!(sess.recv(), "write-ok");
        assert_eq!(sess.recv(), "go-release");
        sess.send("release-new");
        assert_eq!(sess.recv(), "release-ok");
        assert_eq!(sess.recv(), "child-done");
        sess.send("quit");
        sess.reap_traced();
    }
    fn register_sql_only_mount(
        history: &HistoryProvider,
        path: &std::path::Path,
        stack_id: LayerStackId,
        b1: BranchId,
        tag: u8,
    ) -> GcIntent {
        let ext = Lifetime::store_shared(path).unwrap();
        let ext_bx = ext.branch(b1.as_slice(), false).unwrap();
        let m = mount_intent(stack_id, b1, tag);
        history.gc_register(&m).unwrap();
        assert_eq!(
            history
                .gc_intents(GcScopeKind::Branch, b1.as_slice())
                .unwrap()
                .len(),
            1,
            "legacy SQL row registered without gc_locks entry"
        );
        drop(ext_bx);
        drop(ext);
        assert_branch_x_busy(&Lifetime::store_shared(path).unwrap(), b1, false);
        m
    }

    fn row_count_by_op(path: &std::path::Path, op_id: &[u8; 16]) -> i64 {
        let c = Connection::open(path).unwrap();
        c.query_row(
            "SELECT count(*) FROM gc_intent WHERE op_id = ?1",
            [op_id.as_slice()],
            |r| r.get(0),
        )
        .unwrap()
    }

    pub(super) fn sql_orphan_turnover_child() {
        child_trace_start();
        let temp = Temp::new("gc-sql-orphan-turnover");
        let path = temp.join("store.sqlite");
        let history = make_catalog(&temp);
        let (stack_id, b1, _b2) = seed_project(&history);
        let m_sql = register_sql_only_mount(&history, &path, stack_id, b1, 81);
        let op_id = m_sql.op_id;

        let other = Connection::open(&path).unwrap();
        other.busy_timeout(Duration::ZERO).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();

        let (turn_tx, turn_rx) = std::sync::mpsc::channel();
        let (write_tx, write_rx) = std::sync::mpsc::channel();
        let (rel_tx, rel_rx) = std::sync::mpsc::channel();

        let history_b = history.held_by(None);
        let b_handle = std::thread::spawn(move || loop {
            let cmd = fd_read_line(0);
            if cmd == "turnover" {
                other.execute_batch("ROLLBACK").unwrap();
                history_b.gc_release(&op_id).unwrap();
                history_b
                    .gc_register(&mount_intent(stack_id, b1, 81))
                    .unwrap();
                turn_tx.send(()).unwrap();
                fd_write_line(0, "turnover-ok");
            } else if cmd == "unrelated" {
                history_b.initialize_layerstack(&init_stack(35)).unwrap();
                write_tx.send(()).unwrap();
                fd_write_line(0, "write-ok");
            } else if cmd == "release-new" {
                history_b.gc_release(&op_id).unwrap();
                rel_tx.send(()).unwrap();
                fd_write_line(0, "release-ok");
            } else if cmd == "quit" {
                return;
            } else {
                panic!("unexpected B command: {cmd:?}");
            }
        });

        // SAFETY: raises SIGSTOP on this ptraced test thread; parent resumes with signal 0.
        unsafe { libc::raise(libc::SIGSTOP) };
        let rel = history.gc_release(&op_id);
        assert_eq!(rel, Err(HistoryError::Busy));
        turn_rx
            .recv_timeout(Duration::from_secs(20))
            .expect("B turnover finished before A resumed");

        fd_write_line(0, "a-released");
        write_rx
            .recv_timeout(Duration::from_secs(20))
            .expect("B unrelated committed write finished");

        let n = row_count_by_op(&path, &op_id);
        let s = Lifetime::store_shared(&path).unwrap();
        let probe = s.branch(b1.as_slice(), false);
        let x_still_busy = matches!(probe, Err(layerfs_persistence::LifetimeError::Busy));
        drop(probe);
        assert!(
            n == 1 && x_still_busy,
            "stale SQL-only Busy release cleanup touched guarded generation: row_count={n} (want 1), branch_x_still_busy={x_still_busy} (want true)"
        );
        assert_eq!(
            history
                .gc_intents(GcScopeKind::Branch, b1.as_slice())
                .unwrap()
                .len(),
            1,
            "T2 gc_intents row still present"
        );

        fd_write_line(0, "go-release");
        rel_rx
            .recv_timeout(Duration::from_secs(20))
            .expect("B explicit release of T2 finished");
        assert_eq!(
            row_count_by_op(&path, &op_id),
            0,
            "explicit T2 release cleared SQL row"
        );
        assert!(history
            .gc_intents(GcScopeKind::Branch, b1.as_slice())
            .unwrap()
            .is_empty());
        assert_branch_x_busy(&s, b1, false);
        drop(s);
        assert!(
            history.branch(b1).unwrap().is_some(),
            "provider still alive"
        );
        fd_write_line(0, "child-done");
        b_handle.join().unwrap();
    }

    pub(super) fn sql_orphan_turnover_parent() {
        let mut sess = spawn_session(TEST_SQL_ORPHAN, "sql_orphan_turnover");
        let child_pid = sess.guard.child.as_ref().unwrap().id();
        sess.cont_to_sig(libc::SIGSTOP);
        // Entry of `mark_orphan_and_push`: A's `provider.write` already returned `Busy`,
        // strictly before `orphans` push; A holds no turn, lane or `gc_locks` lock.
        let mark_addr = symbol_runtime_addr(child_pid, "mark_orphan_and_push");
        stop_at_breakpoint(&sess, mark_addr);
        sess.send("turnover");
        assert_eq!(sess.recv(), "turnover-ok");
        sess.cont(0);
        assert_eq!(sess.recv(), "a-released");
        sess.send("unrelated");
        assert_eq!(sess.recv(), "write-ok");
        assert_eq!(sess.recv(), "go-release");
        sess.send("release-new");
        assert_eq!(sess.recv(), "release-ok");
        assert_eq!(sess.recv(), "child-done");
        sess.send("quit");
        sess.reap_traced();
    }

    pub(super) fn sql_tail_turnover_child() {
        child_trace_start();
        let temp = Temp::new("gc-sql-tail-turnover");
        let path = temp.join("store.sqlite");
        let history = make_catalog(&temp);
        let (stack_id, b1, _b2) = seed_project(&history);
        let m_sql = register_sql_only_mount(&history, &path, stack_id, b1, 82);
        let op_id = m_sql.op_id;

        let (rel_tx, rel_rx) = std::sync::mpsc::channel();
        let history_b = history.held_by(None);
        let b_handle = std::thread::spawn(move || loop {
            let cmd = fd_read_line(0);
            if cmd == "register-t2" {
                history_b
                    .gc_register(&mount_intent(stack_id, b1, 82))
                    .unwrap();
                fd_write_line(0, "t2-registered");
            } else if cmd == "release-new" {
                history_b.gc_release(&op_id).unwrap();
                rel_tx.send(()).unwrap();
                fd_write_line(0, "release-ok");
            } else if cmd == "quit" {
                return;
            } else {
                panic!("unexpected B command: {cmd:?}");
            }
        });

        // SAFETY: raises SIGSTOP on this ptraced test thread; parent resumes with signal 0.
        unsafe { libc::raise(libc::SIGSTOP) };
        history.gc_release(&op_id).unwrap();

        let s = Lifetime::store_shared(&path).unwrap();
        let probe = s.branch(b1.as_slice(), false);
        let x_still_busy = matches!(probe, Err(layerfs_persistence::LifetimeError::Busy));
        drop(probe);
        let n = row_count_by_op(&path, &op_id);
        assert!(
            n == 1 && x_still_busy,
            "SQL-only release tail stripped new guarded generation locks: row_count={n} (want 1), branch_x_still_busy={x_still_busy} (want true)"
        );
        assert_eq!(
            history
                .gc_intents(GcScopeKind::Branch, b1.as_slice())
                .unwrap()
                .len(),
            1,
            "T2 gc_intents row still present"
        );

        fd_write_line(0, "go-release");
        rel_rx
            .recv_timeout(Duration::from_secs(20))
            .expect("B explicit release of T2 finished");
        assert_eq!(
            row_count_by_op(&path, &op_id),
            0,
            "explicit T2 release cleared SQL row"
        );
        assert!(history
            .gc_intents(GcScopeKind::Branch, b1.as_slice())
            .unwrap()
            .is_empty());
        assert_branch_x_busy(&s, b1, false);
        drop(s);
        assert!(
            history.branch(b1).unwrap().is_some(),
            "provider still alive"
        );
        fd_write_line(0, "child-done");
        b_handle.join().unwrap();
    }

    pub(super) fn sql_tail_turnover_parent() {
        let mut sess = spawn_session(TEST_SQL_TAIL, "sql_tail_turnover");
        let child_pid = sess.guard.child.as_ref().unwrap().id();
        sess.cont_to_sig(libc::SIGSTOP);
        // Entry of `gc::admission::sqlite::release`: A's `provider.write(release_in)`
        // already committed and returned `Ok`, strictly before `t.map` removal.
        let rel_addr = symbol_runtime_addr(child_pid, "sqlite_release");
        stop_at_breakpoint(&sess, rel_addr);
        sess.send("register-t2");
        assert_eq!(sess.recv(), "t2-registered");
        sess.cont(0);
        assert_eq!(sess.recv(), "go-release");
        sess.send("release-new");
        assert_eq!(sess.recv(), "release-ok");
        assert_eq!(sess.recv(), "child-done");
        sess.send("quit");
        sess.reap_traced();
    }
}

#[test]
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn busy_orphan_release_marks_token_orphan_before_publishing_id() {
    let _gate = crate::FORK_GATE.write().unwrap_or_else(|e| e.into_inner());
    if std::env::var(CHILD_ROLE_ENV).as_deref() == Ok("s2_1") {
        r5_ptrace::s2_1_child();
        return;
    }
    r5_ptrace::s2_1_parent();
}

#[test]
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn same_op_rollback_after_concurrent_orphan_cleanup_does_not_resurrect() {
    let _gate = crate::FORK_GATE.write().unwrap_or_else(|e| e.into_inner());
    if std::env::var(CHILD_ROLE_ENV).as_deref() == Ok("s2_2") {
        r5_ptrace::s2_2_child();
        return;
    }
    r5_ptrace::s2_2_parent();
}

#[test]
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn stale_busy_release_after_same_op_turnover_does_not_delete_new_generation() {
    let _gate = crate::FORK_GATE.write().unwrap_or_else(|e| e.into_inner());
    if std::env::var(CHILD_ROLE_ENV).as_deref() == Ok("turnover") {
        r5_ptrace::turnover_child();
        return;
    }
    r5_ptrace::turnover_parent();
}

#[test]
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn sql_only_stale_busy_release_after_guarded_turnover_does_not_strand_locks() {
    let _gate = crate::FORK_GATE.write().unwrap_or_else(|e| e.into_inner());
    if std::env::var(CHILD_ROLE_ENV).as_deref() == Ok("sql_orphan_turnover") {
        r5_ptrace::sql_orphan_turnover_child();
        return;
    }
    r5_ptrace::sql_orphan_turnover_parent();
}

#[test]
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn successful_sql_only_release_tail_does_not_remove_new_generation_locks() {
    let _gate = crate::FORK_GATE.write().unwrap_or_else(|e| e.into_inner());
    if std::env::var(CHILD_ROLE_ENV).as_deref() == Ok("sql_tail_turnover") {
        r5_ptrace::sql_tail_turnover_child();
        return;
    }
    r5_ptrace::sql_tail_turnover_parent();
}
