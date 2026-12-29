//! #818 I2: wide-directory placement in set windows answers and stores
//! exactly what the per-row loop does, on SQLite and on PostgreSQL.
//!
//! Each case sets up two equal operations, in two Stores that all the cases
//! share. One places the unit's children in one
//! `place_children` call (set windows, dependency checks, per-row
//! boundaries). The reference places them one child per call: a one-child
//! unit runs the unchanged per-row bind and place, so calling it child by
//! child in order replays the loop's statements in the loop's order, each
//! seeing the rows the children before it stored. The two must give the
//! same first refusal; on success every working row and the held charge are
//! equal, and a refused unit leaves the rows as they were before it. (The
//! peak charges are not compared: the reference charges each child apart.)
//!
//! Shapes: the corrections of `init.md` I2 (a repeated name, a repeated
//! position, a position that does not convert to signed, a dependency on a
//! row stored by an earlier unit or an earlier window of the same unit, an
//! all-hardlink directory), each with and without an earlier `Changed` in
//! the same window, plus kind mismatches, missing names and a large mixed
//! directory. The PostgreSQL half needs `LAYERFS_TEST_POSTGRES_URL` and
//! reports NOT_RUN without it.
use crate::support;

use layerfs_content::{inode_leaf::InodeKind, ObjectId};
use layerfs_history::HistoryCatalogConfig;
use layerfs_persistence::{
    PersistenceConfig, PostgresHandles, SqliteAcquisitionSchema, SqliteHandles,
};
use layerfs_storage::{port::acquisition::*, StoragePolicy};
use support::{pg, Temp};

const BINDING: &[u8] = b"acquisition-placement";
const CURSOR: [u8; 32] = [91; 32];

#[derive(Clone, Copy, Debug)]
enum Backend {
    Sqlite,
    Postgresql,
}

/// One Store with the acquisition of the case at hand.
struct Rig {
    sqlite: Option<(SqliteHandles, Temp)>,
    postgresql: Option<(PostgresHandles, pg::Schema)>,
    owner: Owner,
}

impl Rig {
    fn new(backend: Backend, tag: &str) -> Option<Self> {
        let catalog = HistoryCatalogConfig {
            binding_key: BINDING.to_vec(),
            cursor_key: CURSOR,
            incarnation: 1,
        };
        let (sqlite, postgresql) = match backend {
            Backend::Sqlite => {
                let temp = Temp::new(&format!("placement-{tag}"));
                let handles = SqliteHandles::create(
                    PersistenceConfig::sqlite(temp.join("store.sqlite"))
                        .with_sqlite_acquisition(SqliteAcquisitionSchema::Tables),
                    StoragePolicy::frozen_default(),
                    &catalog,
                )
                .unwrap();
                (Some((handles, temp)), None)
            }
            Backend::Postgresql => {
                let schema = pg::Schema::new(pg::url()?, &format!("i2_{tag}"));
                let handles = PostgresHandles::create(
                    &schema.selection(),
                    StoragePolicy::frozen_default(),
                    &catalog,
                )
                .unwrap();
                (None, Some((handles, schema)))
            }
        };
        Some(Self {
            sqlite,
            postgresql,
            owner: Owner {
                operation: 0,
                epoch: 0,
            },
        })
    }

    /// A new acquisition, with no rows.
    fn begin(&mut self) {
        self.owner = self
            .port()
            .begin(&Begin {
                source_device: 1,
                source_inode: 2,
                stack: [3; 16],
                scope: ObjectId::for_bytes(b"scope"),
            })
            .unwrap();
    }

    fn port(&self) -> &dyn Acquisition {
        match (&self.sqlite, &self.postgresql) {
            (Some((handles, _)), _) => &handles.acquisition,
            (_, Some((handles, _))) => &handles.acquisition,
            _ => unreachable!(),
        }
    }

