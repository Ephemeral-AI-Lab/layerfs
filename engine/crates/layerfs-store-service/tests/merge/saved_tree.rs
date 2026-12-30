//! What a Branch merge records once its Save is finished: a hint for each name
//! the merged tree holds and the left side's does not, in the batches of the
//! full comparison of the two roots, whichever way it found them, and the size
//! of the tree; and what it, and a Commit, answer when a later read or a hint
//! batch fails. A Commit that merges with a head that moved does the same.
use crate::{installed, live, support};

use layerfs_content::compare::new_bindings;
use layerfs_content::filesystem::construction::statistics::logical_size;
use layerfs_content::filesystem::tree::entries::TreeTable;
use layerfs_content::filesystem::FilesystemRootId;
use layerfs_content::ObjectId;
use layerfs_history::{BindingHint, HistoryCatalog};
use layerfs_persistence::{SqliteHandles, HINT_BATCH_ROWS};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_storage::location::{InodeValueRow, LocatedObject, SignatureRow};
use layerfs_storage::port::{
    AcquiredPackRead, PackPersistence, PackReadPlan, PersistedPack, PersistedPackRead,
    PersistenceError, Publication, Published, Reserve, Reserved,
};
use layerfs_storage::{Storage, StoragePolicy};
use layerfs_store_service::lookup;
use layerfs_store_service::store::{CommitFailure, CommitOptions, CommitSuccess};
use layerfs_store_service::telemetry::{mark_phases, Recording};
use std::cell::Cell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use support::{operation, write, Change, Fixture};

fn text(value: &str) -> SdkValue {
    SdkValue::text(value)
}

fn root_of(fixture: &Fixture, branch: &str) -> String {
    let store = &fixture.service.store;
    let stack = lookup::project(store, "installed").unwrap();
    let node = lookup::branch_node(&lookup::branch(store, &stack, branch).unwrap());
    lookup::hex(lookup::root(store, node).unwrap().as_bytes())
}

/// Merges `right` into `left` as the new Branch `name`.
fn merge(
    fixture: &Fixture,
    (left, right, name): (&str, &str, &str),
    units: &[&str],
) -> Result<SdkValue, SdkRefusal> {
    let mut fields = vec![
        ("branch", text(left)),
        ("with", text(right)),
        ("name", text(name)),
    ];
    if !units.is_empty() {
        let units = units.iter().map(|unit| text(unit)).collect();
        fields.push(("units", SdkValue::List(units)));
    }
    fixture.try_call("branch.merge", fields)
}

fn sql(fixture: &Fixture) -> rusqlite::Connection {
    let sql = rusqlite::Connection::open(&fixture.host.config.path).unwrap();
    sql.busy_timeout(std::time::Duration::from_secs(10))
        .unwrap();
    sql
}

/// The hint blocks of the Store: of each group of serials, in the order written.
type Blocks = BTreeMap<i64, Vec<Vec<u8>>>;

fn blocks(fixture: &Fixture) -> Blocks {
    let sql = sql(fixture);
    let mut rows = sql
        .prepare("SELECT grp, body FROM binding_hint_block ORDER BY grp, seq")
        .unwrap();
    let mut blocks = Blocks::new();
    for row in rows
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
    {
        let (group, body) = row.unwrap();
        blocks.entry(group).or_default().push(body);
    }
    blocks
}

fn count(blocks: &Blocks) -> usize {
    blocks.values().map(Vec::len).sum()
}

/// What `after` holds past `before`.
fn added(before: &Blocks, after: &Blocks) -> Blocks {
    let kept = |group: &i64| before.get(group).map_or(0, Vec::len);
    (after.iter())
        .map(|(group, bodies)| (*group, bodies[kept(group)..].to_vec()))
        .filter(|(_, bodies)| !bodies.is_empty())
        .collect()
}

fn tree(root: &str) -> FilesystemRootId {
    let bytes: Vec<u8> = (0..root.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&root[at..at + 2], 16).unwrap())
        .collect();
    FilesystemRootId(ObjectId::from_bytes(&bytes).unwrap())
}

