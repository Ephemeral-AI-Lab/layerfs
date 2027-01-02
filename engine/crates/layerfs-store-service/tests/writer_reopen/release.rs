//! A release that quarantines the writer before its delete is sent leaves
//! its row an orphan the next reopen deletes (review round 2, V1).
//!
//! The admission session here has not prepared its release statements (its
//! open prepares them in one transaction, which a table that is away fails;
//! a full statement cache clears them the same way), so the release's
//! flight starts with their prepare. The proxy
//! drops that prepare's reply: nothing of the release was sent, the writer
//! is quarantined and its keys go with the connection. The release took the
//! op from the session's held ops before the flight, so the row must be
//! recorded as an orphan right there; otherwise no reopen deletes it and a
//! closed Workspace's row refuses removals and compaction.
//!
//! PostgreSQL only. Needs `LAYERFS_TEST_POSTGRES_URL`; NOT_RUN without it.
use crate::adversary;
use crate::fault_proxy;
use crate::testerwr;
use crate::testerwr2;

use adversary::{TestStore, CURSOR};
use fault_proxy::{Fault, FaultProxy};
use layerfs_persistence::internals::register_separately;
use layerfs_persistence::Handles;
use std::time::Duration;
use testerwr::{all_rows, compact, Watchdog, LOCK_TIMEOUT_MS, SEED};
use testerwr2::*;

/// [`rig2`] without `prepare_mounts`: the first registration opens the
/// admission session.
fn cold(label: &str) -> Option<Rig2> {
    let store = TestStore::postgres(label, SEED)?;
    let (url, _) = store.postgres.clone().unwrap();
    let (proxy, proxied) = FaultProxy::start(&url);
    let selection = store.with_lock_timeout(&store.selection_via(&proxied), LOCK_TIMEOUT_MS);
    let Handles::Postgres(handles) =
        Handles::open_writable(&selection, &store.binding, CURSOR).unwrap()
    else {
        unreachable!()
    };
    handles.storage.enable_reopen();
    Some(Rig2 {
        store,
        proxy,
        handles,
    })
}

#[test]
fn a_release_whose_prepare_reply_is_lost_leaves_an_orphan_the_reopen_deletes() {
    let Some(rig) = cold("wr_v1_release") else {
        return;
    };
    let _dog = Watchdog::arm("v1", Duration::from_secs(100));
    let branch = rig.store.fork("a");
    let intent = mount(&rig.store, branch, "a", 0xC1);
    // One statement the open prepares reads this table; without it the
    // server prepares none of them.
    let rename = |from: &str, to: &str| {
        let sql = format!("ALTER TABLE {from} RENAME TO {to}");
        rig.store.admin().batch_execute(&sql).unwrap();
    };
    rename("path_removed", "away");
    register_separately(&rig.handles.history, &intent).unwrap();
    rename("away", "path_removed");
    assert_eq!(op_rows(&rig.store, &intent.op_id).len(), 1, "registered");
    let reopens_before = reopens(&rig);
    // BEGIN and SET LOCAL answer CCZ, or CCSZ on PostgreSQL 18. The
    // next reply must be the delete's ParseComplete on either server.
    let prepare = if testerwr::reports_transaction_status(&rig.store) {
        4
    } else {
        3
    };
    rig.proxy.arm(Some((prepare, Fault::Drop)));
    let released = rig.history().gc_release(&intent.op_id);
    let window = rig.proxy.disarm();
    let fired = window.fired.clone().expect("the prepare's reply dropped");
    let rows = op_rows(&rig.store, &intent.op_id);
    println!(
        "WR_V1 release {released:?}; fired at {} ({}); window {:?}; rows {rows:?}",
        fired.at, fired.kind, window.log
    );
    // `1` is ParseComplete: the dropped reply was the prepare's, so the
    // delete itself was never sent.
    assert_eq!(fired.kind, '1', "the dropped reply was a prepare's");
    assert!(released.is_err(), "a lost prepare reply: {released:?}");
    assert_eq!(rows.len(), 1, "the delete was never sent: {rows:?}");
    // The next call reopens; its settle deletes the orphaned row.
    let next = read(&rig, branch);
    assert!(next.is_ok(), "the next call reopens: {next:?}");
    assert_eq!(reopens(&rig) - reopens_before, 1, "one reopen");
    let rows = op_rows(&rig.store, &intent.op_id);
    assert!(
        rows.is_empty(),
        "the released op's row survived the reopen: {rows:?}"
    );
    assert_eq!(all_rows(&rig.store), 0, "no row left");
    assert_eq!(writer_keys(&rig).1, Vec::<i64>::new(), "no key held");
    assert_eq!(compact(&rig.store), "Ok", "compaction admitted");
    rig.handles.close();
}

