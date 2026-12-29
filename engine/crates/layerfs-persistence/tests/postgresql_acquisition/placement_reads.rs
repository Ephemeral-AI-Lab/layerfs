//! layerfs-project#448: placing a wide directory's children finds each child
//! by its key, with no statistics and with those of an earlier operation.
//!
//! The planner knows neither how many rows a window's arrays hold (a cached
//! plan expects ten) nor, without statistics that know the operation, how
//! many children its parent has (it expects one). A statement that lets it
//! read the parent's children and compare each with the window costs
//! (children) x (window) per window. The test places one directory in many
//! small windows and counts the rows read; no time is measured.
//!
//! Needs `LAYERFS_TEST_POSTGRES_URL`; NOT_RUN without it.
use crate::support::pg::{url, Schema};

use layerfs_content::{inode_leaf::InodeKind, ObjectId};
use layerfs_storage::port::acquisition::*;
use std::time::{Duration, Instant};

const BINDING: &[u8] = b"placement-reads-448";
const CURSOR: [u8; 32] = [49; 32];
/// One directory's files, and how many one unit places. PostgreSQL plans a
/// statement's first five runs for their own values, so most of the 60
/// windows run the cached plan.
const FILES: u64 = 6_000;
const WINDOW: usize = 100;
/// Index entries and sequentially scanned rows of `init_entry` read for each
/// placed child. Measured on PostgreSQL 17: 2 without statistics and 5 with an
/// earlier operation's; with the parent's children read again for every window,
/// 69 to 86 without statistics.
const READS_PER_CHILD: i64 = 20;

fn host(inode: u64) -> HostIdentity {
    HostIdentity {
        device: 1,
        inode,
        evidence: [4; EVIDENCE_BYTES],
    }
}

/// An operation holding the root and `FILES` files not placed yet.
fn filled(port: &dyn Acquisition) -> Owner {
    let owner = port
        .begin(&Begin {
            source_device: 1,
            source_inode: 2,
            stack: [3; 16],
            scope: ObjectId::for_bytes(b"scope"),
        })
        .unwrap();
    let entry = |n: u64| NewEntry {
        key: EntryKey {
            parent: (n != 0).then_some(0),
            name: name(n),
        },
        position: (n == 0).then_some(0),
        kind: match n {
            0 => InodeKind::Directory,
            _ => InodeKind::RegularFile,
        },
        metadata: layerfs_content::filesystem::tree::attribute::PortableMetadata {
            mode: if n == 0 { 0o755 } else { 0o644 },
            mtime_seconds: 0,
            mtime_nanoseconds: 0,
        },
        target_root: None,
        host_path: Some(path(n)),
        host: (n != 0).then(|| host(n)),
    };
    let rows: Vec<_> = (0..=FILES).map(entry).collect();
    for window in rows.chunks(2_000) {
        port.put_entries(owner, window).unwrap();
    }
    owner
}

fn name(n: u64) -> Vec<u8> {
    match n {
        0 => Vec::new(),
        _ => format!("f{n:05}").into_bytes(),
    }
}

fn path(n: u64) -> Vec<u8> {
    format!("/source/{n}").into_bytes()
}

/// Places every file in windows of `WINDOW`, each at its own position.
fn placed(port: &dyn Acquisition, owner: Owner) {
    let children: Vec<_> = (1..=FILES)
        .map(|n| Placed {
            name: name(n),
            position: n,
            host: Some((host(n), path(n))),
        })
        .collect();
    for (index, window) in children.chunks(WINDOW).enumerate() {
        let first = (index * WINDOW) as u64 + 1;
        let expected: Vec<u64> = (first..first + window.len() as u64).collect();
        assert_eq!(port.place_children(owner, 0, window), Ok(expected));
    }
}

/// Rows of `init_entry` read and updated so far.
fn counts(admin: &mut postgres::Client) -> (i64, i64) {
    let row = admin
        .query_one(
            "SELECT (t.seq_tup_read+(SELECT sum(i.idx_tup_read) FROM pg_stat_user_indexes i WHERE i.relid=t.relid))::bigint,t.n_tup_upd \
             FROM pg_stat_user_tables t WHERE t.schemaname=current_schema() AND t.relname='init_entry'",
            &[],
        )
        .unwrap();
    (row.get(0), row.get(1))
}

/// `counts` once a closed Store session has reported at least `updated`
/// updates and a read for each. A bounded wait.
fn reported(admin: &mut postgres::Client, before: (i64, i64), updated: i64) -> i64 {
    let started = Instant::now();
    loop {
        let now = counts(admin);
        let (read, wrote) = (now.0 - before.0, now.1 - before.1);
        if wrote >= updated && read >= updated {
            return read;
        }
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "the server counts {read} rows read and {wrote} updated, not {updated} (is track_counts on?)"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn placing_a_wide_directory_reads_each_child_a_few_times() {
    let Some(url) = url() else { return };
    let schema = Schema::new(url, "placement_reads");
    let mut admin = schema.admin();
    drop(schema.create(BINDING, CURSOR));
    // Autovacuum must not replace the statistics while the test runs.
    admin
        .batch_execute("ALTER TABLE init_entry SET (autovacuum_enabled=off)")
        .unwrap();
    for state in ["no statistics", "statistics of an earlier operation"] {
        let handles = schema.open(BINDING, CURSOR).unwrap();
        let port = &handles.acquisition;
        let owner = filled(port);
        let before = counts(&mut admin);
        placed(port, owner);
        let right: i64 = admin
            .query_one(
                "SELECT count(*) FROM init_entry WHERE operation_id=$1 AND parent_position=0 \
                 AND name=convert_to('f'||lpad(position::text,5,'0'),'UTF8') \
                 AND canonical_position=position AND host_identity IS NULL",
                &[&(owner.operation as i64)],
            )
            .unwrap()
            .get(0);
        assert_eq!(right, FILES as i64, "{state}");
        drop(handles);
        let read = reported(&mut admin, before, FILES as i64);
        eprintln!("placement_reads {read} for {FILES} children, {state}");
        assert!(
            read <= READS_PER_CHILD * FILES as i64,
            "{state}: {read} rows read for {FILES} children: a window reads the whole directory"
        );
        admin.batch_execute("ANALYZE init_entry").unwrap();
    }
}