/// The size `branch` records is that of its whole tree, counted anew.
fn counted(fixture: &Fixture, branch: &str) {
    let store = &fixture.service.store;
    let stack = lookup::project(store, "installed").unwrap();
    let node = lookup::branch_node(&lookup::branch(store, &stack, branch).unwrap());
    let whole = tree(&root_of(fixture, branch));
    let whole = logical_size(&*store.ports(stack.scope), whole).unwrap();
    assert_eq!(store.logical_size(node).unwrap(), whole, "{branch}");
}

/// Every name `after` holds and `before` does not, from the full comparison.
fn names(fixture: &Fixture, before: &str, after: &str) -> Vec<BindingHint> {
    let store = &fixture.service.store;
    let stack = lookup::project(store, "installed").unwrap();
    let reader = store.ports(stack.scope);
    let open = |root: &str| TreeTable::open(&*reader, tree(root)).unwrap();
    let (before, after) = (open(before), open(after));
    let mut rows = Vec::new();
    new_bindings(&*reader, Some(&before), &after, |child, parent, name| {
        let name = name.as_bytes().to_vec();
        rows.push(BindingHint {
            child,
            parent,
            name,
        });
        Ok(())
    })
    .unwrap();
    rows
}

/// Records `rows` in batches on a connection of its own; answers the blocks
/// the Store holds after each batch.
fn record(fixture: &Fixture, rows: &[BindingHint]) -> Vec<usize> {
    let config = fixture.host.config.clone();
    let writer =
        SqliteHandles::open_writable(config, installed::BINDING, installed::CURSOR).unwrap();
    rows.chunks(HINT_BATCH_ROWS)
        .map(|batch| {
            writer.history.record_bindings(batch).unwrap();
            count(&blocks(fixture))
        })
        .collect()
}

/// Merges and checks the recorded names against the full comparison of the
/// left side's root and the merged one: the same rows in the same batches.
/// Answers them and the two roots.
fn recorded(
    fixture: &Fixture,
    sides: (&str, &str, &str),
    units: &[&str],
) -> (Vec<BindingHint>, String, String) {
    let left = root_of(fixture, sides.0);
    let before = blocks(fixture);
    let reply = merge(fixture, sides, units).unwrap();
    assert_eq!(reply.get("unchanged"), Some(&SdkValue::Bool(false)));
    let merged = reply.get_text("root").unwrap().to_owned();
    let after = blocks(fixture);
    let rows = names(fixture, &left, &merged);
    record(fixture, &rows);
    let again = added(&after, &blocks(fixture));
    assert!(added(&before, &after) == again, "{sides:?}: hint blocks");
    (rows, left, merged)
}

/// On both sides of the number of changed folders a merge keeps in memory:
/// past it, the two trees are compared again.
#[test]
fn a_merge_records_the_names_it_adds_at_the_folder_limit() {
    const LIMIT: usize = 4_096;
    let fixture = Fixture::new("names-limit", |source| {
        for n in 0..=LIMIT {
            std::fs::create_dir(source.join(format!("d{n:04}"))).unwrap();
        }
        LIMIT + 1
    });
    fixture.fork("left");
    fixture.apply("left", vec![write("/left", "left\n")]);
    for folders in [LIMIT, LIMIT + 1] {
        let (right, name) = (format!("right-{folders}"), format!("merged-{folders}"));
        fixture.fork(&right);
        let new = (0..folders).map(|n| write(&format!("/d{n:04}/new"), "new\n"));
        fixture.apply(&right, new.collect());
        let (rows, ..) = recorded(&fixture, ("left", &right, &name), &[]);
        assert_eq!(rows.len(), folders);
        assert!(rows.iter().all(|row| row.name == b"new"));
    }
    fixture.cleanup();
}