/// After a reconnect (op kept in `held_ops` with no keys), an unmount refused
/// by a lock timeout and then cut off leaves no label once the session is back:
/// `release_inner` put it back, `orphaned` moved it to `orphans`, and the next
/// reopen's `release_orphans` deleted its label (no later `gc_release` of it).
#[test]
fn unmount_refused_then_cut_leaves_no_label_once_session_back() {
    use testerwr as tw;
    let Some(rig) = tw::rig_with("slim_rel_cut", 200) else {
        return;
    };
    let (a, b) = (rig.store.fork("a"), rig.store.fork("b"));
    let leaving = rig.service.bind(a);
    let holders = tw::key_holders(&rig);
    assert_eq!(holders.len(), 1);
    tw::kill(&rig.store, holders[0].0);
    assert_eq!(tw::key_holders(&rig), vec![], "keys died with peer");
    let conns_before = rig.proxy.pids().len();
    assert_eq!(tw::admission_call(&rig, a), Ok(true));
    assert_eq!(tw::reopens(&rig.service), 1, "mount session reconnected");
    assert_eq!(tw::key_holders(&rig), vec![], "label without a lock");

    let sql = "SELECT op_id FROM gc_intent WHERE scope_kind = 'branch' AND scope_id = $1";
    let raw: Vec<u8> = rig
        .store
        .admin()
        .query_one(sql, &[&a.as_slice()])
        .unwrap()
        .get(0);
    let op: [u8; 16] = raw.try_into().unwrap();

    // 1. Lock timeout on the label row refuses the release; op stays held.
    let mut locker = rig.store.admin();
    locker.batch_execute("BEGIN").unwrap();
    locker
        .query_one(
            "SELECT 1 FROM gc_intent WHERE op_id = $1 FOR UPDATE",
            &[&op.as_slice()],
        )
        .unwrap();
    let history = rig.service.service.store.history();
    let refused = history.gc_release(&op);
    assert!(
        matches!(refused, Err(layerfs_history::HistoryError::Busy)),
        "{refused:?}"
    );
    assert_eq!(tw::rows(&rig.store, a), (1, 0), "refused delete kept label");

    // 2. Cut off with reconnect refused: `orphaned` notes the op only because
    // the refused release put it back in `held_ops`.
    let all_pids: Vec<i32> = rig.proxy.pids()[conns_before..]
        .iter()
        .flatten()
        .copied()
        .collect();
    let live: Vec<i32> = all_pids
        .into_iter()
        .filter(|pid| tw::alive(&rig.store, *pid))
        .collect();
    assert_eq!(live.len(), 1, "one live reconnected peer: {live:?}");
    rig.gate.refuse(true);
    tw::kill(&rig.store, live[0]);
    let cut = history.gc_release(&op);
    assert!(cut.is_err(), "release on cut session refused: {cut:?}");
    locker.batch_execute("ROLLBACK").unwrap();
    rig.gate.refuse(false);

    // 3. Session back via a snapshot of another Branch (never `gc_release(op)`):
    // only `release_orphans` at reopen can delete `a`'s label.
    assert_eq!(tw::admission_call(&rig, b), Ok(true), "session back");
    assert_eq!(tw::reopens(&rig.service), 2);
    assert_eq!(tw::rows(&rig.store, a), (0, 0), "no label left behind");
    assert_eq!(tw::remove(&rig.store, "a"), "Ok", "label gone");
    let _ = rig.service.try_unmount(leaving);
    assert_eq!(compact(&rig.store), "Ok");
    assert_eq!(all_rows(&rig.store), 0);
    rig.service.stop();
    assert!(rig.store.no_open_transaction());
}
