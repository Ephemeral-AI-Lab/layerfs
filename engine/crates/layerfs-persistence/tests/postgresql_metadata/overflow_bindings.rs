//! Overflow binding transactions preserve the ordinary append blocks and sequence numbers,
//! and the lookup aids (hint blocks, file digests) take no Store lane row.
//! Needs `LAYERFS_TEST_POSTGRES_URL`; NOT_RUN without it.
use crate::chains;

#[test]
fn overflow_binding_appends_keep_three_ordered_acknowledgements_in_four_trips() {
    use layerfs_history::{BindingHint, HistoryCatalog};
    let Some(url) = chains::url() else {
        return;
    };
    let ordinary = chains::Store::new(&url, "ordinary_binding_batches");
    let overflow = chains::Store::new(&url, "overflow_binding_batches");
    let blocks = |store: &chains::Store| -> Vec<(i64, i64, Vec<u8>)> {
        store
            .admin()
            .query(
                "SELECT grp,seq,body FROM binding_hint_block ORDER BY grp,seq",
                &[],
            )
            .unwrap()
            .iter()
            .map(|row| (row.get(0), row.get(1), row.get(2)))
            .collect()
    };

    let rows: Vec<_> = (0..10_000)
        .map(|index| BindingHint {
            child: 64 + (index % 1024) as u64,
            parent: 1 + (index / 1024) as u64,
            name: format!("entry-{index:05}").into_bytes(),
        })
        .collect();
    let provider = &overflow.handles.storage;
    let before = provider.diagnostics().unwrap();
    for (index, rows) in rows.chunks(4096).enumerate() {
        ordinary.handles.history.record_bindings(rows).unwrap();
        let previous = provider.diagnostics().unwrap();
        overflow
            .handles
            .history
            .record_overflow_bindings(rows)
            .unwrap();
        let work = provider.diagnostics().unwrap().since(&previous);
        assert_eq!(work.round_trips, if index == 0 { 2 } else { 1 });
        assert_eq!(work.prepares, u64::from(index == 0));
        assert_eq!(work.write_commits, 1);
        assert_eq!(blocks(&overflow), blocks(&ordinary));
    }
    let work = provider.diagnostics().unwrap().since(&before);
    assert_eq!(
        (
            work.round_trips,
            work.prepares,
            work.write_transactions,
            work.write_commits
        ),
        (4, 1, 3, 3)
    );
    println!("BINDING_OVERFLOW_PARITY trips=4 prepares=1 committed=3 rows=10000");
}

/// 1,024 groups with nine blocks each: more than the 8,192 blocks that one
/// statement reads, so the rest follows in a second one.
#[test]
fn the_hints_of_many_inodes_are_read_in_parts() {
    use layerfs_history::{BindingHint, HistoryCatalog};
    let Some(url) = chains::url() else {
        return;
    };
    let store = chains::Store::new(&url, "binding_parts");
    let hint = |group: u64, parent: u64| BindingHint {
        child: group * 64 + 5,
        parent,
        name: b"name".to_vec(),
    };
    for parent in 1..=9 {
        let hints: Vec<_> = (1..=1024).map(|group| hint(group, parent)).collect();
        store.handles.history.record_bindings(&hints).unwrap();
    }
    let provider = &store.handles.storage;
    let read = |groups: u64| {
        let asked: Vec<u64> = (1..=groups).map(|group| group * 64 + 5).collect();
        let before = provider.diagnostics().unwrap();
        let found = store.handles.history.bindings_of_many(&asked).unwrap();
        let work = provider.diagnostics().unwrap().since(&before);
        assert_eq!(found.len() as u64, groups);
        for (group, hints) in (1..=groups).zip(found.into_values()) {
            let all: Vec<_> = (1..=9).map(|parent| hint(group, parent)).collect();
            assert_eq!(hints, all, "group {group}");
        }
        work.round_trips - work.prepares
    };
    assert_eq!(read(100), 1);
    assert_eq!(read(1024), 2);
}

