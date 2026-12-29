//! The small transactions of a Save as one message each
//! (`backend/postgresql/session/alone.rs`): the block its ids come from, and
//! the return of the ordinals it did not use.
//!
//! * The answers are the transaction's: blocks follow each other, both of
//!   one request are taken or none, a block past the last id is refused
//!   `Capacity`, ordinals go back only while they still end the counter.
//! * One round trip each, one committed write; the similarity ring is one
//!   read of one round trip.
//! * Writers at the same time never get the same id.
//! * A statement of it that runs outside its transaction writes nothing.
//! * A dropped connection and a killed backend at every server message: the
//!   counters moved by the whole block or not at all, a success names
//!   exactly the block taken, a dropped reply answers `Uncertain`, and
//!   nothing is sent again.
//!
//! Needs `LAYERFS_TEST_POSTGRES_URL`; NOT_RUN without it.
use crate::support::pg::fault_proxy::{assert_reached, steps, Fault, FaultProxy};
use crate::support::pg::{url, Schema};
use layerfs_persistence::{PostgresHandles, PostgresSelection, SqlWork};
use layerfs_storage::port::{
    PackPersistence, PersistenceError, Publication, Published, Reserve, Reserved,
};

const BINDING: &[u8] = b"alone-message";
const CURSOR: [u8; 32] = [85; 32];

fn work(handles: &PostgresHandles) -> SqlWork {
    handles.diagnostics().unwrap()
}

fn take(
    handles: &PostgresHandles,
    packs: usize,
    ordinals: usize,
) -> Result<(i64, u32), PersistenceError> {
    let Reserved {
        first_pack_id,
        first_ordinal,
    } = handles.storage.reserve(Reserve { packs, ordinals })?;
    Ok((first_pack_id, first_ordinal))
}

fn give_back(
    handles: &PostgresHandles,
    first: u32,
    count: usize,
) -> Result<Published, PersistenceError> {
    handles.storage.publish(&Publication {
        release_ordinals: Some((first, count)),
        ..Default::default()
    })
}

/// The next pack id and the next ordinal.
fn counters(schema: &Schema) -> (i64, i64) {
    let sql = "SELECT next_pack_id,next_ordinal FROM store_policy WHERE id=1";
    let row = schema.admin().query_one(sql, &[]).unwrap();
    (row.get(0), row.get(1))
}

fn set(schema: &Schema, assignment: &str) {
    let sql = format!("UPDATE store_policy SET {assignment} WHERE id=1");
    schema.admin().batch_execute(&sql).unwrap();
}

#[test]
fn ids_are_taken_and_given_back_in_one_message_each() {
    let Some(url) = url() else { return };
    let schema = Schema::new(url, "alone_ids");
    let handles = schema.create(BINDING, CURSOR);
    handles.storage.prepare_sdk_writes().unwrap();
    let (pack, ordinal) = counters(&schema);
    let one = |what: &str, call: &mut dyn FnMut()| {
        let before = work(&handles);
        call();
        let after = work(&handles);
        assert_eq!(after.round_trips - before.round_trips, 1, "{what}");
        assert_eq!(after.prepares, before.prepares, "{what}: prepared ahead");
        assert_eq!(after.write_commits - before.write_commits, 1, "{what}");
        assert_eq!(after.rollbacks, before.rollbacks, "{what}");
    };
    one("both", &mut || {
        assert_eq!(take(&handles, 3, 10), Ok((pack, ordinal as u32)));
    });
    one("packs alone", &mut || {
        assert_eq!(take(&handles, 2, 0), Ok((pack + 3, 0)));
    });
    one("ordinals alone", &mut || {
        assert_eq!(take(&handles, 0, 5), Ok((0, ordinal as u32 + 10)));
    });
    assert_eq!(counters(&schema), (pack + 5, ordinal + 15));
    // The last four of the five go back; those before them stay taken.
    let tail = ordinal as u32 + 11;
    one("the unused end", &mut || {
        assert_eq!(give_back(&handles, tail, 4), Ok(Published::default()));
    });
    assert_eq!(counters(&schema), (pack + 5, ordinal + 11));
    // Ordinals that no longer end the counter do not.
    for (first, count) in [(tail, 4), (ordinal as u32, 5)] {
        assert_eq!(give_back(&handles, first, count), Ok(Published::default()));
        assert_eq!(counters(&schema), (pack + 5, ordinal + 11));
    }
    assert_eq!(schema.barrier_keys(), 0);
    // The similarity ring is one read, outside a transaction.
    handles.storage.signatures(&mut Vec::new()).unwrap();
    let before = work(&handles);
    handles.storage.signatures(&mut Vec::new()).unwrap();
    let after = work(&handles);
    assert_eq!(after.round_trips - before.round_trips, 1);
    assert_eq!(after.transactions, before.transactions);
}

