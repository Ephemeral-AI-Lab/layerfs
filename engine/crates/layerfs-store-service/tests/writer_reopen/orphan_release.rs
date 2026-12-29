//! Independent writer-reopen test: an orphaned mount row whose release
//! statement never ran.
//!
//! A mount whose reply is lost after its intent's `COMMIT` leaves a row no
//! caller holds; the writer records its op and the reopen deletes the row
//! (`session/reopen.rs` step 4). On a fresh connection the delete statement
//! is not prepared yet, so step 4 first prepares it in a round trip of its
//! own, then executes it. Here the connection is lost at the prepare's
//! first reply: the delete itself was never sent. The orphan must still be
//! deleted by a later reopen ("orphaned rows go"); otherwise its live row
//! refuses `branch.remove` and compaction with no Workspace mounted at all,
//! until the daemon exits.
//!
//! PostgreSQL only. Needs `LAYERFS_TEST_POSTGRES_URL`; NOT_RUN without it.
use crate::fault_proxy;
use crate::testerwr;

use fault_proxy::Fault;
use testerwr::*;

#[test]
fn an_orphan_whose_release_was_never_executed_is_still_released() {
    let Some(rig) = rig("wr_orphan_prepare") else {
        return;
    };
    let twin = rig.store.fork("twin");
    let k = mount_flight(&rig, twin);
    // Calibration: an orphan, then a mount that reopens. No Workspace is
    // mounted, so the reopen takes no keys (step 3 sends nothing) and the
    // first prepare after the startup is step 4's delete statement.
    let calibration = rig.store.fork("o_cal");
    lose_mount(&rig, twin, calibration, k);
    let probe = rig.store.fork("probe");
    rig.proxy.arm(None);
    let mounted = rig.service.bind(probe);
    let window = rig.proxy.disarm();
    assert_eq!(
        rows(&rig.store, calibration),
        (0, 0),
        "calibration orphan gone"
    );
    rig.service.unmount(mounted);
    let kinds: Vec<char> = window.log.iter().map(|(_, kind)| *kind).collect();
    let startup = kinds
        .iter()
        .position(|kind| *kind == 'K')
        .expect("a startup")
        + 1;
    let prepare = startup
        + kinds[startup..]
            .iter()
            .position(|kind| *kind == '1')
            .unwrap();
    // The prepare's reply (1 t T Z) and the `COMMIT` of its bounded read
    // transaction (C Z; its BEGIN batch came before the `1`), then the
    // bounded release transaction: BEGIN + SET LOCAL + attempt
    // (C C C T D C Z), the delete (2 D C Z), COMMIT (C Z).
    // PostgreSQL 18 reports the read transaction's setting reset at COMMIT.
    let expected = if reports_transaction_status(&rig.store) {
        "1tTZCSZCCCTDCZ2DCZCZ"
    } else {
        "1tTZCZCCCTDCZ2DCZCZ"
    };
    assert_eq!(
        kinds[prepare..prepare + expected.len()]
            .iter()
            .collect::<String>(),
        expected,
        "the flight: {kinds:?}"
    );

    // The armed run: the same shape, the connection lost at the prepare's
    // first reply. Nothing of the delete has been sent.
    let orphan = rig.store.fork("orphan");
    lose_mount(&rig, twin, orphan, k);
    assert_eq!(
        rows(&rig.store, orphan),
        (1, 0),
        "the orphan's row committed"
    );
    rig.proxy.arm(Some((prepare as u64, Fault::Drop)));
    let failed = rig.service.try_bind(probe);
    let window = rig.proxy.disarm();
    assert_eq!(window.fired.map(|fired| fired.kind), Some('1'));
    assert!(failed.is_err(), "the reopen failed: {:?}", failed.is_ok());
    assert_eq!(reopens(&rig.service), 1, "only the calibration reopened");
    assert_eq!(rows(&rig.store, orphan), (1, 0), "the delete never ran");

    // The next call reopens cleanly.
    let mounted = rig.service.bind(probe);
    assert_eq!(reopens(&rig.service), 2, "the next call reopened");
    rig.service.unmount(mounted);
    assert_eq!(key_holders(&rig), vec![], "nothing is mounted");
    let left = rows(&rig.store, orphan);
    let removal = remove(&rig.store, "orphan");
    let compaction = compact(&rig.store);
    println!("TESTERWR_ORPHAN row={left:?} remove={removal} compact={compaction}");
    assert_eq!(
        left,
        (0, 0),
        "the orphaned row outlived the reopen (remove: {removal}, compaction: {compaction})"
    );
    rig.service.stop();
}

/// #862 follow-up: an orphan whose delete is refused by `lock_timeout` (an
/// operator lock on `gc_intent`) stays for a later reopen, and the reopen
/// itself goes on. The mount admission session's next call (a mount
/// snapshot, which reads no `gc_intent`) is answered instead of refused
/// `Busy`, so the lock never holds the session quarantined.
#[test]
fn an_orphan_delete_refused_by_lock_timeout_does_not_fail_the_reopen() {
    let Some(rig) = rig_with("wr_orphan_busy", WAITED_OUT_MS) else {
        return;
    };
    let twin = rig.store.fork("twin");
    let k = mount_flight(&rig, twin);
    let orphan = rig.store.fork("orphan");
    lose_mount(&rig, twin, orphan, k);
    assert_eq!(
        rows(&rig.store, orphan),
        (1, 0),
        "the orphan's row committed"
    );
    // The operator's lock, held on a thread of its own until the read
    // returns, and never longer than `HOLD`, so the test cannot wait forever.
    const HOLD: std::time::Duration = std::time::Duration::from_secs(20);
    let mut locker = rig.store.admin();
    locker
        .batch_execute("BEGIN; LOCK TABLE gc_intent IN ACCESS EXCLUSIVE MODE")
        .unwrap();
    let (done, wait) = std::sync::mpsc::channel::<()>();
    let holder = std::thread::spawn(move || {
        let held = wait.recv_timeout(HOLD).is_ok();
        locker.batch_execute("ROLLBACK").unwrap();
        held
    });
    let started = std::time::Instant::now();
    let read = rig
        .service
        .service
        .store
        .history()
        .branch_snapshot_with_stack_name(twin);
    let took = started.elapsed();
    let _ = done.send(());
    let held = holder.join().unwrap();
    assert!(held, "the read waited for the lock to go ({took:?})");
    assert!(matches!(read, Ok(Some(_))), "the reopen went on: {read:?}");
    assert_eq!(reopens(&rig.service), 1, "one reopen");
    assert_eq!(
        rows(&rig.store, orphan),
        (1, 0),
        "the orphan's row stays for a later reopen"
    );
    rig.service.stop();
}
