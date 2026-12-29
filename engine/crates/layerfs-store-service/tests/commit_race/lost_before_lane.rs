//! A fused Commit whose reply is lost while the backend still waits at
//! its pack insert. Refusing another Commit must not touch that backend.
//! Terminal close must end it before dropping protection.
//! PostgreSQL only: a SQLite publication runs in this process, so once its
//! call has answered nothing of it applies later and there is no such
//! window. Needs `LAYERFS_TEST_POSTGRES_URL`; NOT_RUN without it.
use crate::adversary;
use crate::fault_proxy;

use adversary::{commit, verdict, wait_until, write, Service, TestStore, Verdict};
use fault_proxy::FaultProxy;
use layerfs_store_service::store::CommitError;
use std::time::Duration;

const SEED: &[(&str, &[u8])] = &[("/seed", b"seed\n")];

#[test]
fn a_reply_lost_before_the_lane_resolves_exactly() {
    let Some(store) = TestStore::postgres("lostlane", SEED) else {
        return;
    };
    let (url, schema) = store.postgres.clone().unwrap();
    let (proxy, proxied) = FaultProxy::start(&url);
    // The default lane wait (30 s) also bounds the held insert's lock
    // wait: the hold below ends well before it.
    let selection = store.with_lock_timeout(&store.selection_via(&proxied), 30_000);
    let branch = store.fork("lost");
    let service = Service::open(&store, selection);
    let workspace = service.bind(branch);
    write(&workspace, "/warm", b"warm\n");
    let Verdict::Committed(_) = verdict(&commit(&workspace)) else {
        panic!("warm-up Commit");
    };
    let before: Vec<_> = store.chain(branch).iter().map(|c| c.id).collect();
    write(&workspace, "/fault", &adversary::random_bytes(7, 64 * 1024));

    let mut holder = store.admin();
    holder
        .batch_execute("BEGIN; LOCK TABLE pack IN SHARE MODE")
        .unwrap();
    let mut observer = store.admin();
    let pattern = format!("%INTO {schema}.pack %");
    let (first, writer) = std::thread::scope(|scope| {
        let proxy = &proxy;
        let cutter = scope.spawn(move || {
            let mut writer = None;
            let waiting = wait_until(Duration::from_secs(20), || {
                writer = observer
                    .query_opt(
                        "SELECT pid FROM pg_stat_activity \
                          WHERE wait_event_type = 'Lock' AND query LIKE $1 LIMIT 1",
                        &[&pattern],
                    )
                    .unwrap()
                    .map(|row| row.get::<_, i32>(0));
                writer.is_some()
            });
            // Cut even when the wait was not seen, so the Commit cannot
            // wait for the hold.
            let pid = writer.unwrap_or_default();
            let cut = proxy.cut(pid);
            (waiting && cut, pid, observer)
        });
        let first = verdict(&commit(&workspace));
        (first, cutter.join().unwrap())
    });
    let (cut, writer, mut observer) = writer;
    assert!(
        cut,
        "the fused message waited at its pack insert and was cut"
    );
    assert!(
        matches!(first, Verdict::Unknown(_)),
        "a lost reply: {first:?}"
    );
    assert!(workspace.broken().is_some());
    assert!(matches!(
        commit(&workspace).unwrap_err().error,
        CommitError::InFlight
    ));
    assert!(observer
        .query_opt("SELECT 1 FROM pg_stat_activity WHERE pid = $1", &[&writer])
        .unwrap()
        .is_some());
    // Commit has returned and the local connection is idle. The lost
    // backend alone still requires cleanup off the recovery connection.
    assert!(workspace.cleanup_may_block());
    // Close itself must fence the backend, without test-side settlement or
    // releasing the blocked insert and letting it publish first.
    let closed = service.try_unmount(workspace);
    let gone = wait_until(Duration::from_secs(20), || {
        observer
            .query_opt("SELECT 1 FROM pg_stat_activity WHERE pid = $1", &[&writer])
            .unwrap()
            .is_none()
    });
    holder.batch_execute("ROLLBACK").unwrap();
    assert!(
        gone,
        "the writer's backend ended before release: {closed:?}"
    );
    closed.unwrap();
    let after: Vec<_> = store.chain(branch).iter().map(|c| c.id).collect();
    assert_eq!(after, before, "the blocked insert must have aborted");
    service.abandon();
    let landed = store.tree(branch).contains_key("/fault");
    assert!(!landed);
    assert!(store.no_open_transaction());
}
