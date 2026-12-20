//! Independent writer-reopen tests: a second fault during the reopen itself.
//!
//! Each step quarantines the Store service's writer with a Commit whose
//! reply is lost after the server committed it (`lose_commit`, on a
//! Workspace of its own): the Commit is retained, the writer records its
//! connection's backend as lost, and the writer is quarantined. Since #866 a
//! mount runs on the service's mount admission session, so a lost mount
//! quarantines that session, not the writer: a mount's orphaned row is the
//! admission session's to delete (`writer_reopen/orphan_release.rs`), while
//! a lost Commit's leftovers stay the writer's (layerfs-project#281). Its
//! reopen ends the lost backend before the new connection serves
//! (`session/reopen.rs` step 1), and the Workspace's resolution decides the
//! retained Commit without a resend. Three Workspaces stay mounted
//! throughout (rows and keys no reopen may touch).
//!
//! The next call, a Commit on another Workspace, reopens; one fault is
//! injected at server message `N` of that call's whole flight (the new
//! connection's startup, every settle step, then the Commit's own
//! messages), for every `N` (each test covers one half of the flight, to
//! stay inside the 2-minute ceiling on a loaded host). After every step,
//! from an independent admin connection:
//!
//! * the call opened at most two connections, and reopened at most twice;
//! * every mount keeps its row, and `branch.remove` and compaction from
//!   another session answer `MountsActive`;
//! * at most one proxied backend holds session keys, and it holds all the
//!   mounts' keys: never a partial set;
//! * a Commit answered `Committed` is the head, and the lost Commit's
//!   backend is gone; a refused one moved nothing; an unknown one resolves
//!   (without a resend) to installed once or folded back, and its change
//!   lands exactly once;
//! * once the writer served again, the lost Commit's backend is gone, and
//!   the lost Commit resolves committed: its Branch's head, exactly once
//!   (at most two steps may find it cut before its `COMMIT`: `resolve_lost`).
//!
//! At the end the chains hold exactly the Commits that were reported or
//! resolved committed, the Store holds no other Commit row, and the tree
//! holds every change.
#[path = "../support/verify/adversary.rs"]
#[allow(dead_code)]
mod adversary;
#[path = "../support/fault/proxy.rs"]
#[allow(dead_code)]
mod fault_proxy;
#[path = "../support/verify/reopen_rig.rs"]
#[allow(dead_code)]
mod testerwr;

use adversary::{assert_linear, commit, verdict, write, Node, Verdict};
use fault_proxy::Fault;
use layerfs_history::{BranchId, CommitId, CommitOutcome};
use layerfs_store_service::store::BoundWorkspace;
use testerwr::*;

fn settle(workspace: &BoundWorkspace, reported: &mut Vec<CommitId>, label: &str) {
    if workspace.has_retained() {
        let resolution = workspace
            .resolve_retained()
            .unwrap_or_else(|unresolved| panic!("{label}: resolve: {unresolved:?}"))
            .expect("a retained Commit");
        match resolution.outcome {
            Some(CommitOutcome::Committed { record, .. }) => reported.push(record.id),
            Some(other) => panic!("{label}: resolved as {other:?}"),
            None => {}
        }
    }
    match verdict(&commit(workspace)) {
        Verdict::Committed(id) => reported.push(id),
        Verdict::UpToDate => {}
        other => panic!("{label}: settling Commit: {other:?}"),
    }
}

/// The lost Commit's resolution: the server committed it, so it resolves
/// committed, it is its Branch's head on top of `old`, and the Workspace's
/// next Commit has nothing left to publish.
///
/// `lose_commit` drops the last message of the flight it measured. A flight
/// longer than that one is cut inside, before its `COMMIT` ran (seen with
/// the `[78, 87]` flights of #345: the drop met a `DataRow`): nothing was
/// committed. Where `early` counts such steps, the resolution must then say
/// so, the head must still be `old` (read from the admin side), and the next
/// Commit lands the change once; without it (calibration) it must commit.
fn resolve_lost(
    rig: &Rig,
    lost: &BoundWorkspace,
    branch: BranchId,
    old: CommitId,
    label: &str,
    early: Option<&mut usize>,
) -> CommitId {
    let resolution = lost
        .resolve_retained()
        .unwrap_or_else(|unresolved| panic!("{label}: the lost Commit: {unresolved:?}"))
        .expect("the lost Commit is retained");
    let Some(CommitOutcome::Committed { record, .. }) = resolution.outcome else {
        let Some(early) = early else {
            panic!("{label}: the lost Commit resolved {:?}", resolution.outcome);
        };
        *early += 1;
        let chain = rig.store.chain(branch);
        assert!(
            resolution.outcome.is_none() && chain[0].id == old,
            "{label}: the lost Commit resolved {:?} with head {:?}",
            resolution.outcome,
            chain[0].id
        );
        let Verdict::Committed(id) = verdict(&commit(lost)) else {
            panic!("{label}: the uncommitted lost change did not land");
        };
        let chain = rig.store.chain(branch);
        assert_eq!(
            (chain[0].id, chain[0].parent),
            (id, Some(old)),
            "{label}: the uncommitted lost change lands once"
        );
        println!("TESTERWR_LOSE_EARLY {label}");
        return id;
    };
    let chain = rig.store.chain(branch);
    assert_eq!(
        (chain[0].id, chain[0].parent),
        (record.id, Some(old)),
        "{label}: the lost Commit is its Branch's head, once"
    );
    assert_eq!(
        verdict(&commit(lost)),
        Verdict::UpToDate,
        "{label}: the lost change was published once"
    );
    record.id
}