#[test]
fn a_block_past_the_last_id_is_refused_and_takes_nothing() {
    let Some(url) = url() else { return };
    let schema = Schema::new(url, "alone_capacity");
    let handles = schema.create(BINDING, CURSOR);
    let (pack, _) = counters(&schema);
    let last = (1_i64 << 32) - 4;
    set(&schema, &format!("next_ordinal={last}"));
    let status = "Capacity".to_owned();
    let refused = Err(PersistenceError::Refused { status });
    assert_eq!(take(&handles, 1, 5), refused, "neither of the two");
    assert_eq!(counters(&schema), (pack, last));
    assert_eq!(take(&handles, 1, 4), Ok((pack, last as u32)), "the last");
    assert_eq!(take(&handles, 1, 1), refused);
    assert_eq!(take(&handles, 1, 0), Ok((pack + 1, 0)), "packs still go");
    set(&schema, &format!("next_pack_id={}", i64::MAX - 1));
    assert_eq!(take(&handles, 2, 0), refused);
    assert_eq!(counters(&schema), (i64::MAX - 1, 1 << 32));
}

#[test]
fn writers_at_the_same_time_get_ids_of_their_own() {
    const WRITERS: usize = 6;
    const TAKES: usize = 40;
    let Some(url) = url() else { return };
    let schema = Schema::new(url, "alone_writers");
    drop(schema.create(BINDING, CURSOR));
    let (pack, ordinal) = counters(&schema);
    let mut taken: Vec<(i64, i64)> = std::thread::scope(|scope| {
        let writers: Vec<_> = (0..WRITERS)
            .map(|writer| {
                let handles = schema.open(BINDING, CURSOR).unwrap();
                scope.spawn(move || {
                    let mut mine = Vec::new();
                    for at in 0..TAKES {
                        let (pack, ordinal) = take(&handles, 2, 3).unwrap();
                        mine.push((pack, i64::from(ordinal)));
                        // Some give their end back at once, if they still can.
                        if (at + writer) % 3 == 0 {
                            give_back(&handles, ordinal + 2, 1).unwrap();
                            mine.last_mut().unwrap().1 = i64::from(ordinal);
                        }
                    }
                    mine
                })
            })
            .collect();
        writers
            .into_iter()
            .flat_map(|writer| writer.join().unwrap())
            .collect()
    });
    let count = (WRITERS * TAKES) as i64;
    assert_eq!(counters(&schema).0, pack + 2 * count, "no pack id lost");
    taken.sort_unstable();
    let packs: Vec<i64> = taken.iter().map(|(pack, _)| *pack).collect();
    let expected: Vec<i64> = (0..count).map(|at| pack + 2 * at).collect();
    assert_eq!(packs, expected, "each pair of pack ids once");
    // The first two ordinals of every block are its writer's alone; the
    // third may have been given back and taken by the next.
    let mut ordinals: Vec<i64> = taken.iter().map(|(_, first)| *first).collect();
    ordinals.sort_unstable();
    assert_eq!(ordinals[0], ordinal);
    assert!(ordinals.windows(2).all(|two| two[1] - two[0] >= 2));
    assert!(counters(&schema).1 <= ordinal + 3 * count);
}

#[test]
fn a_store_replaced_meanwhile_gives_no_ids() {
    let Some(url) = url() else { return };
    let schema = Schema::new(url, "alone_stale");
    let handles = schema.create(BINDING, CURSOR);
    let counted = counters(&schema);
    let next = "UPDATE history_meta SET catalog_incarnation=catalog_incarnation+1";
    schema.admin().batch_execute(next).unwrap();
    let before = work(&handles);
    let taken = take(&handles, 1, 1);
    assert!(taken.is_err(), "{taken:?}");
    assert!(give_back(&handles, 1, 1).is_err());
    assert_eq!(counters(&schema), counted);
    assert_eq!(work(&handles).write_commits, before.write_commits);
}

#[test]
fn a_statement_outside_its_transaction_writes_nothing() {
    let Some(url) = url() else { return };
    let schema = Schema::new(url, "alone_token");
    drop(schema.create(BINDING, CURSOR));
    let counted = counters(&schema);
    let mut admin = schema.admin();
    for sql in layerfs_persistence::internals::postgresql_alone_texts(&schema.name) {
        let sql = sql.replace("$1", "1").replace("$2", "1");
        let sql = sql.replace("$3::bigint", "4294967296::bigint");
        let sql = sql
            .replace("$3::text", "'t'::text")
            .replace("$4::text", "'t'::text");
        assert!(!sql.contains('$'), "{sql}");
        let answer = admin
            .batch_execute(&sql)
            .map_err(|error| error.code().cloned());
        assert_eq!(
            answer,
            Err(Some(postgres::error::SqlState::DIVISION_BY_ZERO))
        );
        assert_eq!(counters(&schema), counted, "{sql}");
        // With the token of its transaction it writes.
        let begun = "BEGIN; SELECT set_config('layerfs.attempt','t',true)";
        admin
            .batch_execute(&format!("{begun}; {sql}; ROLLBACK"))
            .unwrap();
    }
}

