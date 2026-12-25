//! A Commit whose new file would be stored against an older version that the
//! Store no longer has: the row was removed from outside while the Store was
//! open, and a reader or the kept Save handle still knows its place. The
//! Commit must not add an object nobody can read. On SQLite and PostgreSQL, by
//! one fixed order: commit the version, read it, remove the row of the one
//! payload the change replaces, change the file, commit.
//!
//! What was lost stays lost: a path beside the old version, or a part of a
//! large file that was not written, may still not be read. So the tests read
//! the objects the Commit added, not the paths.
//!
//! The PostgreSQL half needs `LAYERFS_TEST_POSTGRES_URL` and reports NOT_RUN
//! without it. The same at the level of one Save, for every kind of object:
//! `layerfs-persistence/tests/postgresql/vanished_bases.rs`.
use super::batched_base_files::{
    content, on_postgresql, on_sqlite, path, pinned, Measured, Opened, BINDING, CURSOR,
};
use layerfs_content::{
    construct_bytes_with_predecessor, ConstructionPolicy, ContentResult, FinalizedConsumer,
    FinalizedObject, ObjectId, ObjectRole, PredecessorBase,
};
use layerfs_history::BranchId;
use layerfs_persistence::{PostgresHandles, SqliteHandles, StoreSelection};
use layerfs_storage::{port::PackPersistence, Storage};
use layerfs_store_service::filesystem::change::mutation::Mutation;
use layerfs_store_service::store::CommitOptions;
use layerfs_telemetry::timer::Timing;
use layerfs_vfs::Operation;
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

const REFUSAL: &str = "delta base is no longer stored; nothing was stored";

#[derive(Default)]
struct Payloads(BTreeSet<ObjectId>);
impl FinalizedConsumer for Payloads {
    fn accept(&mut self, object: FinalizedObject) -> ContentResult<()> {
        if matches!(object.role(), ObjectRole::WholeFile | ObjectRole::Chunk) {
            self.0.insert(object.id());
        }
        Ok(())
    }
}

/// The whole file or the chunks a file of `bytes` is stored as.
fn payloads(bytes: &[u8]) -> BTreeSet<ObjectId> {
    let policy = ConstructionPolicy::frozen_default();
    let mut found = Payloads::default();
    Timing::disabled("payloads", |scope| {
        construct_bytes_with_predecessor(
            policy,
            &policy.capacities(),
            bytes,
            None::<PredecessorBase<'_>>,
            &mut found,
            scope.child("content"),
        )
    })
    .0
    .unwrap();
    found.0
}

/// The Store as its database shows it.
trait Rows {
    fn ids(&mut self) -> BTreeSet<ObjectId>;
    /// Removes the location row of `id`, as damage from outside would.
    fn lose(&mut self, id: ObjectId);
}
struct Sqlite(std::path::PathBuf);
impl Rows for Sqlite {
    fn ids(&mut self) -> BTreeSet<ObjectId> {
        let admin = rusqlite::Connection::open(&self.0).unwrap();
        let mut rows = admin
            .prepare("SELECT object_id FROM object_location")
            .unwrap();
        let ids = rows.query_map([], |row| row.get::<_, Vec<u8>>(0)).unwrap();
        ids.map(|id| ObjectId::from_bytes(&id.unwrap()).unwrap())
            .collect()
    }
    fn lose(&mut self, id: ObjectId) {
        let admin = rusqlite::Connection::open(&self.0).unwrap();
        // The index of similar files names the row: only damage removes it.
        admin.execute_batch("PRAGMA foreign_keys=OFF").unwrap();
        let removed = admin.execute(
            "DELETE FROM object_location WHERE object_id=?1",
            [id.as_bytes().as_slice()],
        );
        assert_eq!(removed.unwrap(), 1, "the version's row");
    }
}
struct Postgresql(postgres::Client);
impl Rows for Postgresql {
    fn ids(&mut self) -> BTreeSet<ObjectId> {
        let rows = self.0.query("SELECT object_id FROM object_location", &[]);
        rows.unwrap()
            .iter()
            .map(|row| ObjectId::from_bytes(row.get(0)).unwrap())
            .collect()
    }
    fn lose(&mut self, id: ObjectId) {
        let removed = self.0.execute(
            "DELETE FROM object_location WHERE object_id=$1",
            &[&id.as_bytes().as_slice()],
        );
        assert_eq!(removed.unwrap(), 1, "the version's row");
    }
}

/// Those of `ids` a fresh open of the Store cannot read.
fn unreadable(selection: StoreSelection, ids: impl Iterator<Item = ObjectId>) -> Vec<String> {
    let provider: Arc<dyn PackPersistence> = match selection {
        StoreSelection::Sqlite(config) => {
            SqliteHandles::open_read_only(config, BINDING, CURSOR)
                .unwrap()
                .storage
        }
        StoreSelection::Postgres(selection) => {
            PostgresHandles::open_read_only(&selection, BINDING, CURSOR)
                .unwrap()
                .storage
        }
    };
    let storage = Storage::new(provider).unwrap();
    ids.filter_map(|id| {
        let read = storage.reader().unwrap().read_objects(&[id]);
        read.err().map(|error| format!("{id}: {error:?}"))
    })
    .collect()
}

fn rename(m: &mut Mutation<'_>, from: &str, to: &str) {
    let (parent, name) = m.parent(from).unwrap();
    let (new_parent, new_name) = m.parent(to).unwrap();
    m.apply(Operation::Rename {
        parent,
        name,
        new_parent,
        new_name,
        replace: true,
        destination_path: None,
    })
    .unwrap();
}