/// Each part of a read of recent bindings is one statement: it starts with the
/// newest blocks of every group and goes on below those it gave.
#[test]
fn recent_bindings_take_one_statement_a_part() {
    use layerfs_history::{BindingHint, HistoryCatalog, RecentBindings};
    let Some(url) = chains::url() else {
        return;
    };
    let store = chains::Store::new(&url, "binding_recent");
    let hint = |group: u64, project: u64, child: u64| BindingHint {
        child: group * 64 + child,
        parent: project,
        name: format!("{child}-of-{project}").into_bytes(),
    };
    for project in 1..=100 {
        let hints: Vec<_> = (1..=3)
            .flat_map(|group| (0..60).map(move |child| (group, child)))
            .map(|(group, child)| hint(group, project, child))
            .collect();
        store.handles.history.record_bindings(&hints).unwrap();
    }
    let provider = &store.handles.storage;
    let asked: Vec<u64> = [1, 2, 3, 70].map(|group| group * 64 + 7).to_vec();
    let (mut read, mut given, mut parts) = (RecentBindings::default(), vec![0; 4], Vec::new());
    while !read.ended() {
        let before = provider.diagnostics().unwrap();
        let found = (store.handles.history)
            .recent_bindings(&asked, &mut read)
            .unwrap();
        let work = provider.diagnostics().unwrap().since(&before);
        assert_eq!(work.round_trips - work.prepares, 1);
        for ((index, given), hints) in given.iter_mut().enumerate().zip(found.values()) {
            let last = 100 - *given;
            let first = last - hints.len() as u64;
            let newest: Vec<_> = (first + 1..=last)
                .map(|project| hint(index as u64 + 1, project, 7))
                .collect();
            assert_eq!(*hints, newest, "group {index}");
            *given += hints.len() as u64;
        }
        parts.push(given.clone());
    }
    assert_eq!(given, [100, 100, 100, 0]);
    assert!(
        (4..20).contains(&parts[0][0]) && parts.len() == 2,
        "{parts:?}"
    );
}

/// Binding hints and file digests are lookup aids beside the objects: none
/// takes the Store's lane row. With another session holding that row, a
/// digest write, a hint write, an overflow batch of `HINT_BATCH_ROWS` rows
/// in its one flight and one row past that limit (the ordinary transaction)
/// all answer at once and are kept; a lane write would wait for `lock_timeout`
/// and answer `Busy`. The flight is known by its round trips: one, or two
/// with a first prepare.
#[test]
fn lookup_aids_take_no_store_lane() {
    use layerfs_history::{FileDigest, HistoryCatalog, HistoryCatalogConfig};
    use layerfs_persistence::{PostgresHandles, PostgresSelection, HINT_BATCH_ROWS};
    use layerfs_storage::StoragePolicy;
    let Some(url) = chains::url() else {
        return;
    };
    let name = format!("lfs758_off_lane_{}", std::process::id());
    chains::drop_schema(&url, &name);
    let mut selection = PostgresSelection::new(&url, &name);
    selection.lock_timeout_ms = 300;
    let handles = PostgresHandles::create(
        &selection,
        StoragePolicy::frozen_default(),
        &HistoryCatalogConfig {
            binding_key: chains::BINDING.to_vec(),
            cursor_key: chains::CURSOR,
            incarnation: 3,
        },
    )
    .expect("create");
    let store = chains::Store {
        url: url.clone(),
        name,
        selection,
        handles,
        keep: false,
        observer: Default::default(),
    };
    let (floor, catalog) = (
        StoragePolicy::frozen_default().small_file_threshold_bytes(),
        &store.handles.history,
    );
    let digests: Vec<FileDigest> = (0..1024u64)
        .map(|index| FileDigest {
            root: [1; 32],
            length: floor + index,
            digest: key(index),
        })
        .collect();
    let mut holder = store.admin();
    holder
        .batch_execute("BEGIN; SELECT 1 FROM store_lane WHERE id = 1 FOR UPDATE")
        .unwrap();
    catalog.record_file_digests(&digests).unwrap();
    catalog.record_bindings(&aid_hints(2_000, "small")).unwrap();
    let provider = &store.handles.storage;
    let before = provider.diagnostics().unwrap();
    catalog
        .record_overflow_bindings(&aid_hints(HINT_BATCH_ROWS, "flight"))
        .unwrap();
    let work = provider.diagnostics().unwrap().since(&before);
    assert_eq!(work.write_commits, 1);
    assert!(work.round_trips <= 2, "{} round trips", work.round_trips);
    catalog
        .record_overflow_bindings(&aid_hints(HINT_BATCH_ROWS + 1, "past"))
        .unwrap();
    holder.batch_execute("ROLLBACK").unwrap();
    assert_eq!(store.scalar("SELECT count(*) FROM file_digest"), 1024);
    // An independent digest writer can now hold this row while we hold the
    // lane. Its idle timeout bounds this test even if our lock timeout fails.
    {
        let _lane = catalog.publish_lane().unwrap();
        holder
            .batch_execute(
                "BEGIN; SET LOCAL idle_in_transaction_session_timeout = 3000; \
                 SELECT 1 FROM file_digest ORDER BY digest, length LIMIT 1 FOR UPDATE",
            )
            .unwrap();
        let result = catalog.record_file_digests(&digests[..1]);
        assert!(
            matches!(result, Err(layerfs_history::HistoryError::Busy)),
            "{result:?}"
        );
        holder.batch_execute("ROLLBACK").unwrap();
        catalog.record_file_digests(&digests[..1]).unwrap();
    }
    let named = |tag: &str, index: usize| {
        catalog
            .bindings_of(64 + (index % 1024) as u64)
            .unwrap()
            .iter()
            .any(|hint| hint.name == format!("{tag}-{index}").into_bytes())
    };
    assert!(
        named("flight", HINT_BATCH_ROWS - 1)
            && named("past", HINT_BATCH_ROWS)
            && named("small", 1_999)
    );
}