/// One block of 2 packs and 4 ordinals, or the return of the 4, through the
/// proxy with `damage`: the answer, the counters before and after, and the
/// messages it caused.
type Sample = (
    Result<(i64, u32), PersistenceError>,
    (i64, i64),
    (i64, i64),
    Vec<(usize, char)>,
);
fn sample(
    schema: &Schema,
    proxy: &FaultProxy,
    proxied: &str,
    returns: bool,
    damage: Option<(u64, Fault)>,
) -> Sample {
    let selection = PostgresSelection::new(proxied, &schema.name);
    let handles = PostgresHandles::open_writable(&selection, BINDING, CURSOR).unwrap();
    handles.storage.prepare_sdk_writes().unwrap();
    let block = take(&handles, 2, 4).unwrap();
    let before = counters(schema);
    let connections = proxy.pids().len();
    proxy.arm(damage);
    let answer = match returns {
        true => give_back(&handles, block.1, 4).map(|_| block),
        false => take(&handles, 2, 4),
    };
    let window = proxy.disarm();
    assert_eq!(proxy.pids().len(), connections, "no reconnect or replay");
    if let Some((at, fault)) = damage {
        let fired = window.fired.as_ref().expect("the armed fault fired");
        if fault == Fault::Drop {
            assert_eq!(answer, Err(PersistenceError::Uncertain), "message {at}");
        }
        if let Some(pid) = proxy.pids()[fired.connection] {
            gone(schema, pid);
        }
    }
    drop(handles);
    (answer, before, counters(schema), window.log)
}

fn gone(schema: &Schema, pid: i32) {
    let sql = "SELECT count(*) FROM pg_stat_activity WHERE pid=$1";
    let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut admin = schema.admin();
    while admin.query_one(sql, &[&pid]).unwrap().get::<_, i64>(0) > 0 {
        assert!(
            std::time::Instant::now() < until,
            "backend {pid} still runs"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

fn sweep(tag: &str, returns: bool, fault: Fault, exhaustive: bool) {
    let Some(url) = url() else { return };
    let (proxy, proxied) = FaultProxy::start(&url);
    let schema = Schema::new(url, tag);
    drop(schema.create(BINDING, CURSOR));
    // The counters after the call took or returned the whole block.
    let moved = |(pack, ordinal): (i64, i64)| match returns {
        true => (pack, ordinal - 4),
        false => (pack + 2, ordinal + 4),
    };
    let (answer, before, after, clean) = sample(&schema, &proxy, &proxied, returns, None);
    assert!(answer.is_ok(), "{answer:?}");
    assert_eq!(after, moved(before));
    let cuts = if exhaustive {
        (0..clean.len() as u64).collect()
    } else {
        steps(&clean, fault)
    };
    assert!(!cuts.is_empty());
    for at in cuts {
        let damage = Some((at, fault));
        let (answer, before, after, log) = sample(&schema, &proxy, &proxied, returns, damage);
        if !exhaustive {
            assert_reached(&clean, &log, at, tag);
        }
        eprintln!("{tag} {fault:?} at {at}: {answer:?}, {before:?} -> {after:?}");
        match answer {
            Ok(block) => {
                assert_eq!(after, moved(before), "message {at}");
                if !returns {
                    assert_eq!(block, (before.0, before.1 as u32), "message {at}");
                }
            }
            Err(PersistenceError::Uncertain) => {
                assert!(after == before || after == moved(before), "message {at}")
            }
            Err(other) => assert_eq!(after, before, "a refusal writes nothing: {other:?}"),
        }
        assert_eq!(schema.barrier_keys(), 0, "message {at}");
    }
}

#[test]
fn a_block_cut_at_reply_boundaries() {
    sweep("alone_take_drop", false, Fault::Drop, false);
    sweep("alone_take_kill", false, Fault::HoldKill, false);
}

#[test]
#[ignore = "load: tools/run_tests.py load"]
fn a_block_cut_at_every_message() {
    sweep("alone_take_drop", false, Fault::Drop, true);
    sweep("alone_take_kill", false, Fault::HoldKill, true);
}

#[test]
fn a_return_cut_at_reply_boundaries() {
    sweep("alone_back_drop", true, Fault::Drop, false);
    sweep("alone_back_kill", true, Fault::HoldKill, false);
}

#[test]
#[ignore = "load: tools/run_tests.py load"]
fn a_return_cut_at_every_message() {
    sweep("alone_back_drop", true, Fault::Drop, true);
    sweep("alone_back_kill", true, Fault::HoldKill, true);
}