    /// Every working row of the acquisition and its held charge, as text.
    fn dump(&self) -> Vec<String> {
        const ENTRIES: [&str; 2] = [
            "SELECT parent_position||'|'||hex(name)||'|'||coalesce(position,-9)||'|'||kind||'|'||coalesce(canonical_position,-9)||'|'||coalesce(hex(host_identity),'-')||'|'||coalesce(hex(host_path),'-')||'|'||coalesce(hex(content_root),'-') FROM init_entry WHERE operation_id=$1 ORDER BY parent_position,name",
            "SELECT concat_ws('|',parent_position,encode(name,'hex'),coalesce(position,-9),kind,coalesce(canonical_position,-9),coalesce(encode(host_identity,'hex'),'-'),coalesce(encode(host_path,'hex'),'-'),coalesce(encode(content_root,'hex'),'-')) FROM init_entry WHERE operation_id=$1 ORDER BY parent_position,name",
        ];
        const HOSTS: [&str; 2] = [
            "SELECT canonical_position||'|'||hex(device)||'|'||hex(inode)||'|'||hex(evidence)||'|'||hex(host_path)||'|'||aliases FROM init_host_file WHERE operation_id=$1 ORDER BY canonical_position",
            "SELECT concat_ws('|',canonical_position,encode(device,'hex'),encode(inode,'hex'),encode(evidence,'hex'),encode(host_path,'hex'),aliases) FROM init_host_file WHERE operation_id=$1 ORDER BY canonical_position",
        ];
        const HELD: [&str; 2] = [
            "SELECT 'held|'||held_rows||'|'||held_bytes FROM init_operation WHERE operation_id=$1",
            "SELECT concat_ws('|','held',held_rows,held_bytes) FROM init_operation WHERE operation_id=$1",
        ];
        let operation = i64::try_from(self.owner.operation).unwrap();
        let mut rows = Vec::new();
        if let Some((_, temp)) = &self.sqlite {
            let connection = rusqlite::Connection::open(temp.join("store.sqlite")).unwrap();
            for sql in [ENTRIES[0], HOSTS[0], HELD[0]] {
                let mut statement = connection.prepare(sql).unwrap();
                let found = statement
                    .query_map([operation], |row| row.get::<_, String>(0))
                    .unwrap();
                rows.extend(found.map(Result::unwrap));
            }
        }
        if let Some((_, schema)) = &self.postgresql {
            let mut admin = schema.admin();
            for sql in [ENTRIES[1], HOSTS[1], HELD[1]] {
                let found = admin.query(sql, &[&operation]).unwrap();
                // PostgreSQL's hex is lower case, SQLite's upper case.
                rows.extend(
                    found
                        .iter()
                        .map(|row| row.get::<_, String>(0).to_uppercase()),
                );
            }
        }
        rows
    }
}

fn meta(mode: u32) -> layerfs_content::filesystem::tree::attribute::PortableMetadata {
    layerfs_content::filesystem::tree::attribute::PortableMetadata {
        mode,
        mtime_seconds: 0,
        mtime_nanoseconds: 0,
    }
}

fn identity(inode: u64, evidence: u8) -> HostIdentity {
    HostIdentity {
        device: 1,
        inode,
        evidence: [evidence; EVIDENCE_BYTES],
    }
}

fn path(name: &str) -> Vec<u8> {
    format!("/source/{name}").into_bytes()
}

/// One child of the source root (position 0), unpositioned unless placed.
fn entry(
    name: &str,
    kind: InodeKind,
    position: Option<u64>,
    host: Option<HostIdentity>,
) -> NewEntry {
    NewEntry {
        key: EntryKey {
            parent: Some(0),
            name: name.as_bytes().to_vec(),
        },
        position,
        kind,
        metadata: meta(if kind == InodeKind::Symlink {
            0o777
        } else {
            0o644
        }),
        target_root: (kind == InodeKind::Symlink).then(|| ObjectId::for_bytes(b"target")),
        host_path: (kind != InodeKind::Symlink).then(|| path(name)),
        host,
    }
}

fn root() -> NewEntry {
    NewEntry {
        key: EntryKey {
            parent: None,
            name: Vec::new(),
        },
        position: Some(0),
        kind: InodeKind::Directory,
        metadata: meta(0o755),
        target_root: None,
        host_path: Some(b"/source".to_vec()),
        host: None,
    }
}