/// Digest writers take no lane, so two of them meet on rows. Every call is
/// ordered over all of its rows before it is cut: two calls whose windows
/// hold the same rows in opposite orders both commit, and a content named
/// again in a later window keeps the later root. The meeting is made, not
/// hoped for: an administrator holds the first row in key order, so both
/// writers wait on that one row of `file_digest` at once and are released
/// together over the 2,000 rows they share. On the parent commit the second
/// writer waits for the lane row instead, behind the first, so this fails
/// there; with the lane, two such writers cannot meet.
#[test]
fn digest_writers_in_reverse_order_do_not_deadlock() {
    use layerfs_history::{FileDigest, HistoryCatalog};
    use layerfs_storage::StoragePolicy;
    use std::time::{Duration, Instant};
    let Some(url) = chains::url() else {
        return;
    };
    let store = chains::Store::new(&url, "digest_writers");
    let other = store.open();
    let floor = StoragePolicy::frozen_default().small_file_threshold_bytes();
    let row = |index: u64, root: u8| FileDigest {
        root: [root; 32],
        length: floor,
        digest: key(index),
    };
    let (high, low): (Vec<_>, Vec<_>) = (
        (1000..2000).rev().map(|index| row(index, 1)).collect(),
        (0..1000).rev().map(|index| row(index, 1)).collect(),
    );
    let (mut first, mut second) = (high.clone(), low.clone());
    first.extend(&low);
    second.extend(&high);
    let (one, two) = (&store.handles.history, &other.history);
    // The row each call locks first: it exists, so each waits for it.
    one.record_file_digests(&[row(0, 1)]).unwrap();
    let mut blocker = store.admin();
    blocker.batch_execute("BEGIN").unwrap();
    blocker
        .query_one(
            "SELECT 1 FROM file_digest WHERE digest=$1 AND length=$2 FOR UPDATE",
            &[&key(0).to_vec(), &(floor as i64)],
        )
        .unwrap();
    // Sessions waiting for a row of `file_digest`: the first waits for the
    // transaction that holds the row, the next for that waiter's tuple lock.
    let waiting = |admin: &mut postgres::Client| -> i64 {
        admin
            .query_one(
                "SELECT count(*) FROM pg_stat_activity a WHERE a.datname = current_database() AND a.wait_event_type = 'Lock' \
                 AND a.pid <> pg_backend_pid() AND EXISTS (SELECT 1 FROM pg_locks l \
                 WHERE l.pid = a.pid AND l.locktype = 'tuple' \
                 AND l.relation = 'file_digest'::regclass)",
                &[],
            )
            .unwrap()
            .get(0)
    };
    let (mut met, mut held) = (0, Vec::<String>::new());
    std::thread::scope(|scope| {
        let writes = [
            scope.spawn(|| one.record_file_digests(&first)),
            scope.spawn(|| two.record_file_digests(&second)),
        ];
        let started = Instant::now();
        let mut observer = store.admin();
        while met < 2 && started.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(5));
            met = waiting(&mut observer);
        }
        if met < 2 {
            held = observer
                .query(
                    "SELECT l.pid, l.locktype, l.mode, l.granted, \
                     coalesce(l.relation::regclass::text, l.transactionid::text, '') \
                     FROM pg_locks l JOIN pg_stat_activity a ON a.pid = l.pid \
                     WHERE a.datname = current_database() AND a.wait_event_type = 'Lock' \
                     ORDER BY l.pid, l.granted",
                    &[],
                )
                .unwrap()
                .iter()
                .map(|row| {
                    format!(
                        "pid {} {} {} granted={} {}",
                        row.get::<_, i32>(0),
                        row.get::<_, String>(1),
                        row.get::<_, String>(2),
                        row.get::<_, bool>(3),
                        row.get::<_, String>(4)
                    )
                })
                .collect();
        }
        // Released together, the writers race over every row they share.
        blocker.batch_execute("ROLLBACK").unwrap();
        for write in writes {
            write.join().unwrap().unwrap();
        }
    });
    assert!(
        met == 2,
        "both digest writers wait on file_digest at once; locks waited for: {held:#?}"
    );
    let mut rows: Vec<_> = (0..1100u64).map(|index| row(index, 1)).collect();
    rows[1050] = row(0, 2);
    one.record_file_digests(&rows).unwrap();
    let root = |index: u64| {
        let row = row(index, 0);
        store
            .admin()
            .query_one(
                "SELECT root FROM file_digest WHERE digest=$1 AND length=$2",
                &[&row.digest.to_vec(), &(floor as i64)],
            )
            .unwrap()
            .get::<_, Vec<u8>>(0)
    };
    assert_eq!(root(0), vec![2u8; 32]);
    assert_eq!(root(1099), vec![1u8; 32]);
}