/// The names are those new to the left Branch as it is stored, also where a
/// unit takes the other side's copy of a folder: a name the left side had
/// removed there is new to it again.
#[test]
fn a_merge_with_units_records_names_against_the_stored_left_side() {
    let fixture = Fixture::new("names-units", |source| {
        std::fs::create_dir(source.join("nm")).unwrap();
        for name in ["nm/a", "nm/b", "top"] {
            std::fs::write(source.join(name), name).unwrap();
        }
        4
    });
    for branch in ["first", "later"] {
        fixture.fork(branch);
    }
    let removed = operation("rm", "/nm/b");
    fixture.apply("first", vec![write("/nm/first", "first\n"), removed]);
    fixture.apply("later", vec![write("/nm/later", "later\n")]);

    // The later side is merged in: its folder replaces the left side's.
    let (rows, ..) = recorded(&fixture, ("first", "later", "taken"), &["nm"]);
    let mut taken: Vec<_> = rows.iter().map(|row| row.name.as_slice()).collect();
    taken.sort_unstable();
    assert_eq!(taken, [b"b".as_slice(), b"later"]);

    counted(&fixture, "taken");

    // The later side is the left one: nothing of the other side stays.
    let (rows, left, merged) = recorded(&fixture, ("later", "first", "kept"), &["nm"]);
    assert_eq!(merged, left);
    assert_eq!(rows, []);
    fixture.cleanup();
}

/// A path hidden after both sides forked leaves the left side before it is
/// merged. The merged tree is still counted from the left side as it is
/// stored, whose recorded size holds that path.
#[test]
fn a_merge_past_a_hidden_path_is_counted_from_the_stored_left_side() {
    let fixture = Fixture::new("names-hidden", |source| {
        std::fs::write(source.join("gone"), "hidden later\n").unwrap();
        std::fs::write(source.join("top"), "top\n").unwrap();
        2
    });
    for branch in ["left", "right"] {
        fixture.fork(branch);
        fixture.apply(branch, vec![write(&format!("/{branch}"), "new\n")]);
    }
    fixture.call("project.hide_path", vec![("path", text("/gone"))]);
    let (rows, ..) = recorded(&fixture, ("left", "right", "merged"), &[]);
    assert_eq!(rows.len(), 1);
    counted(&fixture, "merged");
    fixture.cleanup();
}

/// The Store's objects. Once the Save published, the demand `fail_at` counts
/// down to is refused `Busy`.
struct Failing {
    inner: Arc<dyn PackPersistence>,
    published: AtomicBool,
    fail_at: AtomicUsize,
    failed: Arc<AtomicBool>,
}

type Answer<T> = Result<T, PersistenceError>;

impl Failing {
    fn demand(&self) -> Answer<()> {
        if self.published.load(Ordering::SeqCst) && self.fail_at.fetch_sub(1, Ordering::SeqCst) == 1
        {
            self.failed.store(true, Ordering::SeqCst);
            return Err(PersistenceError::Busy);
        }
        Ok(())
    }
}

impl PackPersistence for Failing {
    fn policy(&self) -> Answer<StoragePolicy> {
        self.inner.policy()
    }
    fn locate(&self, ids: &[ObjectId], out: &mut Vec<LocatedObject>) -> Answer<()> {
        self.demand()?;
        self.inner.locate(ids, out)
    }
    fn read_packs(&self, ids: &[i64], out: &mut Vec<PersistedPack>) -> Answer<()> {
        self.demand()?;
        self.inner.read_packs(ids, out)
    }
    fn read_pack_selection(
        &self,
        id: i64,
        plan: &mut dyn PackReadPlan,
    ) -> Answer<PersistedPackRead> {
        self.demand()?;
        self.inner.read_pack_selection(id, plan)
    }
    fn read_scoped_pack(&self, id: i64, plan: &mut dyn PackReadPlan) -> Answer<AcquiredPackRead> {
        self.demand()?;
        self.inner.read_scoped_pack(id, plan)
    }
    fn inode_values(&self, ordinals: &[u32], out: &mut Vec<InodeValueRow>) -> Answer<()> {
        self.demand()?;
        self.inner.inode_values(ordinals, out)
    }
    fn signatures(&self, out: &mut Vec<SignatureRow>) -> Answer<()> {
        self.inner.signatures(out)
    }
    fn reserve(&self, request: Reserve) -> Answer<Reserved> {
        self.inner.reserve(request)
    }
    fn publish(&self, batch: &Publication) -> Answer<Published> {
        let published = self.inner.publish(batch)?;
        self.published.store(true, Ordering::SeqCst);
        Ok(published)
    }
}