/// One file's change, its older version lost before it.
#[derive(Clone, Copy, Debug)]
enum Change {
    /// The old file renamed away, a new one written at its path.
    RenamedAway,
    /// A small file, then a large one, removed and written again.
    Replaced,
    ReplacedLarge,
    /// Nine bytes written into a large file.
    PartOfLarge,
}

fn cases(
    dir: &Path,
    selection: &dyn Fn() -> StoreSelection,
    branch: BranchId,
    rows: &mut dyn Rows,
) {
    use Change::{PartOfLarge, RenamedAway, Replaced, ReplacedLarge};
    let mut accepted = Vec::new();
    for (n, how) in (0_u8..).zip([RenamedAway, Replaced, ReplacedLarge, PartOfLarge]) {
        let index = 10 + usize::from(n);
        let (at, moved) = (path(index), format!("{}.before", path(index)));
        let mut first = content(index);
        first.reverse();
        if matches!(how, ReplacedLarge | PartOfLarge) {
            first = (0..400)
                .flat_map(|part| content(100_000 + 1_000 * index + part))
                .collect();
        }
        let mut next = first.clone();
        let place = first.len() / 2;
        next[place..place + 9].copy_from_slice(b"NEW BYTES");
        let replaced: Vec<_> = payloads(&first)
            .difference(&payloads(&next))
            .copied()
            .collect();
        assert_eq!(replaced.len(), 1, "{how:?}: one payload is replaced");
        let opened = Opened::open(dir, selection(), &format!("vanished{n}"));
        let workspace = opened.bind(20 + n, branch);
        let commit = |change: &dyn Fn(&mut Mutation<'_>)| {
            let mut m = pinned(&workspace);
            change(&mut m);
            m.finish().unwrap();
            let options = CommitOptions {
                caller: None,
                force: false,
                message: None,
                expected: None,
                writeback: false,
            };
            let committed = workspace.commit_captured(&options);
            committed
                .map(|done| done.saved.prefix_records)
                .map_err(|failure| failure.to_string())
        };
        commit(&|m| {
            m.write(&at, &first, None).unwrap();
        })
        .unwrap();
        // The Workspace's reader knows the place too.
        let m = pinned(&workspace);
        let serial = m.resolve(&at).unwrap().serial;
        for offset in (0..first.len()).step_by(64 * 1024) {
            m.read(serial, offset as u64, 64 * 1024).unwrap();
        }
        m.finish().unwrap();
        rows.lose(replaced[0]);
        let before = rows.ids();
        let committed = commit(&|m| match how {
            PartOfLarge => {
                m.write_at(serial, place as u64, b"NEW BYTES").unwrap();
            }
            RenamedAway => {
                rename(m, &at, &moved);
                m.write(&at, &next, None).unwrap();
            }
            Replaced | ReplacedLarge => {
                let (parent, name) = m.parent(&at).unwrap();
                m.apply(Operation::Unlink { parent, name }).unwrap();
                m.write(&at, &next, None).unwrap();
            }
        });
        let added = rows.ids();
        let bad = unreadable(selection(), added.difference(&before).copied());
        println!(
            "VANISHED {how:?}: {committed:?}, {} added, unreadable {bad:?}",
            added.len() - before.len()
        );
        // Made again with the same changes: the Store is asked, and what is
        // stored then reads back.
        let again = commit(&|_| ());
        let last = rows.ids();
        let bad_again = unreadable(selection(), last.difference(&added).copied());
        println!(
            "VANISHED {how:?} again: {again:?}, {} added, unreadable {bad_again:?}",
            last.len() - added.len()
        );
        if !bad.is_empty() || !bad_again.is_empty() {
            accepted.push(how);
        } else if matches!(how, RenamedAway | Replaced | ReplacedLarge) {
            let refusal = committed.expect_err("a version that is not stored");
            assert!(refusal.contains(REFUSAL), "{how:?}: {refusal}");
        }
        if matches!(how, RenamedAway) {
            assert!(again.is_ok(), "{again:?}");
            assert!(last.is_superset(&payloads(&next)), "the new file is stored");
        }
        opened.unmount(workspace);
        opened.stop();
    }
    assert!(
        accepted.is_empty(),
        "accepted, and objects it added are not readable: {accepted:?}"
    );
}

fn sqlite(dir: &Path, selection: &dyn Fn() -> StoreSelection, branch: BranchId) -> Vec<Measured> {
    cases(
        dir,
        selection,
        branch,
        &mut Sqlite(dir.join("store.sqlite")),
    );
    Vec::new()
}

fn postgresql(
    dir: &Path,
    selection: &dyn Fn() -> StoreSelection,
    branch: BranchId,
) -> Vec<Measured> {
    let url = std::env::var("LAYERFS_TEST_POSTGRES_URL").unwrap();
    let mut admin = postgres::Client::connect(&url, postgres::NoTls).unwrap();
    let schema = format!("lfs810_f5_vanished_{}", std::process::id());
    admin
        .batch_execute(&format!("SET search_path TO {schema}"))
        .unwrap();
    cases(dir, selection, branch, &mut Postgresql(admin));
    Vec::new()
}

#[test]
fn sqlite_a_file_is_not_committed_on_a_version_that_vanished() {
    on_sqlite("sqlite-vanished", sqlite);
}

#[test]
fn postgresql_a_file_is_not_committed_on_a_version_that_vanished() {
    on_postgresql("postgresql-vanished", "vanished", postgresql);
}