/// Taking no lane loses no fence. On a Store that moved to a later
/// generation, a digest write, a hint write, an overflow batch's flight and
/// one past a flight's rows each refuse `StaleStore` and leave nothing. The
/// fence is the same with a lane row, so this passes on the parent commit.
#[test]
fn a_moved_generation_refuses_the_lookup_aids() {
    use layerfs_history::{FileDigest, HistoryCatalog, HistoryError};
    use layerfs_storage::StoragePolicy;
    let Some(url) = chains::url() else {
        return;
    };
    let store = chains::Store::new(&url, "aid_fence");
    let stale = store.open();
    let floor = StoragePolicy::frozen_default().small_file_threshold_bytes();
    store
        .admin()
        .batch_execute("UPDATE history_meta SET catalog_incarnation=catalog_incarnation+1")
        .unwrap();
    let refused = |outcome: layerfs_history::HistoryResult<()>| {
        assert!(
            matches!(outcome, Err(HistoryError::StaleStore)),
            "{outcome:?}"
        )
    };
    refused(stale.history.record_file_digests(&[FileDigest {
        root: [1; 32],
        length: floor,
        digest: key(0),
    }]));
    refused(stale.history.record_bindings(&aid_hints(10, "fence")));
    let (batch, one_past) = (
        aid_hints(layerfs_persistence::HINT_BATCH_ROWS, "fence"),
        aid_hints(layerfs_persistence::HINT_BATCH_ROWS + 1, "fence"),
    );
    refused(stale.history.record_overflow_bindings(&batch));
    refused(stale.history.record_overflow_bindings(&one_past));
    assert_eq!(store.scalar("SELECT count(*) FROM file_digest"), 0);
    assert_eq!(store.scalar("SELECT count(*) FROM binding_hint_block"), 0);
}