/// Names past one whole hint batch; `write_bindings` has its own test of more.
const FILES: usize = HINT_BATCH_ROWS + 100;

/// The next Commit or merge fails at its read `at` after its first Save;
/// whether it came to that read.
fn failing(fixture: &Fixture, at: usize) -> Arc<AtomicBool> {
    let config = fixture.host.config.clone();
    let handles =
        SqliteHandles::open_writable(config, installed::BINDING, installed::CURSOR).unwrap();
    let failed = Arc::new(AtomicBool::new(false));
    let storage = Storage::new(Arc::new(Failing {
        inner: handles.storage,
        published: AtomicBool::new(false),
        fail_at: AtomicUsize::new(at),
        failed: failed.clone(),
    }))
    .unwrap();
    fixture.service.store.set_producer(storage);
    failed
}

/// A project of `/top` and `/many`, a folder of [`FILES`] empty files.
fn many(label: &str) -> Fixture {
    Fixture::new(label, |source| {
        std::fs::create_dir(source.join("many")).unwrap();
        for n in 0..FILES {
            std::fs::write(source.join(format!("many/{n:04}")), []).unwrap();
        }
        std::fs::write(source.join("top"), "top\n").unwrap();
        FILES + 2
    })
}

/// Changes that add `FILES + 1` names, and the bytes of `/top`.
fn copied() -> Vec<SdkValue> {
    let copy = SdkValue::map([
        ("op", text("cp")),
        ("from", text("/many")),
        ("to", text("/copy")),
    ]);
    vec![copy, write("/top", "changed\n")]
}

/// Runs `call` with every hint block past the next `kept` refused: `call` is
/// refused `Failed` with `reason`, and those blocks are recorded.
fn refused_past<T: std::fmt::Debug>(
    fixture: &Fixture,
    kept: usize,
    reason: &str,
    call: impl FnOnce() -> Result<T, SdkRefusal>,
) {
    let held = count(&blocks(fixture));
    sql(fixture)
        .execute_batch(&format!(
            "CREATE TRIGGER refused BEFORE INSERT ON binding_hint_block
             WHEN (SELECT count(*) FROM binding_hint_block) >= {}
             BEGIN SELECT RAISE(ABORT, 'refused'); END",
            held + kept
        ))
        .unwrap();
    let refusal = call().unwrap_err();
    sql(fixture).execute_batch("DROP TRIGGER refused").unwrap();
    let said = (refusal.code.as_str(), refusal.message.as_str());
    assert_eq!(said, ("Failed", reason), "{kept}");
    assert_eq!(count(&blocks(fixture)) - held, kept);
}

