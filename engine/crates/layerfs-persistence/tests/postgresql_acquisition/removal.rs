//! layerfs-project#448: an Init's removal jobs (`discard`, `dispose`) read
//! their windows once, also with statistics of an earlier operation only.
//!
//! An Init that autovacuum analyzes on its way leaves statistics that know
//! only its own operation; the `TRUNCATE` of its release keeps them. The
//! planner then expects no row of any later operation, and a subquery it
//! may repeat for each row costs (rows left) x (window). The first test
//! makes that state with `ANALYZE` in the middle of an operation and counts
//! the rows the next operation reads; no time is measured. The second
//! checks which rows each job takes at the window's boundary, with and
//! without that state, and that SQLite gives the same answers.
//!
//! Needs `LAYERFS_TEST_POSTGRES_URL`; NOT_RUN without it.
use crate::{
    conninfo,
    support::{pg, Temp},
};

use layerfs_content::{inode_leaf::InodeKind, ObjectId};
use layerfs_persistence::{PersistenceConfig, SqliteAcquisitionSchema, SqliteHandles};
use layerfs_storage::{port::acquisition::*, StoragePolicy};
use std::time::{Duration, Instant};

const BINDING: &[u8] = b"acquisition-removal-448";
const CURSOR: [u8; 32] = [48; 32];
/// Files of the operation the statistics are gathered in, and of the one
/// after it. The second is large enough that its jobs hold thousands of
/// host files, and small enough that a quadratic read ends in seconds.
const ANALYZED: u64 = 6_000;
const FILES: u64 = 3_000;
/// Index entries and sequentially scanned rows an operation may read for
/// each working row it held, removal included. Measured on PostgreSQL 17: 8;
/// with the last host-file key found again for every host file, 2,229.
const READS_PER_ROW: i64 = 50;

fn entry(name: String, kind: InodeKind, position: u64) -> NewEntry {
    let file = kind == InodeKind::RegularFile;
    NewEntry {
        host_path: Some(format!("/source/{name}").into_bytes()),
        key: EntryKey {
            parent: (position != 0).then_some(0),
            name: name.into_bytes(),
        },
        position: Some(position),
        kind,
        metadata: layerfs_content::filesystem::tree::attribute::PortableMetadata {
            mode: if file { 0o644 } else { 0o755 },
            mtime_seconds: 0,
            mtime_nanoseconds: 0,
        },
        target_root: None,
        host: file.then_some(HostIdentity {
            device: 1,
            inode: position,
            evidence: [4; EVIDENCE_BYTES],
        }),
    }
}

/// An operation holding the root, `dirs` directories and `files` files: one
/// entry each, and one host file for each file.
fn filled(port: &dyn Acquisition, dirs: u64, files: u64) -> Owner {
    let owner = port
        .begin(&Begin {
            source_device: 1,
            source_inode: 2,
            stack: [3; 16],
            scope: ObjectId::for_bytes(b"scope"),
        })
        .unwrap();
    let mut rows = vec![entry(String::new(), InodeKind::Directory, 0)];
    rows.extend((1..=dirs).map(|n| entry(format!("d{n:05}"), InodeKind::Directory, n)));
    rows.extend(
        (dirs + 1..=dirs + files).map(|n| entry(format!("f{n:05}"), InodeKind::RegularFile, n)),
    );
    for window in rows.chunks(2_000) {
        port.put_entries(owner, window).unwrap();
    }
    owner
}

/// Records every file's root, as the import does before it removes the rows.
fn completed(port: &dyn Acquisition, owner: Owner, dirs: u64, files: u64) {
    let roots: Vec<_> = (dirs + 1..=dirs + files)
        .map(|n| (n, ObjectId::for_bytes(&n.to_be_bytes())))
        .collect();
    for window in roots.chunks(2_000) {
        port.complete_files(owner, window).unwrap();
    }
}

fn removed(port: &dyn Acquisition, owner: Owner) {
    while !port.dispose(owner, WRITE_WINDOW_ROWS).unwrap().released {}
}

/// Runs one operation with the working tables analyzed before its removal,
/// and checks that the statistics outlive it and know no other operation.
fn analyzed(port: &dyn Acquisition, admin: &mut postgres::Client) {
    // Autovacuum must not replace the statistics while the test runs.
    admin
        .batch_execute(
            "ALTER TABLE init_entry SET (autovacuum_enabled=off); \
             ALTER TABLE init_host_file SET (autovacuum_enabled=off)",
        )
        .unwrap();
    let owner = filled(port, 0, ANALYZED);
    completed(port, owner, 0, ANALYZED);
    admin
        .batch_execute("ANALYZE init_entry, init_host_file")
        .unwrap();
    removed(port, owner);
    let known: Vec<String> = admin
        .query(
            "SELECT most_common_vals::text FROM pg_stats WHERE schemaname=current_schema() \
             AND tablename IN ('init_entry','init_host_file') AND attname='operation_id'",
            &[],
        )
        .unwrap()
        .iter()
        .map(|row| row.get(0))
        .collect();
    assert_eq!(known, vec![format!("{{{}}}", owner.operation); 2]);
}

