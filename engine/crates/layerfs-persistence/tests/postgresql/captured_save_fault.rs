//! Fault each reply ([`steps`]) of an ordinary captured Save's warm publication.
//! PostgreSQL may have committed when the reply goes missing, but the earlier
//! Save's pack and the Branch must survive, and the new batch is atomic.
use crate::support;

use crate::chains;

use layerfs_history::{BranchId, HistoryCatalog};
use layerfs_persistence::{PostgresHandles, PostgresSelection};
use layerfs_storage::{
    port::{PackPersistence, PersistenceError, Published},
    save::PreparedTail,
    Storage,
};
use std::time::{Duration, Instant};
use support::pg::fault_proxy::{
    assert_reached, flight, steps, this_turn, Fault, FaultProxy, Window,
};
use support::pg::{project, url, Schema};

const BINDING: &[u8] = b"captured-save-fault";
const CURSOR: [u8; 32] = [119; 32];

fn prepare(storage: &Storage, seed: u64) -> PreparedTail<'_> {
    let save = storage.begin_save().unwrap();
    save.accept(chains::whole(&chains::noise(seed, 6000)))
        .unwrap();
    save.finish_prepared().unwrap()
}

/// Observe all affected Store tables, including the statistics that account
/// for the pack, and verify that an acknowledged earlier object is still
/// present independently below.
fn state(admin: &mut postgres::Client) -> [i64; 8] {
    let row = admin
        .query_one(
            "SELECT COALESCE(SUM(canonical),0)::bigint, COALESCE(SUM(stored),0)::bigint, COALESCE(SUM(metadata),0)::bigint,
                    (SELECT count(*) FROM pack),
                    (SELECT count(*) FROM object_location),
                    (SELECT count(*) FROM inode_value_block),
                    (SELECT count(*) FROM content_signature),
                    (SELECT next_ordinal FROM store_policy WHERE id=1)
             FROM store_totals",
            &[],
        )
        .unwrap();
    std::array::from_fn(|i| row.get(i))
}