/// The first and the last hint batch, then each read after the Save, fail in
/// turn. The merge is refused each time, with the batches before the failed
/// one recorded and no Branch made.
#[test]
fn a_failure_after_the_save_refuses_the_merge() {
    let fixture = many("names-failure");
    for branch in ["left", "right"] {
        fixture.fork(branch);
    }
    fixture.apply("left", vec![write("/left", "left\n")]);
    fixture.apply("right", copied());

    let start = count(&blocks(&fixture));
    let (rows, ..) = recorded(&fixture, ("left", "right", "whole"), &[]);
    assert_eq!(rows.len(), FILES + 1);
    let end = count(&blocks(&fixture));
    let kept: Vec<usize> = record(&fixture, &rows)
        .into_iter()
        .map(|after| after - end)
        .collect();
    assert_eq!(kept.len(), 2);
    assert_eq!(end - start, 2 * kept[1]);

    let absent = |name: &str| {
        let store = &fixture.service.store;
        let stack = lookup::project(store, "installed").unwrap();
        assert!(lookup::branch(store, &stack, name).is_err(), "{name}");
    };
    for before in [0, kept[0]] {
        refused_past(&fixture, before, "integrity: persistence", || {
            merge(&fixture, ("left", "right", "hint"), &[])
        });
        absent("hint");
    }

    let mut refusals = Vec::new();
    for at in 1.. {
        let failed = failing(&fixture, at);
        let name = format!("read-{at}");
        let answer = merge(&fixture, ("left", "right", &name), &[]);
        if !failed.load(Ordering::SeqCst) {
            answer.unwrap();
            break;
        }
        let refusal = answer.unwrap_err();
        refusals.push(format!("{}: {}", refusal.code, refusal.message));
        absent(&name);
    }
    // The file lengths are read first, then the changed folders: both keep the
    // Store's reason.
    refusals.dedup();
    assert_eq!(refusals, ["Busy: Store busy before effect"]);
    fixture.cleanup();
}

/// As a merge: a Commit whose hint batch is refused publishes nothing, with the
/// batches before it recorded.
#[test]
fn a_refused_hint_batch_refuses_the_commit() {
    let fixture = many("names-commit");
    for branch in ["whole", "next"] {
        fixture.fork(branch);
    }
    let apply = |branch: &str| {
        fixture.try_call(
            "file.apply",
            vec![
                ("branch", text(branch)),
                ("changes", SdkValue::List(copied())),
            ],
        )
    };
    let (start, before) = (count(&blocks(&fixture)), root_of(&fixture, "whole"));
    apply("whole").unwrap();
    let end = count(&blocks(&fixture));
    let rows = names(&fixture, &before, &root_of(&fixture, "whole"));
    let kept: Vec<usize> = record(&fixture, &rows)
        .into_iter()
        .map(|after| after - end)
        .collect();
    assert_eq!((rows.len(), kept.len()), (FILES + 1, 2));
    assert_eq!(end - start, kept[1]);
    for before in [0, kept[0]] {
        let reason = "Store Commit at Finish: History(Integrity(\"persistence\"))";
        refused_past(&fixture, before, reason, || apply("next"));
        let commits = fixture.call("commit.list", vec![("branch", text("next"))]);
        assert!(support::items(&commits).is_empty(), "{commits:?}");
    }
    apply("next").unwrap();
    fixture.cleanup();
}

/// How a Commit of `/ours` on the new Branch `name` ends when the head moved
/// before it (`/first`), so that it merges, and, with `again`, moves once more
/// as it takes the lane (`/second`), so that it merges twice, each time in a
/// Save of its own; the outcome of that second Commit; and the phase that was
/// the last to start. `ready` runs before the Commit, once the first one has
/// moved the head. The two Workspaces are `id` and the next.
#[allow(clippy::type_complexity)]
fn moved_head<T>(
    fixture: &Fixture,
    (name, id): (&str, u8),
    again: bool,
    ready: impl FnOnce() -> T,
) -> (
    Result<CommitSuccess, Box<CommitFailure>>,
    Option<CommitSuccess>,
    &'static str,
    T,
) {
    let options = || CommitOptions {
        caller: None,
        force: false,
        message: None,
        expected: None,
        writeback: false,
    };
    fixture.fork(name);
    let ours = live::bind(fixture, id, name);
    let theirs = live::bind(fixture, id + 1, name);
    live::change(&ours, &[Change::Create("/ours", b"ours\n")]);
    live::change(&theirs, &[Change::Create("/first", b"first\n")]);
    theirs.commit_captured(&options()).unwrap();
    live::change(&theirs, &[Change::Create("/second", b"second\n")]);
    let ready = ready();

    let (second, last) = (Rc::new(Cell::new(None)), Rc::new(Cell::new("")));
    let (moved, phase) = (second.clone(), last.clone());
    let theirs = Rc::new(Cell::new(Some(theirs)));
    let left = theirs.clone();
    let recording = Recording::start();
    mark_phases(Some(Box::new(move |name, end| {
        if again && name == "lane" && !end {
            if let Some(theirs) = theirs.take() {
                moved.set(Some(theirs.commit_captured(&options()).unwrap()));
                theirs.close().unwrap();
            }
        }
        if !end {
            phase.set(name);
        }
    })));
    let ended = ours.commit_captured(&options());
    mark_phases(None);
    drop(recording);
    for workspace in [Some(ours), left.take()].into_iter().flatten() {
        let namespace = workspace.route().namespace();
        workspace.close().unwrap();
        fixture.owner.client().retire_namespace(namespace).unwrap();
    }
    (ended, second.take(), last.get(), ready)
}