fn sweep(tag: &str, fault: Fault, half: usize) {
    let Some(rig) = rig(tag) else {
        return;
    };
    let held_branch = rig.store.fork("held");
    let commit_branch = rig.store.fork("work");
    let lost_branch = rig.store.fork("lost");
    let held = rig.service.bind(held_branch);
    let workspace = rig.service.bind(commit_branch);
    let lost = rig.service.bind(lost_branch);
    write(&workspace, "/warm", b"warm\n");
    let mut reported: Vec<CommitId> = vec![committed(&workspace, "warm-up")];
    write(&lost, "/warm", b"warm\n");
    let mut lost_ids: Vec<CommitId> = vec![committed(&lost, "lost warm-up")];
    // The admission session holds every mount's keys (Store, project and
    // the three Branches).
    let holders = key_holders(&rig);
    assert_eq!(holders.len(), 1, "one key holder: {holders:?}");
    let mount_keys = holders[0].1;
    assert_eq!(mount_keys, 5, "the mounts' keys: {holders:?}");

    // Calibration: the same shape, unfaulted.
    let (old, _, backend) = lose_commit_backend(&rig, &lost, lost_branch, "/cal");
    write(&workspace, "/cal", b"cal\n");
    let (reopened, attempts) = (reopens(&rig.service), rig.gate.attempts());
    rig.proxy.arm(None);
    let first = verdict(&commit(&workspace));
    let window = rig.proxy.disarm();
    let Verdict::Committed(id) = first else {
        panic!("calibration: {first:?}");
    };
    reported.push(id);
    assert_eq!(
        reopens(&rig.service) - reopened,
        1,
        "calibration reopened once"
    );
    assert_eq!(rig.gate.attempts() - attempts, 1, "one connection");
    assert!(
        !alive(&rig.store, backend),
        "the lost Commit's backend {backend} outlived the reopen"
    );
    lost_ids.push(resolve_lost(
        &rig,
        &lost,
        lost_branch,
        old,
        "calibration",
        None,
    ));
    let n = window.seen;
    let flight: Vec<String> = (window.log.iter())
        .map(|(c, kind)| format!("{c}{kind}"))
        .collect();
    println!("TESTERWR_FLIGHT {tag} N={n} {}", flight.join(" "));

    let mut states = std::collections::BTreeMap::<String, u64>::new();
    let mut early = 0;
    // One half of the flight per test, so each stays well inside the
    // 2-minute ceiling on a loaded host.
    let steps = match half {
        0 => 0..n / 2,
        _ => n / 2..n,
    };
    for step in steps.clone() {
        let label = format!("{tag} step {step}");
        let (old, _, backend) = lose_commit_backend(&rig, &lost, lost_branch, &format!("/l{step}"));
        let head = rig.store.chain(commit_branch)[0].id;
        let (reopened, attempts) = (reopens(&rig.service), rig.gate.attempts());
        write(
            &workspace,
            &format!("/f{step}"),
            format!("f{step}\n").as_bytes(),
        );
        rig.proxy.arm(Some((step, fault)));
        let first = verdict(&commit(&workspace));
        let window = rig.proxy.disarm();
        let fired = window.fired.expect("the fault fired");
        let reopened = reopens(&rig.service) - reopened;
        let attempts = rig.gate.attempts() - attempts;
        // Recorded, not asserted here: see the attempts tally printed below.
        assert!(attempts <= 2, "{label}: {attempts} connections in one call");
        // A Commit takes the writer's turn several times; a backend killed
        // after a turn's reply arrived is found dead at the next turn,
        // before anything is sent, and reopened again (recorded below).
        assert!(reopened <= 2, "{label}: {reopened} reopens in one call");
        let chain = rig.store.chain(commit_branch);
        assert_linear(&chain);
        let state = match &first {
            Verdict::Committed(id) => {
                assert!(reopened >= 1, "{label}: served only after a reopen");
                assert_eq!((chain[0].id, chain[0].parent), (*id, Some(head)));
                assert!(
                    !alive(&rig.store, backend),
                    "{label}: the lost Commit's backend {backend} outlived the reopen"
                );
                reported.push(*id);
                "committed"
            }
            Verdict::Refused(_) => {
                assert_eq!(chain[0].id, head, "{label}: a refusal moved the head");
                if reopened == 1 {
                    "refused after reopen"
                } else {
                    "refused, still quarantined"
                }
            }
            Verdict::Unknown(_) => {
                assert!(workspace.has_retained(), "{label}: retained");
                assert!(chain[0].id == head || chain[0].parent == Some(head));
                "unknown"
            }
            other => panic!("{label}: {other:?}"),
        };
        *states
            .entry(format!("{state} @{}{}", fired.connection, fired.kind))
            .or_default() += 1;
        println!(
            "TESTERWR_STEP {label} at {}{} attempts={attempts} reopened={reopened}: {first:?}",
            fired.connection, fired.kind,
        );
        // Custody, from the admin side.
        assert_eq!(rows(&rig.store, held_branch), (1, 0), "{label}: held row");
        assert_eq!(rows(&rig.store, commit_branch), (1, 0), "{label}: work row");
        assert_eq!(rows(&rig.store, lost_branch), (1, 0), "{label}: lost row");
        let holders = key_holders(&rig);
        assert!(
            holders.is_empty() || (holders.len() == 1 && holders[0].1 == mount_keys),
            "{label}: key custody {holders:?}"
        );
        assert_eq!(
            remove(&rig.store, "held"),
            "MountsActive",
            "{label}: remove"
        );
        assert_eq!(compact(&rig.store), "MountsActive", "{label}: compaction");
        // Settle unarmed, so every step faults the same flight: resolve a
        // retained Commit (never resent), then one Commit carries whatever
        // the faulted one did not land. The writer has served again by
        // then, so the lost Commit's backend is gone, and the lost Commit
        // resolves.
        settle(&workspace, &mut reported, &label);
        assert!(
            !alive(&rig.store, backend),
            "{label}: the lost Commit's backend {backend} outlived the writer's reopen"
        );
        lost_ids.push(resolve_lost(
            &rig,
            &lost,
            lost_branch,
            old,
            &label,
            Some(&mut early),
        ));
    }
    println!("TESTERWR_STATES {tag} N={n} {states:?} early={early}");
    // A step whose lost Commit was cut before its `COMMIT` tests no reply
    // lost after it: a few may, the sweep as a whole must not.
    assert!(
        early <= 2,
        "{tag}: {early} lost Commits were cut before their COMMIT"
    );
    assert_eq!(verdict(&commit(&workspace)), Verdict::UpToDate);
    let chain = rig.store.chain(commit_branch);
    assert_linear(&chain);
    let ids: std::collections::HashSet<CommitId> = chain.iter().map(|c| c.id).collect();
    for id in &reported {
        assert!(ids.contains(id), "reported Commit {id} is not on the chain");
    }
    assert_eq!(
        chain.len(),
        reported.len(),
        "the chain holds exactly the reported Commits (no double install)"
    );
    let lost_chain = rig.store.chain(lost_branch);
    assert_linear(&lost_chain);
    for id in &lost_ids {
        assert!(
            lost_chain.iter().any(|c| c.id == *id),
            "resolved lost Commit {id} is not on its chain"
        );
    }
    assert_eq!(
        commit_rows(&rig.store) as usize,
        chain.len() + lost_chain.len(),
        "no Commit row outside the chains"
    );
    let tree = rig.store.tree(commit_branch);
    for step in steps {
        assert_eq!(
            tree.get(&format!("/f{step}")),
            Some(&Node::File(format!("f{step}\n").into_bytes())),
            "change {step} landed"
        );
    }
    rig.service.unmount(held);
    rig.service.unmount(workspace);
    rig.service.unmount(lost);
    assert_eq!(key_holders(&rig), vec![], "no key left");
    assert_eq!(all_rows(&rig.store), 0, "no row left");
    assert_eq!(compact(&rig.store), "Ok", "compaction admitted at the end");
    rig.service.stop();
    assert!(rig.store.no_open_transaction());
}

#[test]
fn a_drop_at_every_message_of_a_reopen_and_its_commit_first_half() {
    sweep("wr_sweep_drop_a", Fault::Drop, 0);
}

#[test]
fn a_drop_at_every_message_of_a_reopen_and_its_commit_second_half() {
    sweep("wr_sweep_drop_b", Fault::Drop, 1);
}

#[test]
fn a_kill_at_every_message_of_a_reopen_and_its_commit_first_half() {
    sweep("wr_sweep_kill_a", Fault::HoldKill, 0);
}

#[test]
fn a_kill_at_every_message_of_a_reopen_and_its_commit_second_half() {
    sweep("wr_sweep_kill_b", Fault::HoldKill, 1);
}