fn wait_backend_gone(admin: &mut postgres::Client, pid: i32) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let gone: bool = admin
            .query_one(
                "SELECT NOT EXISTS (SELECT 1 FROM pg_stat_activity WHERE pid=$1)",
                &[&pid],
            )
            .unwrap()
            .get(0);
        if gone {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "faulted backend {pid} still owns a session"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

struct Sample {
    messages: Window,
    before: [i64; 8],
    state: [i64; 8],
}

/// One publication on an emptied Store, whose Branch stays.
fn sample(
    schema: &Schema,
    (control, branch): (&PostgresHandles, BranchId),
    proxy: &FaultProxy,
    proxied_url: &str,
    damage: Option<(u64, Fault)>,
    clean: Option<&Sample>,
) -> Sample {
    chains::empty(&mut schema.admin());
    let head = control.history.branch_snapshot(branch).unwrap();
    let selection = PostgresSelection::new(proxied_url, &schema.name);
    // A writable open dials its session first, then a short-lived
    // transaction-pooler probe connection (`Connector::one_row`), so the
    // session is the first connection it opens, not the last.
    let session = proxy.pids().len();
    let writer = PostgresHandles::open_writable(&selection, BINDING, CURSOR).unwrap();
    let storage = Storage::new(writer.storage.clone()).unwrap();

    let warm = prepare(&storage, 101);
    let first = warm.publication().unwrap();
    let first_id = first.objects[0].object_id;
    let first_pack = first.packs[0].info().pack_id;
    assert_eq!(
        writer.storage.publish_captured(first),
        Ok(Published::default())
    );
    warm.acknowledged().unwrap();

    let tail = prepare(&storage, 102);
    let batch = tail.publication().unwrap();
    assert_eq!((batch.packs.len(), batch.objects.len()), (1, 1));
    let location = batch.objects[0];
    let first_connection_count = proxy.pids().len();
    let before_work = writer.diagnostics().unwrap();
    let mut admin = schema.admin();
    let before_state = state(&mut admin);
    proxy.arm(damage);
    let result = writer.storage.publish_captured(batch);
    let messages = proxy.disarm();
    let after_work = writer.diagnostics().unwrap();
    assert_eq!(
        proxy.pids().len(),
        first_connection_count,
        "the publication never reconnects or replays"
    );
    assert_eq!(before_work.connects, after_work.connects);
    match damage {
        None => {
            assert_eq!(result, Ok(Published::default()));
            assert!(messages.fired.is_none());
            assert_eq!(after_work.prepares, before_work.prepares);
            assert_eq!(after_work.round_trips - before_work.round_trips, 1);
        }
        Some((at, fault)) => {
            let fired = messages.fired.as_ref().expect("the armed fault fired");
            let clean = clean.unwrap();
            assert_eq!(fired.at, at);
            assert_reached(&clean.messages.log, &messages.log, at, "the publication");
            assert_eq!(before_state, clean.before, "the same setup");
            assert_eq!(fired.connection, session, "the writer's session carries it");
            if fault == Fault::HoldKill {
                assert_eq!(fired.killed, Some(true), "the target backend died");
            }
            if fault == Fault::Drop {
                // Dropping any reply prevents a complete acknowledgement,
                // even if the server committed before the connection closed.
                assert_eq!(result, Err(PersistenceError::Uncertain), "message {at}");
            } else {
                assert!(
                    matches!(result, Ok(_) | Err(PersistenceError::Uncertain)),
                    "message {at} {fired:?}: {result:?}"
                );
            }
            let pid = proxy.pids()[fired.connection].expect("the writer's backend pid");
            wait_backend_gone(&mut admin, pid);
            eprintln!(
                "captured_save_fault {fault:?} at {at} {} {result:?}, stored {}",
                fired.kind,
                state(&mut admin) != before_state
            );
        }
    }

    let after_state = state(&mut admin);
    let target_packs: i64 = admin
        .query_one(
            "SELECT count(*) FROM pack WHERE pack_id=$1",
            &[&location.pack_id],
        )
        .unwrap()
        .get(0);
    let mut located = Vec::new();
    control
        .storage
        .locate(&[first_id, location.object_id], &mut located)
        .unwrap();
    assert!(located
        .iter()
        .any(|found| found.location.object_id == first_id && found.pack.pack_id == first_pack));
    assert_eq!(
        located
            .iter()
            .filter(|found| found.location == location)
            .count() as i64,
        target_packs,
        "a pack and its sole new location are atomic"
    );
    match (target_packs, clean) {
        (0, _) => {
            assert!(result.is_err(), "a success must acknowledge stored data");
            assert_eq!(after_state, before_state);
        }
        (1, Some(clean)) => assert_eq!(after_state, clean.state),
        (1, None) => {
            assert_eq!(
                after_state[0] - before_state[0],
                location.canonical_length as i64
            );
            assert_eq!(
                after_state[1] - before_state[1],
                batch.packs[0].body().len() as i64
            );
            assert_eq!(after_state[3] - before_state[3], 1);
            assert_eq!(after_state[4] - before_state[4], 1);
        }
        _ => panic!("unexpected pack count {target_packs}"),
    }
    assert_eq!(control.history.branch_snapshot(branch).unwrap(), head);
    Sample {
        messages,
        before: before_state,
        state: after_state,
    }
}

fn sweep(tag: &str, fault: Fault) {
    let Some(url) = url() else { return };
    let (proxy, proxied_url) = FaultProxy::start(&url);
    let schema = Schema::new(url, tag);
    let control = schema.create(BINDING, CURSOR);
    let (_, branch, _) = project(&control.history, 1);
    let control = (&control, branch);
    let clean = sample(&schema, control, &proxy, &proxied_url, None, None);
    assert!(clean.messages.seen > 0);
    eprintln!(
        "captured_save_clean_messages {}",
        flight(&clean.messages.log)
    );
    for at in this_turn(tag, steps(&clean.messages.log, fault)) {
        sample(
            &schema,
            control,
            &proxy,
            &proxied_url,
            Some((at, fault)),
            Some(&clean),
        );
    }
}

#[test]
fn captured_save_drop_at_every_message() {
    sweep("capture_save_drop", Fault::Drop);
}

#[test]
fn captured_save_kill_at_every_message() {
    sweep("capture_save_kill", Fault::HoldKill);
}