/// Inside a lane this thread holds, a hint write is a nested write: like
/// every write of a held lane it takes the barrier shared, and its `COMMIT`
/// checks that the lane is still held (`lane_liveness` covers that for any
/// such write). Two things are seen here. The write is not refused while the
/// lane is held, where a write that took the lane row itself would wait for
/// its own lane and answer `Busy`. And it is the lane that it needs: once the
/// lane's backend is terminated, with the hold still kept, the next hint
/// write answers `OwnershipUnavailable` (`Closed`, from its failed lane
/// check) and lands nothing. Taken as it is outside a lane (`Mode::Admit`,
/// which waits for no lane and checks none), that write would answer `Ok`
/// and keep its hint. Hints were written inside a lane before they left it,
/// so this passes on the parent commit as well.
#[test]
fn hints_inside_a_held_lane_are_a_nested_write() {
    use layerfs_history::{BindingHint, HistoryCatalog, HistoryError};
    use std::time::{Duration, Instant};
    let Some(url) = chains::url() else {
        return;
    };
    let store = chains::Store::new(&url, "aid_nested");
    let hint = |child: u64, name: &[u8]| BindingHint {
        child,
        parent: 1,
        name: name.to_vec(),
    };
    let kept = hint(70, b"nested");
    let late = hint(71, b"after the lane's backend ended");
    let lane = store.handles.history.publish_lane().unwrap();
    store
        .handles
        .history
        .record_bindings(&[kept.clone()])
        .unwrap();
    // The lane connection is this Store's backend sitting idle in a
    // transaction that holds a row lock on store_lane.
    let mut admin = store.admin();
    let ended: i64 = admin
        .query_one(
            "SELECT count(*) FILTER (WHERE pg_terminate_backend(a.pid)) FROM pg_stat_activity a \
             WHERE a.datname = current_database() AND a.state = 'idle in transaction' AND a.pid <> pg_backend_pid() \
             AND EXISTS (SELECT 1 FROM pg_locks l WHERE l.pid = a.pid AND l.database = a.datid AND l.locktype = 'relation' \
             AND l.relation = 'store_lane'::regclass)",
            &[],
        )
        .unwrap()
        .get(0);
    assert_eq!(ended, 1, "exactly the lane connection is terminated");
    let until = Instant::now() + Duration::from_secs(10);
    while admin
        .query_one(
            "SELECT count(*) FROM pg_locks l WHERE l.locktype = 'relation' \
             AND l.database = (SELECT oid FROM pg_database WHERE datname = current_database()) \
             AND l.relation = 'store_lane'::regclass AND l.pid <> pg_backend_pid()",
            &[],
        )
        .unwrap()
        .get::<_, i64>(0)
        != 0
    {
        assert!(Instant::now() < until, "the lane backend ends");
        std::thread::sleep(Duration::from_millis(20));
    }
    // The hold is still kept: the nested write checks its lane, finds it
    // gone and writes nothing.
    let nested = store.handles.history.record_bindings(&[late.clone()]);
    assert!(
        matches!(&nested, Err(HistoryError::OwnershipUnavailable)),
        "{nested:?}"
    );
    assert!(
        store.handles.history.bindings_of(71).unwrap().is_empty(),
        "the refused write landed nothing"
    );
    drop(lane);
    assert_eq!(store.handles.history.bindings_of(70).unwrap(), vec![kept]);
}

/// A content's 32 bytes, in the order the Store orders keys: `index` big-endian.
fn key(index: u64) -> [u8; 32] {
    let mut digest = [0u8; 32];
    digest[24..].copy_from_slice(&index.to_be_bytes());
    digest
}

/// `rows` binding hints with distinct names `{tag}-{index}` over 1,024 inode
/// serials, 16 groups: a block a group at most.
fn aid_hints(rows: usize, tag: &str) -> Vec<layerfs_history::BindingHint> {
    (0..rows)
        .map(|index| layerfs_history::BindingHint {
            child: 64 + (index % 1024) as u64,
            parent: 1 + (index / 1024) as u64,
            name: format!("{tag}-{index}").into_bytes(),
        })
        .collect()
}