/// An unplaced regular file, directory or symlink.
fn file(name: &str, inode: u64) -> NewEntry {
    entry(name, InodeKind::RegularFile, None, Some(identity(inode, 7)))
}
fn dir(name: &str) -> NewEntry {
    entry(name, InodeKind::Directory, None, None)
}
fn link(name: &str) -> NewEntry {
    entry(name, InodeKind::Symlink, None, None)
}

/// A placement: `host` is the identity the scan observed for a regular file.
fn at(name: &str, position: u64, host: Option<HostIdentity>) -> Placed {
    Placed {
        name: name.as_bytes().to_vec(),
        position,
        host: host.map(|host| (host, path(name))),
    }
}
fn file_at(name: &str, position: u64, inode: u64) -> Placed {
    at(name, position, Some(identity(inode, 7)))
}

fn setup(rig: &Rig, rows: &[NewEntry]) {
    let mut all = vec![root()];
    all.extend(rows.iter().cloned());
    for chunk in all.chunks(WRITE_WINDOW_ROWS) {
        rig.port().put_entries(rig.owner, chunk).unwrap();
    }
}

/// Places `placed` in one unit and child by child in equal acquisitions of the
/// two `stores`, and compares. Returns the unit's answer.
fn case(
    stores: &mut [Rig; 2],
    tag: &str,
    rows: &[NewEntry],
    placed: &[Placed],
) -> AcquisitionResult<Vec<u64>> {
    for store in stores.iter_mut() {
        store.begin();
        setup(store, rows);
    }
    let [set, reference] = stores;
    let backend = if set.sqlite.is_some() {
        Backend::Sqlite
    } else {
        Backend::Postgresql
    };
    let before = set.dump();
    let answer = set.port().place_children(set.owner, 0, placed);
    let after = set.dump();
    assert_eq!(reference.dump(), before, "{backend:?} {tag}: equal setups");
    let mut expected = Ok(Vec::new());
    for child in placed {
        match reference
            .port()
            .place_children(reference.owner, 0, std::slice::from_ref(child))
        {
            Ok(canonical) => expected.as_mut().unwrap().extend(canonical),
            Err(error) => {
                expected = Err(error);
                break;
            }
        }
    }
    assert_eq!(answer, expected, "{backend:?} {tag}: first refusal");
    if answer.is_ok() {
        assert_eq!(after, reference.dump(), "{backend:?} {tag}: rows");
        assert_ne!(after, before, "{backend:?} {tag}: placed");
    } else {
        assert_eq!(
            after, before,
            "{backend:?} {tag}: a refused unit rolls back"
        );
    }
    answer
}

fn changed(position: u64) -> AcquisitionResult<Vec<u64>> {
    Err(AcquisitionError::Changed { position })
}

fn constraint() -> AcquisitionResult<Vec<u64>> {
    Err(AcquisitionError::Persistence(
        layerfs_storage::port::PersistenceError::Malformed,
    ))
}