/// The names, the size and the counts of each of its Saves are in the Commit,
/// and the Store counts the Saves of the merges too.
#[test]
fn a_commit_that_merges_twice_records_every_save() {
    let fixture = Fixture::new("names-twice", |source| {
        std::fs::write(source.join("top"), "top\n").unwrap();
        1
    });
    let objects = || -> u64 {
        let count = "SELECT count(*) FROM object_location";
        let count: i64 = sql(&fixture)
            .query_row(count, [], |row| row.get(0))
            .unwrap();
        count.try_into().unwrap()
    };
    let leaves = || fixture.service.store.save_counters().pool.leaves;
    fixture.fork("start");
    let start = root_of(&fixture, "start");
    let (ended, second, _, before) = moved_head(&fixture, ("twice", 1), true, || {
        (blocks(&fixture), objects(), leaves())
    });
    let (ours, second) = (ended.unwrap(), second.unwrap());
    assert!(ours.merge.is_some());
    counted(&fixture, "twice");

    let after = blocks(&fixture);
    let rows = names(&fixture, &start, &root_of(&fixture, "twice"));
    // `/second` once by its own Commit; then each merge the names it brings in.
    for name in ["ours", "first", "second", "second"] {
        let row = rows.iter().find(|row| row.name == name.as_bytes());
        record(&fixture, std::slice::from_ref(row.unwrap()));
    }
    let again = added(&after, &blocks(&fixture));
    assert!(added(&before.0, &after) == again, "hint blocks");

    let stored = objects() - before.1;
    assert_eq!(ours.saved.inserted + second.saved.inserted, stored);
    // `CommitSuccess::saved` holds the leaves of the first Save alone. Each
    // merge wrote two more: of the merged tree, and with its times stamped.
    let first = ours.saved.pool.leaves + second.saved.pool.leaves;
    assert_eq!(leaves() - before.2, first + 4, "the leaves of the merges");
    fixture.cleanup();
}

/// Each read after the first Save fails in turn: the count of the merged tree
/// keeps the Store's reason. The count in the lane is the same call.
#[test]
fn a_commit_that_merges_keeps_why_its_count_failed() {
    let fixture = Fixture::new("names-moved-reads", |source| {
        std::fs::write(source.join("top"), "top\n").unwrap();
        1
    });
    let mut refusals = Vec::new();
    for at in 1.. {
        let named = (&*format!("at-{at}"), 2 * u8::try_from(at).unwrap());
        let ready = || failing(&fixture, at);
        let (ended, _, phase, failed) = moved_head(&fixture, named, false, ready);
        if !failed.load(Ordering::SeqCst) {
            assert!(ended.unwrap().merge.is_some());
            break;
        }
        refusals.push((phase, format!("{:?}", ended.unwrap_err().error)));
    }
    let said = refusals
        .iter()
        .filter(|(phase, _)| *phase == "logical.count");
    let said: Vec<_> = said.map(|(_, error)| error.as_str()).collect();
    assert!(!said.is_empty(), "{refusals:?}");
    assert!(
        said.iter().all(|error| *error == "Storage(Busy)"),
        "{refusals:?}"
    );
    fixture.cleanup();
}