/// Index entries and sequentially scanned rows read so far in the two
/// working tables, once the closed sessions of `application` are gone: a
/// backend reports its counts before it leaves `pg_stat_activity`. A bounded
/// wait.
fn reads(admin: &mut postgres::Client, application: &str) -> i64 {
    let started = Instant::now();
    loop {
        let gone: bool = admin
            .query_one(
                "SELECT NOT EXISTS (SELECT 1 FROM pg_stat_activity WHERE application_name=$1)",
                &[&application],
            )
            .unwrap()
            .get(0);
        if gone {
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "a closed session still runs"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    admin
        .query_one(
            "SELECT ((SELECT sum(seq_tup_read) FROM pg_stat_user_tables WHERE schemaname=current_schema() \
             AND relname IN ('init_entry','init_host_file'))+(SELECT sum(idx_tup_read) FROM pg_stat_user_indexes \
             WHERE schemaname=current_schema() AND relname IN ('init_entry','init_host_file')))::bigint",
            &[],
        )
        .unwrap()
        .get(0)
}

#[test]
fn an_operation_after_an_analyzed_one_reads_its_rows_a_few_times() {
    let Some(url) = pg::url() else { return };
    let mut schema = pg::Schema::new(url, "removal_reads");
    let mut admin = schema.admin();
    // The Store's sessions carry the schema's name; the admin session does not.
    schema.url = conninfo::with_option(&schema.url, "application_name", &schema.name);
    let first = schema.create(BINDING, CURSOR);
    analyzed(&first.acquisition, &mut admin);
    drop(first);
    let before = reads(&mut admin, &schema.name);

    let second = schema.open(BINDING, CURSOR).unwrap();
    let owner = filled(&second.acquisition, 0, FILES);
    completed(&second.acquisition, owner, 0, FILES);
    let held = second.acquisition.work(owner).unwrap().held_rows as i64;
    assert_eq!(held, 1 + 2 * FILES as i64);
    removed(&second.acquisition, owner);
    drop(second);

    let read = reads(&mut admin, &schema.name) - before;
    eprintln!("removal_reads {read} of {held} rows");
    assert!(
        read >= held,
        "the server counted {read} reads of {held} rows"
    );
    assert!(
        read <= READS_PER_ROW * held,
        "{read} rows read for {held} held: a statement repeats a window for each row"
    );
}

/// The keys left, in the order jobs take them: entries, then host files.
fn left(admin: &mut postgres::Client) -> Vec<String> {
    admin
        .query(
            "SELECT k FROM (SELECT 1 AS t,parent_position AS p,name AS n,'e'||parent_position||encode(name,'hex') AS k FROM init_entry \
             UNION ALL SELECT 2,canonical_position,''::bytea,'h'||canonical_position FROM init_host_file) r ORDER BY t,p,n",
            &[],
        )
        .unwrap()
        .iter()
        .map(|row| row.get(0))
        .collect()
}

/// Directories and files, and the (entries, host files) each full job must
/// take: entries first, then as many host files as still fit.
type Case = (u64, u64, &'static [(usize, usize)]);
const CASES: [Case; 3] = [
    // The entries fill the first window exactly: no host file goes with them.
    (95, 4_000, &[(4_096, 0), (0, 4_000)]),
    // The second window holds both kinds, the third host files only.
    (0, 5_000, &[(4_096, 0), (905, 3_191), (0, 1_809)]),
    // Two windows of entries, then a full window and a rest of host files.
    (
        3_191,
        5_000,
        &[(4_096, 0), (4_096, 0), (0, 4_096), (0, 904)],
    ),
];

/// Every case's answers; `check` sees the keys taken after each job.
fn windows(port: &dyn Acquisition, mut check: impl FnMut(&str, usize)) -> Vec<String> {
    let mut answers = Vec::new();
    for (dirs, files, jobs) in CASES {
        let owner = filled(port, dirs, files);
        check("held", (1 + dirs + 2 * files) as usize);
        for (entries, hosts) in jobs {
            let job = port.dispose(owner, WRITE_WINDOW_ROWS).unwrap();
            assert_eq!(job.discarded.rows as usize, entries + hosts);
            check("job", entries + hosts);
            answers.push(format!("{job:?}"));
        }
        assert_eq!(port.work(owner), Err(AcquisitionError::Stale));
    }
    answers
}

#[test]
fn a_window_takes_entries_first_then_the_host_files_that_fit() {
    let Some(url) = pg::url() else { return };
    let schema = pg::Schema::new(url, "removal_windows");
    let handles = schema.create(BINDING, CURSOR);
    let mut admin = schema.admin();
    let mut answers = Vec::new();
    for stale in [false, true] {
        if stale {
            analyzed(&handles.acquisition, &mut admin);
        }
        let mut keys = Vec::new();
        answers.push(windows(&handles.acquisition, |step, rows| {
            let now = left(&mut admin);
            if step == "held" {
                assert_eq!(now.len(), rows);
            } else {
                assert!(now == keys[rows..], "the {rows} lowest keys went");
            }
            keys = now;
        }));
        assert!(keys.is_empty());
    }
    let temp = Temp::new("removal-windows");
    let sqlite = SqliteHandles::create(
        PersistenceConfig::sqlite(temp.join("store.sqlite"))
            .with_sqlite_acquisition(SqliteAcquisitionSchema::Tables),
        StoragePolicy::frozen_default(),
        &pg::catalog(BINDING, CURSOR, 3),
    )
    .unwrap();
    let expected = windows(&sqlite.acquisition, |_, _| ());
    assert_eq!(answers, [expected.clone(), expected]);
}