fn shapes(backend: Backend, mixed_children: u64) {
    let store = |tag| Rig::new(backend, tag);
    let (Some(set), Some(reference)) = (store("s"), store("r")) else {
        return;
    };
    let mut stores = [set, reference];
    // A stored identity (inode 900, evidence 7) at position 30, and a stored
    // directory at position 20, both placed by the setup unit.
    let stored = || {
        vec![
            entry(
                "stored-file",
                InodeKind::RegularFile,
                Some(30),
                Some(identity(900, 7)),
            ),
            entry("stored-dir", InodeKind::Directory, Some(20), None),
        ]
    };
    // A child whose identity is the stored one with other evidence: its bind
    // answers no row, so the loop refuses it `Changed`.
    let mismatch = || at("m", 5, Some(identity(900, 8)));
    let with = |mut rows: Vec<NewEntry>, more: &[NewEntry]| {
        rows.extend(more.iter().cloned());
        rows
    };

    // Repeated name: the second placement finds the row positioned.
    let rows = [file("a", 1), link("b")];
    let answer = case(
        &mut stores,
        "name",
        &rows,
        &[file_at("a", 1, 1), at("b", 2, None), at("a", 3, None)],
    );
    assert_eq!(answer, changed(3));
    let rows = with(stored(), &[file("m", 99), dir("d1"), link("b")]);
    assert_eq!(
        case(
            &mut stores,
            "name_after_changed",
            &rows,
            &[mismatch(), at("b", 6, None), at("b", 7, None)],
        ),
        changed(5)
    );

    // Repeated position: two directories collide on the directory index;
    // two symlinks may share it; an earlier Changed wins.
    let rows = with(
        stored(),
        &[file("m", 99), dir("d1"), dir("d2"), link("s1"), link("s2")],
    );
    assert_eq!(
        case(
            &mut stores,
            "position_dirs",
            &rows,
            &[at("d1", 6, None), at("d2", 6, None)]
        ),
        constraint()
    );
    assert_eq!(
        case(
            &mut stores,
            "position_after_changed",
            &rows,
            &[mismatch(), at("d1", 6, None), at("d2", 6, None)],
        ),
        changed(5)
    );
    assert!(case(
        &mut stores,
        "position_links",
        &rows,
        &[at("s1", 7, None), at("s2", 7, None), at("d1", 8, None)],
    )
    .is_ok());

    // A position that does not convert to signed ends the window.
    let rows = [link("s1"), link("s2"), link("s3"), file("m", 99)];
    assert_eq!(
        case(
            &mut stores,
            "unsigned",
            &rows,
            &[
                at("s1", 9, None),
                at("s2", 10, None),
                at("s3", u64::MAX, None)
            ],
        ),
        Err(AcquisitionError::Bounds)
    );
    let rows = with(stored(), &[link("s1"), link("s3"), file("m", 99)]);
    assert_eq!(
        case(
            &mut stores,
            "unsigned_after_changed",
            &rows,
            &[at("s1", 9, None), mismatch(), at("s3", u64::MAX, None)],
        ),
        changed(5)
    );

    // Dependencies on rows stored by an earlier unit: the stored directory's
    // position and the stored identity's canonical position.
    let rows = with(
        stored(),
        &[file("m", 99), link("s"), dir("d"), file("f", 901)],
    );
    assert_eq!(
        case(
            &mut stores,
            "stored_dir",
            &rows,
            &[at("s", 4, None), at("d", 20, None)]
        ),
        constraint()
    );
    assert_eq!(
        case(
            &mut stores,
            "stored_dir_after_changed",
            &rows,
            &[at("s", 4, None), mismatch(), at("d", 20, None)],
        ),
        changed(5)
    );
    assert_eq!(
        case(
            &mut stores,
            "stored_host",
            &rows,
            &[at("s", 4, None), file_at("f", 30, 901)]
        ),
        constraint()
    );
    assert_eq!(
        case(
            &mut stores,
            "stored_host_after_changed",
            &rows,
            &[mismatch(), at("s", 4, None), file_at("f", 30, 901)],
        ),
        changed(5)
    );
    // An identity stored by an earlier unit answers its canonical position.
    assert!(matches!(
        case(
            &mut stores,
            "stored_alias",
            &rows,
            &[at("s", 4, None), file_at("f", 6, 900), at("d", 7, None)],
        ),
        Ok(canonical) if canonical == vec![30]
    ));

    // A dependency on a row an earlier window of the same unit stored: the
    // repeated identity of `b` cuts the window, and `c` then reuses `a`'s
    // canonical position with another identity.
    let rows = [file("a", 1), file("b", 1), file("c", 2), link("e")];
    assert_eq!(
        case(
            &mut stores,
            "earlier_window",
            &rows,
            &[
                file_at("a", 12, 1),
                file_at("b", 13, 1),
                file_at("c", 12, 2)
            ],
        ),
        constraint()
    );
    assert_eq!(
        case(
            &mut stores,
            "earlier_window_after_changed",
            &rows,
            &[
                file_at("a", 12, 1),
                file_at("b", 13, 1),
                at("missing", 14, None),
                file_at("c", 12, 2),
            ],
        ),
        changed(14)
    );

    // Kind mismatches and a missing name.
    let rows = [file("f", 1), link("s"), dir("d")];
    assert_eq!(
        case(
            &mut stores,
            "kind",
            &rows,
            &[at("d", 1, None), file_at("s", 2, 2), file_at("f", 3, 1)],
        ),
        changed(2)
    );
    assert_eq!(
        case(
            &mut stores,
            "kind_unbound",
            &rows,
            &[at("d", 1, None), at("f", 2, None)]
        ),
        changed(2)
    );

    // An all-hardlink directory: every child after the first is a window
    // boundary.
    let rows: Vec<_> = (0..40).map(|n| file(&format!("h{n:02}"), 7)).collect();
    let placed: Vec<_> = (0..40)
        .map(|n| file_at(&format!("h{n:02}"), 1 + n, 7))
        .collect();
    assert_eq!(
        case(&mut stores, "all_hardlinks", &rows, &placed),
        Ok(vec![1; 40])
    );
    // The same, with one changed path in the middle.
    let mut placed = placed;
    placed[25].host.as_mut().unwrap().0.evidence[0] ^= 1;
    assert_eq!(
        case(&mut stores, "all_hardlinks_changed", &rows, &placed),
        changed(26)
    );

    // A large mixed directory: files, hard links near and far, directories
    // and symlinks, over several set windows.
    let mut rows = Vec::new();
    let mut placed = Vec::new();
    for n in 0..mixed_children {
        let name = format!("x{n:04}");
        let position = 1 + n;
        if n % 11 == 3 {
            rows.push(dir(&name));
            placed.push(at(&name, position, None));
        } else if n % 13 == 5 {
            rows.push(link(&name));
            placed.push(at(&name, position, None));
        } else {
            let inode = if n % 7 == 0 { n / 70 } else { 1000 + n };
            rows.push(file(&name, inode));
            placed.push(file_at(&name, position, inode));
        }
    }
    assert!(case(&mut stores, "large", &rows, &placed).is_ok());
}

