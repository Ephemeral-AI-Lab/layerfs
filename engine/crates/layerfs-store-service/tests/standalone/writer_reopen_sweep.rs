//! A second fault during writer reopen. Load sweeps all message positions.
//! Full samples the start, middle and end of the calibrated flight. An unknown result
//! breaks only the submitting mount. Observe the final chain independently
//! after backend settlement, and submit any missing input on a fresh mount.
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
use fault_proxy::{this_turn, Fault};
use layerfs_history::CommitId;
use layerfs_store_service::store::CommitError;
use testerwr::*;

fn sweep(tag: &str, fault: Fault, every: bool) {
    let Some(rig) = rig(tag) else {
        return;
    };
    let branches = rig
        .store
        .fork_all(["held", "work", "lost"].into_iter().map(String::from));
    let (held_branch, commit_branch, lost_branch) = (branches[0], branches[1], branches[2]);
    let held = rig.service.bind(held_branch);
    let mut workspace = rig.service.bind(commit_branch);
    let mut lost = rig.service.bind(lost_branch);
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
    let chain = rig.store.chain(lost_branch);
    assert_eq!(chain[0].parent, Some(old));
    lost_ids.push(chain[0].id);
    assert!(matches!(
        commit(&lost).unwrap_err().error,
        CommitError::InFlight
    ));
    rig.service.unmount(lost);
    lost = rig.service.bind(lost_branch);
    let n = window.seen;
    let flight: Vec<String> = (window.log.iter())
        .map(|(c, kind)| format!("{c}{kind}"))
        .collect();
    println!("TESTERWR_FLIGHT {tag} N={n} {}", flight.join(" "));

    let mut states = std::collections::BTreeMap::<String, u64>::new();
    let mut early = 0;
    // Reopen traffic varies, so sample ordinal positions without assuming
    // a particular reply type. Load still visits every ordinal in five turns.
    assert!(n >= 5, "expected a reopen and Commit");
    let steps = if every {
        this_turn(tag, 0..n)
    } else {
        vec![0, 1, n / 2, n - 2, n - 1]
    };
    for &step in &steps {
        let label = format!("{tag} step {step}");
        let (old, _, backend) = lose_commit_backend(&rig, &lost, lost_branch, &format!("/l{step}"));
        let head = rig.store.head_record(commit_branch).id;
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
                assert!(workspace.broken().is_some(), "{label}: broken");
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
        // One independent admin session checks custody on all three Branches.
        {
            let mut admin = rig.store.admin();
            for (branch, name) in [
                (held_branch, "held"),
                (commit_branch, "work"),
                (lost_branch, "lost"),
            ] {
                assert_eq!(rows_on(&mut admin, branch), (1, 0), "{label}: {name} row");
            }
        }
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
        if workspace.broken().is_some() {
            assert!(matches!(
                commit(&workspace).unwrap_err().error,
                CommitError::InFlight
            ));
            rig.service
                .service
                .store
                .history()
                .pass_publication_lane()
                .unwrap();
            rig.service.unmount(workspace);
            workspace = rig.service.bind(commit_branch);
            let after = rig.store.head_record(commit_branch);
            if after.id == head {
                write(
                    &workspace,
                    &format!("/f{step}"),
                    format!("f{step}\n").as_bytes(),
                );
            } else {
                assert_eq!(after.parent, Some(head));
                reported.push(after.id);
            }
        }
        match verdict(&commit(&workspace)) {
            Verdict::Committed(id) => reported.push(id),
            Verdict::UpToDate => {}
            other => panic!("{label}: settling Commit: {other:?}"),
        }
        assert!(!alive(&rig.store, backend), "{label}: backend survived");
        assert!(matches!(
            commit(&lost).unwrap_err().error,
            CommitError::InFlight
        ));
        rig.service.unmount(lost);
        lost = rig.service.bind(lost_branch);
        let settled = rig.store.head_record(lost_branch);
        if settled.id == old {
            early += 1;
        } else {
            assert_eq!(settled.parent, Some(old));
            lost_ids.push(settled.id);
        }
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
fn a_drop_during_reopen_and_commit() {
    sweep("wr_drop_sample", Fault::Drop, false);
}

#[test]
#[ignore = "load: tools/run_tests.py load"]
fn a_drop_at_every_message_of_a_reopen_and_its_commit() {
    sweep("wr_sweep_drop", Fault::Drop, true);
}

#[test]
fn a_kill_during_reopen_and_commit() {
    sweep("wr_kill_sample", Fault::HoldKill, false);
}

#[test]
#[ignore = "load: tools/run_tests.py load"]
fn a_kill_at_every_message_of_a_reopen_and_its_commit() {
    sweep("wr_sweep_kill", Fault::HoldKill, true);
}