#[test]
fn sqlite_placement_equals_the_per_row_loop() {
    // Exercise multiple 32-row windows, a partial tail and distant aliases
    // without paying for 1,000 separate reference transactions every run.
    shapes(Backend::Sqlite, 129);
}

#[test]
#[ignore = "load: tools/run_tests.py load"]
fn sqlite_placement_equals_the_per_row_loop_wide() {
    shapes(Backend::Sqlite, 1_000);
}

#[test]
fn postgresql_placement_equals_the_per_row_loop() {
    shapes(Backend::Postgresql, 257);
}

#[test]
#[ignore = "load: tools/run_tests.py load"]
fn postgresql_placement_equals_the_per_row_loop_wide() {
    shapes(Backend::Postgresql, 1_000);
}

/// SQLite's window update probes the primary key once per child: a plan
/// that searches the parent's children by `(operation_id, parent_position)`
/// alone visits every child of a wide directory per window (the I2b
/// regression found at M1: release `flat_10k` 510 -> 564 ms).
#[test]
fn sqlite_window_update_probes_each_child_by_key() {
    let rig = Rig::new(Backend::Sqlite, "plan").unwrap();
    let (_, temp) = rig.sqlite.as_ref().unwrap();
    let connection = rusqlite::Connection::open(temp.join("store.sqlite")).unwrap();
    let sql = include_str!("../../sql/sqlite/acquisition/queries/place_children.sql");
    let mut statement = connection
        .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
        .unwrap();
    let nulls = vec![rusqlite::types::Null; statement.parameter_count()];
    let plan: Vec<String> = statement
        .query_map(rusqlite::params_from_iter(nulls), |row| {
            row.get::<_, String>(3)
        })
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let target: Vec<&String> = plan.iter().filter(|line| line.contains("target")).collect();
    assert_eq!(
        target,
        ["SEARCH target USING PRIMARY KEY (operation_id=? AND parent_position=? AND name=?)"],
        "{plan:#?}"
    );
}
