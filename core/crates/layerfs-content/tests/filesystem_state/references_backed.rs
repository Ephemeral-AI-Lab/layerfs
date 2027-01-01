//! Public backed reference/release operations. Providers here are explicit
//! external memory fixtures; this does not qualify the real Save owner wiring.
use crate::support;
use layerfs_content::filesystem::{
    build_filesystem, scope_for_seed, update_filesystem, update_filesystem_streamed_backed,
    DirectoryUpdate, FilesystemInput, FilesystemObjects, FilesystemResources, FilesystemResult,
    InodeUpdate,
};
use layerfs_content::object::inode_leaf::{InodeKind, InodeValue};
use layerfs_content::{
    AuthenticatedObjects, ContentError, ContentResult, FinalizedConsumer, FinalizedObject,
    ObjectId, ObjectRole,
};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};
use support::filesystem::{name_of, synthetic, value, TreeReader, TreeStore};
use support::reference_records::{key, Records, FRAME, NODE, PARENT, ROOT, ROW, WORK};
use support::reference_rows::{prepared, Rows};

fn typed(kind: InodeKind) -> InodeValue {
    value(
        kind,
        synthetic("references/content"),
        synthetic("references/metadata"),
    )
}
fn directory(parent: u64, entries: &[(&str, u64)]) -> DirectoryUpdate {
    let mut changes = entries
        .iter()
        .map(|(name, serial)| (name_of(name), Some(*serial)))
        .collect::<Vec<_>>();
    changes.sort_by(|left, right| left.0.cmp(&right.0));
    DirectoryUpdate { parent, changes }
}
fn base(
    directories: &[DirectoryUpdate],
    kinds: &[(u64, InodeKind)],
) -> (TreeStore, FilesystemResult) {
    let mut store = TreeStore::new();
    let new = kinds.iter().map(|(serial, _)| *serial).collect::<Vec<_>>();
    let inodes = kinds
        .iter()
        .map(|(serial, kind)| InodeUpdate {
            serial: *serial,
            value: typed(*kind),
        })
        .collect::<Vec<_>>();
    let input = FilesystemInput {
        base: None,
        scope: scope_for_seed([73; 32]),
        root_serial: 1,
        resources: FilesystemResources::default(),
        directories,
        inodes: &inodes,
        new_inodes: &new,
    };
    let result = build_filesystem(
        &mut FilesystemObjects::new(&TreeStore::new(), &mut store),
        &input,
        None,
    )
    .unwrap();
    (store, result)
}
fn update_input<'a>(
    base: &FilesystemResult,
    directories: &'a [DirectoryUpdate],
    inodes: &'a [InodeUpdate],
    new: &'a [u64],
    resources: FilesystemResources,
) -> FilesystemInput<'a> {
    FilesystemInput {
        base: Some(base.root),
        scope: base.value.scope(),
        root_serial: 1,
        resources,
        directories,
        inodes,
        new_inodes: new,
    }
}
struct Consumer(Rc<RefCell<TreeStore>>, Rc<Cell<bool>>, Rc<Cell<usize>>);
impl FinalizedConsumer for Consumer {
    fn accept(&mut self, object: FinalizedObject) -> ContentResult<()> {
        if self.1.get() {
            self.2.set(self.2.get() + 1);
        }
        self.0.borrow_mut().accept(object)
    }
}
struct Accepted<'a> {
    base: &'a TreeStore,
    emitted: Rc<RefCell<TreeStore>>,
    failure: Option<&'static str>,
    reads: Cell<usize>,
    fault: Rc<Cell<bool>>,
}
impl AuthenticatedObjects for Accepted<'_> {
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        self.reads.set(self.reads.get() + 1);
        if let Some(what) = self.failure {
            self.fault.set(true);
            return Err(ContentError::ProviderFailure { what });
        }
        ids.iter()
            .map(|id| {
                // Exact presence selects the original accepted object. Neither an
                // unavailable object nor a failed authentication triggers fallback.
                if self.emitted.borrow().canonical(*id).is_some() {
                    self.emitted.borrow().read_canonical(*id)
                } else {
                    self.base.read_canonical(*id)
                }
            })
            .collect()
    }
}
struct InitialReader<'a> {
    store: &'a TreeStore,
    fault: Rc<Cell<bool>>,
    after_failure: Rc<Cell<usize>>,
}
impl AuthenticatedObjects for InitialReader<'_> {
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        if self.fault.get() {
            self.after_failure.set(self.after_failure.get() + 1);
        }
        self.store.read_canonical_batch(ids)
    }
}
fn backed(
    store: &TreeStore,
    input: &FilesystemInput<'_>,
    records: &mut Records,
    accepted: bool,
    failure: Option<&'static str>,
) -> (ContentResult<FilesystemResult>, TreeStore, usize) {
    let emitted = Rc::new(RefCell::new(TreeStore::new()));
    let post_accepts = Rc::new(Cell::new(0));
    let post_reads = Rc::new(Cell::new(0));
    let mut consumer = Consumer(emitted.clone(), records.fault.clone(), post_accepts.clone());
    let initial = InitialReader {
        store,
        fault: records.fault.clone(),
        after_failure: post_reads.clone(),
    };
    let source = Accepted {
        base: store,
        emitted: emitted.clone(),
        failure,
        reads: Cell::new(0),
        fault: records.fault.clone(),
    };
    let mut objects = if accepted {
        FilesystemObjects::new_with_accepted(&initial, &mut consumer, &source)
    } else {
        FilesystemObjects::new(&initial, &mut consumer)
    };
    let rows = Rows::of(input);
    let result = update_filesystem_streamed_backed(&mut objects, &prepared(&rows), records, None);
    assert_eq!(
        post_accepts.get(),
        0,
        "no consumer emission after first deciding provider failure"
    );
    assert_eq!(
        post_reads.get(),
        0,
        "no initial demand after first deciding provider failure"
    );
    let retained = emitted.borrow().clone();
    (result, retained, source.reads.get())
}
fn no_final(store: &TreeStore) {
    assert!(!store
        .order()
        .iter()
        .any(|(_, role)| *role == ObjectRole::FilesystemRoot));
}
fn assert_retained_children(store: &TreeStore) {
    assert!(store
        .order()
        .iter()
        .any(|(_, role)| *role == ObjectRole::DirectoryLeaf));
    no_final(store);
}
fn folded(store: &TreeStore, emitted: &TreeStore) -> TreeStore {
    let mut all = store.clone();
    all.absorb(emitted);
    all
}
/// The bindings the row of `serial` says it gained and lost.
fn tally(records: &Records, serial: u64) -> (u64, u64) {
    let row = &records.values[&key(ROW, serial)];
    match row.as_slice() {
        [2] => return (1, 0),
        [3] => return (0, 1),
        _ => assert_eq!((row.len(), row[0]), (17, 1), "a version and two sums"),
    }
    let sum = |at: usize| u64::from_be_bytes(row[at..at + 8].try_into().unwrap());
    let sums = (sum(1), sum(9));
    assert!(!matches!(sums, (1, 0) | (0, 1)));
    sums
}

#[test]
fn wide_multiwindow_direct_rows_remove_the_reducer_quota_and_match_canonical_roots() {
    let count = 257u64;
    let directories = [DirectoryUpdate {
        parent: 1,
        changes: (2..count + 2)
            .map(|serial| (name_of(&format!("f{serial:05}")), Some(serial)))
            .collect(),
    }];
    let mut kinds = vec![(1, InodeKind::Directory)];
    kinds.extend((2..count + 2).map(|serial| (serial, InodeKind::RegularFile)));
    let (store, original) = base(&directories, &kinds);
    let edits = [DirectoryUpdate {
        parent: 1,
        changes: directories[0]
            .changes
            .iter()
            .map(|(name, _)| (name.clone(), None))
            .collect(),
    }];
    let input = update_input(
        &original,
        &edits,
        &[],
        &[],
        FilesystemResources {
            maximum_pending_records: 1,
            ordering_bytes: 8192,
            base_read_batch: 7,
            ..Default::default()
        },
    );
    let mut records = Records::default();
    let (actual, emitted, reads) = backed(&store, &input, &mut records, false, None);
    let actual = actual.unwrap();
    let expected_input = update_input(&original, &edits, &[], &[], FilesystemResources::default());
    let mut expected_store = TreeStore::new();
    let expected = update_filesystem(
        &mut FilesystemObjects::new(&store, &mut expected_store),
        &expected_input,
        None,
    )
    .unwrap();
    assert_eq!((actual.root, actual.value), (expected.root, expected.value));
    assert_eq!(actual.counters.references.final_removals, count);
    assert_eq!(actual.counters.references.serials_scanned, count);
    assert_eq!(actual.counters.references.peak_pending, 0);
    assert_eq!(actual.counters.references.rows_spilled, 0);
    assert!(records.enumerations >= 10);
    assert_eq!(records.maximum_keys, 64);
    assert!(records.maximum_job <= 65_536);
    assert_eq!(reads, 0);
    assert!(!records
        .values
        .keys()
        .any(|key| key.kind == WORK || key.kind == FRAME));
    let all = folded(&store, &emitted);
    let read = TreeReader::new(&all, actual.root).unwrap();
    assert_eq!(read.resolve_inode(2), Err(ContentError::PathNotFound));
    assert_eq!(
        read.resolve_inode(count + 1),
        Err(ContentError::PathNotFound)
    );
    assert_eq!(records.after_failure, 0);
}

#[test]
fn a_row_pass_reads_sixty_four_rows_to_a_job_and_matches_canonical_roots() {
    // One hundred files leave a directory: a hundred rows, in pages of 64 and
    // 36. A page is one job, and each of the two passes ends on its second. The
    // removals were held in one window and written 64 inodes to a job: two
    // guarded writes and no read, because no row lies past the highest serial
    // one was written for. The parent's bindings did not change, so it has no
    // row. A file holds no names, so none is queued to be walked.
    let count = 100u64;
    let directories = [DirectoryUpdate {
        parent: 1,
        changes: (2..count + 2)
            .map(|serial| (name_of(&format!("f{serial:05}")), Some(serial)))
            .collect(),
    }];
    let mut kinds = vec![(1, InodeKind::Directory)];
    kinds.extend((2..count + 2).map(|serial| (serial, InodeKind::RegularFile)));
    let (store, original) = base(&directories, &kinds);
    let edits = [DirectoryUpdate {
        parent: 1,
        changes: directories[0]
            .changes
            .iter()
            .map(|(name, _)| (name.clone(), None))
            .collect(),
    }];
    let input = update_input(&original, &edits, &[], &[], FilesystemResources::default());
    let mut records = Records::default();
    let (actual, _, _) = backed(&store, &input, &mut records, false, None);
    let actual = actual.unwrap();
    let mut expected_store = TreeStore::new();
    let expected = update_filesystem(
        &mut FilesystemObjects::new(&store, &mut expected_store),
        &input,
        None,
    )
    .unwrap();
    assert_eq!((actual.root, actual.value), (expected.root, expected.value));
    assert_eq!(actual.counters.references.serials_scanned, count);
    assert_eq!(actual.counters.references.final_removals, count);
    assert_eq!(records.wide_reads, 0);
    assert_eq!(records.row_jobs, 2, "one guarded write for 64 inodes");
    assert_eq!(records.work_jobs, 0);
    assert_eq!(
        records.enumerations, 4,
        "each pass ends on its page of 36 rows without asking for one more"
    );
    assert_eq!(records.maximum_changes, 64);
    assert_eq!(records.after_failure, 0);
}

#[test]
fn a_transfer_moves_twenty_one_directories_to_a_job() {
    // One hundred directories with a file each leave the root. They are queued
    // 32 to a job (four jobs of at most 64 changes) and leave the queue 21 to a
    // job: 21, 21, 21 and 1 of the first 64 keys, 21 and 15 of the rest, each
    // time one read of the work items, one of the nodes and rebuilt roots, one
    // write.
    let count = 100u64;
    let mut directories = vec![DirectoryUpdate {
        parent: 1,
        changes: (2..count + 2)
            .map(|serial| (name_of(&format!("d{serial:05}")), Some(serial)))
            .collect(),
    }];
    directories.extend((2..count + 2).map(|serial| directory(serial, &[("f", serial + count)])));
    let mut kinds = (1..count + 2)
        .map(|serial| (serial, InodeKind::Directory))
        .collect::<Vec<_>>();
    kinds.extend((count + 2..2 * count + 2).map(|serial| (serial, InodeKind::RegularFile)));
    let (store, original) = base(&directories, &kinds);
    let edits = [DirectoryUpdate {
        parent: 1,
        changes: directories[0]
            .changes
            .iter()
            .map(|(name, _)| (name.clone(), None))
            .collect(),
    }];
    let input = update_input(&original, &edits, &[], &[], FilesystemResources::default());
    let mut records = Records::default();
    let (actual, _, _) = backed(&store, &input, &mut records, false, None);
    let actual = actual.unwrap();
    let expected = update_filesystem(
        &mut FilesystemObjects::new(&store, &mut TreeStore::new()),
        &input,
        None,
    )
    .unwrap();
    assert_eq!((actual.root, actual.value), (expected.root, expected.value));
    assert_eq!(actual.counters.references.final_removals, 2 * count);
    assert_eq!(records.maximum_read_keys, 42);
    assert_eq!(records.wide_reads, 2 * 6, "two reads a transfer");
    assert_eq!(records.work_jobs, 4 + 6, "seed jobs and transfers");
    assert_eq!(records.maximum_changes, 64);
    assert_eq!(records.after_failure, 0);
}

#[test]
fn a_released_directory_without_names_is_not_walked() {
    // `old` holds nothing in the base, `emptied` nothing after this update:
    // `full` alone is walked. No reader of accepted objects is given, so the
    // empty page of `emptied`, built just now, is not read back.
    let directories = [
        directory(1, &[("emptied", 10), ("full", 11), ("old", 12)]),
        directory(10, &[("a", 2)]),
        directory(11, &[("b", 3)]),
        directory(12, &[]),
    ];
    let kinds = [
        (1, InodeKind::Directory),
        (2, InodeKind::RegularFile),
        (3, InodeKind::RegularFile),
        (10, InodeKind::Directory),
        (11, InodeKind::Directory),
        (12, InodeKind::Directory),
    ];
    let (store, original) = base(&directories, &kinds);
    let gone = |parent, names: &[&str]| DirectoryUpdate {
        parent,
        changes: names.iter().map(|name| (name_of(name), None)).collect(),
    };
    let edits = [gone(1, &["emptied", "full", "old"]), gone(10, &["a"])];
    let input = update_input(&original, &edits, &[], &[], FilesystemResources::default());
    let mut records = Records::default();
    let (result, _, _) = backed(&store, &input, &mut records, false, None);
    let result = result.unwrap();
    let release = result.counters.release;
    assert_eq!((release.pages, release.traversed_directories), (1, 1));
    assert_eq!(release.peak_depth, 1);
    assert_eq!(result.counters.references.final_removals, 5);
    // The same tree as when nothing but the three names goes.
    let whole = update_input(
        &original,
        &edits[..1],
        &[],
        &[],
        FilesystemResources::default(),
    );
    let expected = update_filesystem(
        &mut FilesystemObjects::new(&store, &mut TreeStore::new()),
        &whole,
        None,
    )
    .unwrap();
    assert_eq!(result.root, expected.root);
    assert_eq!(records.after_failure, 0);
}

#[test]
fn nothing_is_searched_for_release_when_no_binding_was_removed() {
    let directories = [directory(1, &[("a", 2), ("b", 3)])];
    let kinds = [
        (1, InodeKind::Directory),
        (2, InodeKind::RegularFile),
        (3, InodeKind::RegularFile),
    ];
    let (store, original) = base(&directories, &kinds);
    // Two more names for one file; then the same with one of its names gone,
    // which leaves it two and is a removal all the same.
    let linked = directory(1, &[("c", 2), ("d", 2)]);
    let mut moved = linked.clone();
    moved.changes.insert(0, (name_of("a"), None));
    for (edit, links, passes, scanned) in [(linked, 3, 1, 0), (moved, 2, 2, 1)] {
        let edits = [edit];
        let input = update_input(&original, &edits, &[], &[], FilesystemResources::default());
        let mut records = Records::default();
        let (result, emitted, _) = backed(&store, &input, &mut records, false, None);
        let result = result.unwrap();
        let all = folded(&store, &emitted);
        let read = TreeReader::new(&all, result.root).unwrap();
        assert_eq!(
            read.resolve_inode(2).unwrap().value.namespace_ref_count,
            links
        );
        assert_eq!(records.enumerations, passes, "the final rows' pass is one");
        assert_eq!(result.counters.references.serials_scanned, scanned);
        assert_eq!(result.counters.release, Default::default());
    }
}

#[test]
fn a_new_directory_left_out_is_looked_for_only_when_validation_met_too_few_names() {
    let (store, original) = base(&[directory(1, &[])], &[(1, InodeKind::Directory)]);
    let values = [2, 3].map(|serial| InodeUpdate {
        serial,
        value: typed(InodeKind::Directory),
    });
    // Two new directories with a header each. In the second case nothing binds
    // the other one: it is dropped, and only then do records say which it is.
    // The names of the three are opened for the check of the input and for
    // validation, and the root's once more to build it. The search opens all
    // three again, and the dropped directory is looked into.
    for (names, opened, parents) in [
        (&[("a", 2), ("b", 3)][..], 3 + 3 + 1, 0),
        (&[("a", 2)][..], 3 + 3 + 1 + 3 + 1, 2),
    ] {
        let edits = [directory(1, names), directory(2, &[]), directory(3, &[])];
        let input = update_input(
            &original,
            &edits,
            &values,
            &[2, 3],
            FilesystemResources::default(),
        );
        let rows = Rows::of(&input);
        let mut records = Records::default();
        let mut emitted = TreeStore::new();
        let actual = update_filesystem_streamed_backed(
            &mut FilesystemObjects::new(&store, &mut emitted),
            &prepared(&rows),
            &mut records,
            None,
        )
        .unwrap();
        let expected = update_filesystem(
            &mut FilesystemObjects::new(&store, &mut TreeStore::new()),
            &input,
            None,
        )
        .unwrap();
        assert_eq!((actual.root, actual.value), (expected.root, expected.value));
        assert_eq!(rows.name_passes.get(), opened, "{names:?}");
        let kept = records.values.keys().filter(|key| key.kind == PARENT);
        assert_eq!(kept.count(), parents, "{names:?}");
    }
}

#[test]
fn a_serial_moved_inside_one_window_is_read_once_and_written_once_from_its_first_result() {
    let directories = [
        directory(1, &[("a", 10), ("b", 11)]),
        directory(10, &[("file", 2)]),
        directory(11, &[]),
    ];
    let kinds = [
        (1, InodeKind::Directory),
        (2, InodeKind::RegularFile),
        (10, InodeKind::Directory),
        (11, InodeKind::Directory),
    ];
    let (store, original) = base(&directories, &kinds);
    // Directory 10 loses the binding before directory 11 gains it: both sums of
    // serial 2 are made inside one window.
    let edits = [
        DirectoryUpdate {
            parent: 10,
            changes: vec![(name_of("file"), None)],
        },
        directory(11, &[("file", 2)]),
    ];
    let input = update_input(&original, &edits, &[], &[], FilesystemResources::default());
    let mut records = Records::default();
    let (actual, _, _) = backed(&store, &input, &mut records, false, None);
    let actual = actual.unwrap();
    let mut expected_store = TreeStore::new();
    let expected = update_filesystem(
        &mut FilesystemObjects::new(&store, &mut expected_store),
        &input,
        None,
    )
    .unwrap();
    assert_eq!((actual.root, actual.value), (expected.root, expected.value));
    assert_eq!(tally(&records, 2), (1, 1));
    // One version: both effects left in the same write, guarded by the row's
    // absence. The two directories have new values but the same bindings, so
    // the file's row is the only one.
    assert_eq!(records.row_versions.len(), 1);
    assert_eq!(records.row_versions[&2].len(), 1);
    assert_eq!(records.row_jobs, 1);
    assert_eq!(actual.counters.references.rows_touched, 1);
    assert_eq!(records.after_failure, 0);
}

#[test]
fn a_refused_window_writes_none_of_its_rows_and_keeps_the_whole_write_as_the_original() {
    let directories = [directory(1, &[("a", 2), ("b", 3), ("c", 4)])];
    let kinds = [
        (1, InodeKind::Directory),
        (2, InodeKind::RegularFile),
        (3, InodeKind::RegularFile),
        (4, InodeKind::RegularFile),
    ];
    let (store, original) = base(&directories, &kinds);
    let edits = [DirectoryUpdate {
        parent: 1,
        changes: ["a", "b", "c"].map(|name| (name_of(name), None)).to_vec(),
    }];
    let input = update_input(&original, &edits, &[], &[], FilesystemResources::default());
    // The provider refuses the guard of the last row, after those of the two
    // before it were accepted.
    let mut refused = Records {
        refuse_key: Some(key(ROW, 4)),
        ..Default::default()
    };
    let (result, emitted, _) = backed(&store, &input, &mut refused, false, None);
    assert_eq!(
        result,
        Err(ContentError::ProviderFailure {
            what: "filesystem backing precondition"
        })
    );
    assert!(!refused.values.keys().any(|key| key.kind == ROW));
    let original = refused.original.as_ref().unwrap();
    let keys = original.iter().map(|change| change.key).collect::<Vec<_>>();
    assert_eq!(keys, [2, 3, 4].map(|serial| key(ROW, serial)));
    assert_eq!(refused.row_jobs, 1);
    assert_eq!(refused.after_failure, 0);
    no_final(&emitted);
}

#[test]
fn a_batched_transfer_returns_its_first_items_refusal_and_writes_nothing() {
    let directories = [
        directory(1, &[("a", 2), ("b", 3)]),
        directory(2, &[("c", 4)]),
        directory(3, &[("d", 5)]),
    ];
    let kinds = [
        (1, InodeKind::Directory),
        (2, InodeKind::Directory),
        (3, InodeKind::Directory),
        (4, InodeKind::RegularFile),
        (5, InodeKind::RegularFile),
    ];
    let (store, original) = base(&directories, &kinds);
    let edits = [DirectoryUpdate {
        parent: 1,
        changes: ["a", "b"].map(|name| (name_of(name), None)).to_vec(),
    }];
    let input = update_input(&original, &edits, &[], &[], FilesystemResources::default());
    // Serials 2 and 3 are queued as work items 1 and 2 and leave in one job.
    // The second item's work record cannot be read; in one case the first
    // item's node state is wrong as well.
    for (first_is_wrong, refusal) in [
        (true, "filesystem release node state"),
        (false, "filesystem release work missing"),
    ] {
        let mut records = Records::default();
        records.queued_answers.insert(key(WORK, 2), None);
        if first_is_wrong {
            records
                .queued_answers
                .insert(key(NODE, 2), Some(vec![1, 1]));
        }
        let (result, emitted, _) = backed(&store, &input, &mut records, false, None);
        // The first item is checked before the second one's unreadable record
        // is reported, as when each item was its own job.
        assert_eq!(result, Err(ContentError::InvalidRecord(refusal)));
        // Nothing of the job is written, the readable first item included.
        assert_eq!(records.work_jobs, 1, "the seed's queueing job only");
        assert!(records.values.contains_key(&key(WORK, 1)));
        assert!(records.values.contains_key(&key(WORK, 2)));
        assert_eq!(records.values[&key(NODE, 2)], [1, 0]);
        assert_eq!(records.values[&key(NODE, 3)], [1, 0]);
        assert!(!records.values.keys().any(|key| key.kind == FRAME));
        assert_eq!(records.after_failure, 0);
        no_final(&emitted);
    }
}

#[test]
fn release_creates_lower_serial_rows_repeated_counts_and_surviving_aliases_without_losing_final_rows(
) {
    let directories = [
        directory(1, &[("keep", 3), ("top", 100)]),
        directory(100, &[("a", 2), ("b", 2), ("shared", 3), ("sub", 101)]),
        directory(101, &[("leaf", 4)]),
    ];
    let kinds = [
        (1, InodeKind::Directory),
        (2, InodeKind::RegularFile),
        (3, InodeKind::RegularFile),
        (4, InodeKind::RegularFile),
        (100, InodeKind::Directory),
        (101, InodeKind::Directory),
    ];
    let (store, original) = base(&directories, &kinds);
    let edits = [DirectoryUpdate {
        parent: 1,
        changes: vec![(name_of("top"), None)],
    }];
    let input = update_input(
        &original,
        &edits,
        &[],
        &[],
        FilesystemResources {
            base_read_batch: 2,
            ..Default::default()
        },
    );
    let mut records = Records::default();
    let (result, emitted, _) = backed(&store, &input, &mut records, false, None);
    let result = result.unwrap();
    let all = folded(&store, &emitted);
    let read = TreeReader::new(&all, result.root).unwrap();
    for serial in [2, 4, 100, 101] {
        assert_eq!(read.resolve_inode(serial), Err(ContentError::PathNotFound));
    }
    assert_eq!(read.resolve_inode(3).unwrap().value.namespace_ref_count, 1);
    assert_eq!(read.resolve_child(1, &name_of("keep")).unwrap().serial, 3);
    assert_eq!(tally(&records, 2), (0, 2));
    assert_eq!(tally(&records, 3), (0, 1));
    assert!(records
        .values
        .keys()
        .filter(|key| key.kind == NODE)
        .all(|key| records.values[key] == [1, 2]));
    assert_eq!(result.counters.release.released, 5);
    assert_eq!(result.counters.release.peak_depth, 2);
    let mut sink = TreeStore::new();
    let expected =
        update_filesystem(&mut FilesystemObjects::new(&store, &mut sink), &input, None).unwrap();
    assert_eq!(result.root, expected.root);
}

#[test]
fn deep_release_persists_namespace_frames_and_finishes_all_fifo_windows() {
    let depth = 70u64;
    let mut directories = vec![directory(1, &[("top", 2)])];
    directories.extend((2..depth + 1).map(|serial| directory(serial, &[("next", serial + 1)])));
    directories.push(directory(depth + 1, &[("file", depth + 2)]));
    let mut kinds = (1..depth + 2)
        .map(|serial| (serial, InodeKind::Directory))
        .collect::<Vec<_>>();
    kinds.push((depth + 2, InodeKind::RegularFile));
    let (store, original) = base(&directories, &kinds);
    let edits = [DirectoryUpdate {
        parent: 1,
        changes: vec![(name_of("top"), None)],
    }];
    let input = update_input(&original, &edits, &[], &[], FilesystemResources::default());
    let mut records = Records::default();
    let (result, emitted, _) = backed(&store, &input, &mut records, false, None);
    let result = result.unwrap();
    assert_eq!(result.counters.release.peak_depth, depth as usize);
    assert_eq!(result.counters.references.final_removals, depth + 1);
    assert_eq!(
        records.values.keys().filter(|key| key.kind == NODE).count(),
        depth as usize
    );
    assert!(!records
        .values
        .keys()
        .any(|key| key.kind == WORK || key.kind == FRAME));
    let all = folded(&store, &emitted);
    let read = TreeReader::new(&all, result.root).unwrap();
    for serial in [depth + 1, depth + 2] {
        assert_eq!(read.resolve_inode(serial), Err(ContentError::PathNotFound));
    }
    assert_eq!(records.after_failure, 0);
}

#[test]
fn complete_zero_seed_finishes_before_any_directory_release_even_across_windows() {
    let count = 70u64;
    let mut directories = vec![DirectoryUpdate {
        parent: 1,
        changes: (2..count + 2)
            .map(|serial| (name_of(&format!("d{serial:04}")), Some(serial)))
            .collect(),
    }];
    directories.extend((2..count + 2).map(|serial| directory(serial, &[("f", serial + count)])));
    let mut kinds = (1..count + 2)
        .map(|serial| (serial, InodeKind::Directory))
        .collect::<Vec<_>>();
    kinds.extend((count + 2..2 * count + 2).map(|serial| (serial, InodeKind::RegularFile)));
    let (store, original) = base(&directories, &kinds);
    let edits = [DirectoryUpdate {
        parent: 1,
        changes: directories[0]
            .changes
            .iter()
            .map(|(name, _)| (name.clone(), None))
            .collect(),
    }];
    let input = update_input(
        &original,
        &edits,
        &[],
        &[],
        FilesystemResources {
            base_read_batch: 5,
            ..Default::default()
        },
    );
    let mut records = Records {
        refuse_kind: Some(FRAME),
        ..Default::default()
    };
    let (result, emitted, _) = backed(&store, &input, &mut records, false, None);
    assert_eq!(
        result,
        Err(ContentError::ProviderFailure {
            what: "filesystem backing precondition"
        })
    );
    assert_eq!(
        records.values.keys().filter(|key| key.kind == WORK).count(),
        count as usize
    );
    assert!(!records.values.keys().any(|key| key.kind == FRAME));
    assert_eq!(
        records.values.keys().filter(|key| key.kind == NODE).count(),
        count as usize
    );
    assert_eq!(records.after_failure, 0);
    assert_retained_children(&emitted);
    let original = records.original.as_ref().unwrap();
    assert!(original
        .iter()
        .any(|change| change.key.kind == WORK && change.value.is_none()));
    assert!(original.iter().any(|change| change.key.kind == FRAME));
    let mut control = Records::default();
    let (result, _, _) = backed(&store, &input, &mut control, false, None);
    let result = result.unwrap();
    // All independent seeds are transferred before page work, just as on the
    // resident route. This is cursor-frame occupancy, not tree/path depth.
    assert_eq!(result.counters.release.peak_depth, count as usize);
    assert_eq!(result.counters.references.final_removals, 2 * count);
    assert!(!control
        .values
        .keys()
        .any(|key| key.kind == WORK || key.kind == FRAME));
}

/// A fault of the records and the refusal it must meet.
type Fault = (fn(&mut Records), ContentError);

#[test]
fn a_lost_or_malformed_row_fails_a_pass_without_final_output_or_later_calls() {
    let directories = [directory(1, &[("file", 2)])];
    let (store, original) = base(
        &directories,
        &[(1, InodeKind::Directory), (2, InodeKind::RegularFile)],
    );
    let edits = [DirectoryUpdate {
        parent: 1,
        changes: vec![(name_of("file"), None)],
    }];
    let input = update_input(&original, &edits, &[], &[], FilesystemResources::default());
    // A row the records lost is met by the pass that counts them, or by the
    // provider without pages when it cannot answer for a key it listed.
    for (without_pages, lost) in [
        (false, "filesystem touched membership"),
        (true, "filesystem backing record page"),
    ] {
        let faults: [Fault; 4] = [
            (
                |records| records.missing_kind = Some(ROW),
                ContentError::InvalidRecord(lost),
            ),
            (
                |records| records.corrupt_kind = Some(ROW),
                ContentError::InvalidRecord("filesystem reference row"),
            ),
            (
                |records| records.malformed_key = true,
                if without_pages {
                    ContentError::ProviderFailure {
                        what: "fixture terminal",
                    }
                } else {
                    ContentError::InvalidRecord("filesystem state key")
                },
            ),
            (
                |records| records.duplicate_key = true,
                ContentError::NonCanonicalOrdering,
            ),
        ];
        for (fault, expected) in faults {
            let mut records = Records {
                without_pages,
                ..Default::default()
            };
            fault(&mut records);
            let (result, emitted, _) = backed(&store, &input, &mut records, false, None);
            assert_eq!(result, Err(expected));
            no_final(&emitted);
        }
    }
    let mut plain = Records {
        without_pages: true,
        ..Default::default()
    };
    let (by_keys, _, _) = backed(&store, &input, &mut plain, false, None);
    let (by_pages, _, _) = backed(&store, &input, &mut Records::default(), false, None);
    assert_eq!(by_keys.unwrap(), by_pages.unwrap());
}

#[test]
fn row_mutation_and_child_progress_are_atomic_and_keep_original_refusal_custody() {
    let directories = [directory(1, &[("top", 10)]), directory(10, &[("file", 2)])];
    let (store, original) = base(
        &directories,
        &[
            (1, InodeKind::Directory),
            (2, InodeKind::RegularFile),
            (10, InodeKind::Directory),
        ],
    );
    let edits = [DirectoryUpdate {
        parent: 1,
        changes: vec![(name_of("top"), None)],
    }];
    let input = update_input(&original, &edits, &[], &[], FilesystemResources::default());
    let mut refused = Records {
        refuse_child_progress: true,
        ..Default::default()
    };
    let (result, emitted, _) = backed(&store, &input, &mut refused, false, None);
    assert_eq!(
        result,
        Err(ContentError::ProviderFailure {
            what: "filesystem backing precondition"
        })
    );
    assert!(!refused.values.contains_key(&key(ROW, 2)));
    let frame = &refused.values[&key(FRAME, 1)];
    assert_eq!(frame.len(), 45);
    assert_eq!(&frame[43..], &[0, 0]);
    let original = refused.original.as_ref().unwrap();
    assert!(original.iter().any(|change| change.key == key(ROW, 2)));
    assert!(original.iter().any(|change| change.key == key(FRAME, 1)));
    assert_eq!(refused.after_failure, 0);
    assert_retained_children(&emitted);
    let mut failed = Records {
        fail_kind: Some(WORK),
        ..Default::default()
    };
    let (result, emitted, _) = backed(&store, &input, &mut failed, false, None);
    assert_eq!(
        result,
        Err(ContentError::ProviderFailure {
            what: "original indexed reference failure"
        })
    );
    assert!(failed.original.is_some());
    assert_eq!(failed.after_failure, 0);
    assert_retained_children(&emitted);
}

#[test]
fn missing_work_window_is_not_false_completion_and_no_rows_are_dropped_for_final_scan() {
    let directories = [directory(1, &[("top", 10)]), directory(10, &[])];
    let (store, original) = base(
        &directories,
        &[(1, InodeKind::Directory), (10, InodeKind::Directory)],
    );
    let edits = [DirectoryUpdate {
        parent: 1,
        changes: vec![(name_of("top"), None)],
    }];
    let input = update_input(&original, &edits, &[], &[], FilesystemResources::default());
    let mut records = Records {
        missing_queued: true,
        ..Default::default()
    };
    let (result, emitted, _) = backed(&store, &input, &mut records, false, None);
    assert_eq!(
        result,
        Err(ContentError::InvalidRecord(
            "filesystem release work missing"
        ))
    );
    assert!(records.values.contains_key(&key(WORK, 1)));
    assert!(records.values.contains_key(&key(ROW, 10)));
    assert_eq!(records.after_failure, 0);
    assert_retained_children(&emitted);
}

#[test]
fn rebuilt_released_directory_requires_same_save_capability_and_keeps_original_accepted_reader_error(
) {
    let directories = [
        directory(1, &[("top", 10)]),
        directory(10, &[("a", 2), ("b", 3)]),
    ];
    let (store, original) = base(
        &directories,
        &[
            (1, InodeKind::Directory),
            (2, InodeKind::RegularFile),
            (3, InodeKind::RegularFile),
            (10, InodeKind::Directory),
        ],
    );
    // Directory10 was rebuilt and accepted before its last parent binding was
    // released. Reading its old root would incorrectly retain inode3.
    let edits = [
        DirectoryUpdate {
            parent: 1,
            changes: vec![(name_of("top"), None)],
        },
        DirectoryUpdate {
            parent: 10,
            changes: vec![(name_of("b"), None)],
        },
    ];
    let input = update_input(&original, &edits, &[], &[], FilesystemResources::default());
    let mut missing = Records::default();
    let (result, emitted, reads) = backed(&store, &input, &mut missing, false, None);
    assert_eq!(
        result,
        Err(ContentError::ProviderFailure {
            what: "filesystem accepted-object reader unavailable"
        })
    );
    assert_eq!(reads, 0);
    assert_retained_children(&emitted);
    assert!(missing.values.keys().any(|key| key.kind == WORK));
    let mut failed = Records::default();
    let (result, emitted, reads) = backed(
        &store,
        &input,
        &mut failed,
        true,
        Some("original same-Save accepted failure"),
    );
    assert_eq!(
        result,
        Err(ContentError::ProviderFailure {
            what: "original same-Save accepted failure"
        })
    );
    assert_eq!(reads, 1);
    assert_retained_children(&emitted);
    assert!(failed.values.keys().any(|key| key.kind == FRAME));
    let mut records = Records::default();
    let (result, emitted, reads) = backed(&store, &input, &mut records, true, None);
    let result = result.unwrap();
    assert!(reads > 0);
    let all = folded(&store, &emitted);
    let read = TreeReader::new(&all, result.root).unwrap();
    for serial in [2, 3, 10] {
        assert_eq!(read.resolve_inode(serial), Err(ContentError::PathNotFound));
    }
    assert_eq!(tally(&records, 2), (0, 1));
    assert_eq!(tally(&records, 3), (0, 1));
    assert_eq!(records.after_failure, 0);
}

#[test]
fn paged_release_keeps_actual_utf8_name_boundaries_and_all_repeated_parent_pages() {
    let count = 257u64;
    let inner = DirectoryUpdate {
        parent: 1000,
        changes: (2..count + 2)
            .map(|serial| {
                (
                    name_of(&format!(
                        "é-{serial:05}-{}",
                        "x".repeat((serial % 7) as usize)
                    )),
                    Some(serial),
                )
            })
            .collect(),
    };
    let directories = [directory(1, &[("top", 1000)]), inner];
    let mut kinds = vec![(1, InodeKind::Directory)];
    kinds.extend((2..count + 2).map(|serial| (serial, InodeKind::RegularFile)));
    kinds.push((1000, InodeKind::Directory));
    let (store, original) = base(&directories, &kinds);
    let edits = [DirectoryUpdate {
        parent: 1,
        changes: vec![(name_of("top"), None)],
    }];
    let input = update_input(
        &original,
        &edits,
        &[],
        &[],
        FilesystemResources {
            base_read_batch: 3,
            ..Default::default()
        },
    );
    let mut records = Records::default();
    let (result, emitted, _) = backed(&store, &input, &mut records, false, None);
    let result = result.unwrap();
    assert_eq!(result.counters.release.entries, count);
    assert_eq!(result.counters.release.released, count);
    assert_eq!(result.counters.release.pages, 5);
    assert_eq!(result.counters.references.final_removals, count + 1);
    assert!(!records
        .values
        .keys()
        .any(|key| key.kind == FRAME || key.kind == WORK));
    for serial in 2..count + 2 {
        assert_eq!(tally(&records, serial), (0, 1));
    }
    let all = folded(&store, &emitted);
    let read = TreeReader::new(&all, result.root).unwrap();
    assert_eq!(read.resolve_inode(258), Err(ContentError::PathNotFound));
    assert_eq!(records.after_failure, 0);
}

#[test]
fn a_stale_row_guard_changes_nothing_and_no_more_new_inodes_than_declared_reach_the_result() {
    let (store, original) = base(&[directory(1, &[])], &[(1, InodeKind::Directory)]);
    let edits = [directory(1, &[("new", 2)])];
    let values = [InodeUpdate {
        serial: 2,
        value: typed(InodeKind::RegularFile),
    }];
    let input = update_input(
        &original,
        &edits,
        &values,
        &[2],
        FilesystemResources::default(),
    );
    let mut stale = Records::default();
    let mut old = vec![0; 17];
    (old[0], old[8]) = (1, 19);
    stale.values.insert(key(ROW, 2), old.clone());
    // The first write of a serial is guarded by the absence of its row, so an
    // occupied row cannot lend its count to a new inode.
    let (result, emitted, _) = backed(&store, &input, &mut stale, false, None);
    assert_eq!(
        result,
        Err(ContentError::ProviderFailure {
            what: "filesystem backing precondition"
        })
    );
    assert_eq!(stale.values.get(&key(ROW, 2)), Some(&old));
    assert!(stale.original.is_some());
    assert_eq!(stale.after_failure, 0);
    no_final(&emitted);
    // The source's points call serials 2 and 3 new, but its list of new serials,
    // which is what was checked against the base, holds one of them or none.
    let edits = [directory(1, &[("also", 3), ("new", 2)])];
    let values = [2, 3].map(|serial| InodeUpdate {
        serial,
        value: typed(InodeKind::RegularFile),
    });
    let input = |new| {
        update_input(
            &original,
            &edits,
            &values,
            new,
            FilesystemResources::default(),
        )
    };
    let both = input(&[2, 3]);
    for (listed, refusal) in [
        (&[2][..], "filesystem fresh membership"),
        (&[][..], "effect inode record"),
    ] {
        let listed = input(listed);
        let rows = Rows {
            listed: &listed,
            ..Rows::of(&both)
        };
        let mut emitted = TreeStore::new();
        assert_eq!(
            update_filesystem_streamed_backed(
                &mut FilesystemObjects::new(&store, &mut emitted),
                &prepared(&rows),
                &mut Records::default(),
                None,
            ),
            Err(ContentError::InvalidRecord(refusal))
        );
        no_final(&emitted);
    }
}

#[test]
fn new_child_inside_released_rebuilt_parent_remains_an_explicit_refusal_with_known_children_retained(
) {
    let directories = [directory(1, &[("top", 10)]), directory(10, &[("old", 2)])];
    let (store, original) = base(
        &directories,
        &[
            (1, InodeKind::Directory),
            (2, InodeKind::RegularFile),
            (10, InodeKind::Directory),
        ],
    );
    let edits = [
        DirectoryUpdate {
            parent: 1,
            changes: vec![(name_of("top"), None)],
        },
        directory(10, &[("new", 3)]),
    ];
    let values = [InodeUpdate {
        serial: 3,
        value: typed(InodeKind::RegularFile),
    }];
    let input = update_input(
        &original,
        &edits,
        &values,
        &[3],
        FilesystemResources::default(),
    );
    let mut records = Records::default();
    let (result, emitted, reads) = backed(&store, &input, &mut records, true, None);
    assert_eq!(result, Err(ContentError::InvalidRecord("released child")));
    assert!(reads > 0);
    assert_retained_children(&emitted);
    assert_eq!(tally(&records, 3), (1, 0));
    assert!(records.values.keys().any(|key| key.kind == FRAME));
    assert_eq!(records.after_failure, 0);
}

#[test]
fn authenticated_max_count_plus_one_is_length_overflow_before_release_or_final_root_on_both_routes()
{
    use layerfs_content::filesystem::construction::reference_count::ReferenceReducer;
    use layerfs_content::filesystem::tree::inode::read::InodeTable;
    use layerfs_content::object::inode_leaf::{decode_inode_value, encode_inode_value, InodeLeaf};
    let (mut store, original) = base(
        &[directory(1, &[("file", 2)])],
        &[(1, InodeKind::Directory), (2, InodeKind::RegularFile)],
    );
    // A genuine new content identity encodes the supported u64 count boundary;
    // there is no identity mismatch or mutable-provider byte injection.
    let mut leaf =
        InodeLeaf::decode(store.canonical(original.value.inode_table()).unwrap()).unwrap();
    let file = leaf.rows.iter_mut().find(|row| row.serial == 2).unwrap();
    let mut maximum = decode_inode_value(&file.value).unwrap();
    maximum.namespace_ref_count = u64::MAX;
    file.value = encode_inode_value(maximum);
    let table = store.insert(ObjectRole::InodeLeaf, leaf.encode().unwrap());
    let value = original.value.with_inode_table(table);
    let root = store.insert(ObjectRole::FilesystemRoot, value.encode().unwrap());
    let maximum_base = FilesystemResult {
        root: layerfs_content::filesystem::FilesystemRootId(root),
        value,
        counters: original.counters,
    };
    let edits = [directory(1, &[("alias", 2)])];
    let input = update_input(
        &maximum_base,
        &edits,
        &[],
        &[],
        FilesystemResources::default(),
    );
    let mut records = Records::default();
    let (result, emitted, _) = backed(&store, &input, &mut records, false, None);
    assert_eq!(result, Err(ContentError::LengthOverflow));
    no_final(&emitted);
    assert!(!records
        .values
        .keys()
        .any(|key| key.kind == WORK || key.kind == NODE));
    assert!(!emitted
        .order()
        .iter()
        .any(|(_, role)| *role == ObjectRole::InodeLeaf));
    let mut resident = TreeStore::new();
    assert_eq!(
        update_filesystem(
            &mut FilesystemObjects::new(&store, &mut resident),
            &input,
            None
        ),
        Err(ContentError::LengthOverflow)
    );
    no_final(&resident);
    let mut reducer = ReferenceReducer::new(4, None, 96, 4096);
    reducer.note_retained_binding(2).unwrap();
    let mut rows = reducer
        .finish(
            &store,
            InodeTable {
                root: table,
                root_serial: 1,
            },
            1,
            1,
        )
        .unwrap();
    assert_eq!(rows.next_change(), Err(ContentError::LengthOverflow));
    // At the exact boundary, a zero effect still retains MAX. A supplied typed
    // count cannot replace the authenticated count in either final derivation.
    let values = [InodeUpdate {
        serial: 2,
        value: typed(InodeKind::RegularFile),
    }];
    let control = update_input(
        &maximum_base,
        &[],
        &values,
        &[],
        FilesystemResources::default(),
    );
    let mut records = Records::default();
    let (result, emitted, _) = backed(&store, &control, &mut records, false, None);
    let result = result.unwrap();
    let all = folded(&store, &emitted);
    let read = TreeReader::new(&all, result.root).unwrap();
    assert_eq!(
        read.resolve_inode(2).unwrap().value.namespace_ref_count,
        u64::MAX
    );
}

#[test]
fn late_final_row_failure_is_forwarded_as_error_without_eof_finalization_or_later_demand() {
    // Every file is bound in two directories and leaves the second one.
    let count = 385u64;
    let names = |parent, binding: fn(u64) -> Option<u64>| DirectoryUpdate {
        parent,
        changes: (2..count + 2)
            .map(|serial| (name_of(&format!("f{serial:05}")), binding(serial)))
            .collect(),
    };
    let mut first = names(1, Some);
    first.changes.insert(0, (name_of("again"), Some(1000)));
    let directories = [first, names(1000, Some)];
    let mut kinds = vec![(1, InodeKind::Directory)];
    kinds.extend((2..count + 2).map(|serial| (serial, InodeKind::RegularFile)));
    kinds.push((1000, InodeKind::Directory));
    let (store, original) = base(&directories, &kinds);
    let edits = [names(1000, |_| None)];
    let input = update_input(&original, &edits, &[], &[], FilesystemResources::default());
    let mut records = Records {
        // Two complete windows of 128 rows reach the inode merge before the
        // refusal, so it has already emitted a provisional leaf.
        fail_final_row_at: Some(382),
        ..Default::default()
    };
    let (result, emitted, _) = backed(&store, &input, &mut records, false, None);
    assert_eq!(
        result,
        Err(ContentError::ProviderFailure {
            what: "original indexed reference failure"
        })
    );
    assert!(records.scan_starts >= 2);
    assert_eq!(records.after_failure, 0);
    assert!(emitted
        .order()
        .iter()
        .any(|(_, role)| *role == ObjectRole::InodeLeaf));
    no_final(&emitted);
    // The common helper's fault latch independently asserts zero postfailure
    // initial-provider demand and zero consumer acceptance, including finalization.
}

#[test]
fn a_supplied_value_needs_no_row_and_a_lost_or_foreign_one_is_refused() {
    let directories = [directory(1, &[("a", 2), ("b", 3)])];
    let (store, original) = base(
        &directories,
        &[
            (1, InodeKind::Directory),
            (2, InodeKind::RegularFile),
            (3, InodeKind::RegularFile),
        ],
    );
    let changed = |serial, kind| InodeUpdate {
        serial,
        value: value(kind, synthetic("changed"), synthetic("references/metadata")),
    };
    let values = [
        changed(2, InodeKind::RegularFile),
        changed(3, InodeKind::RegularFile),
    ];
    let input = update_input(&original, &[], &values, &[], FilesystemResources::default());
    let mut records = Records::default();
    let (result, _, _) = backed(&store, &input, &mut records, false, None);
    let expected = update_filesystem(
        &mut FilesystemObjects::new(&store, &mut TreeStore::new()),
        &input,
        None,
    )
    .unwrap();
    let result = result.unwrap();
    assert_eq!((result.root, result.value), (expected.root, expected.value));
    assert_eq!(result.counters.references.final_values, 2);
    assert_eq!(result.counters.references.rows_touched, 0);
    assert!(!records.values.keys().any(|key| key.kind == ROW));

    // The final pass over the values, the second one, misses the last.
    let rows = Rows {
        short_pass: Some(2),
        ..Rows::of(&input)
    };
    let mut emitted = TreeStore::new();
    assert_eq!(
        update_filesystem_streamed_backed(
            &mut FilesystemObjects::new(&store, &mut emitted),
            &prepared(&rows),
            &mut Records::default(),
            None,
        ),
        Err(ContentError::InvalidRecord("inode row count"))
    );
    no_final(&emitted);

    // The base holds no inode 9, and nothing names the declared inode 9.
    for (new, refusal) in [
        (&[][..], "effect inode record"),
        (&[9][..], "new inode without binding"),
    ] {
        let values = [changed(9, InodeKind::RegularFile)];
        let input = update_input(&original, &[], &values, new, FilesystemResources::default());
        let (result, emitted, _) = backed(&store, &input, &mut Records::default(), false, None);
        assert_eq!(result, Err(ContentError::InvalidRecord(refusal)));
        no_final(&emitted);
    }
}

#[test]
fn rebuilt_roots_are_written_by_the_window_and_a_refused_window_writes_none() {
    // One hundred directories of the base get a file each.
    let count = 100u64;
    let parents = 2..count + 2;
    let mut directories = vec![DirectoryUpdate {
        parent: 1,
        changes: parents
            .clone()
            .map(|serial| (name_of(&format!("d{serial:04}")), Some(serial)))
            .collect(),
    }];
    directories.extend(parents.clone().map(|serial| directory(serial, &[])));
    let kinds = (1..count + 2)
        .map(|serial| (serial, InodeKind::Directory))
        .collect::<Vec<_>>();
    let (store, original) = base(&directories, &kinds);
    let edits = parents
        .clone()
        .map(|serial| directory(serial, &[("file", 1000 + serial)]))
        .collect::<Vec<_>>();
    let new = parents.map(|serial| 1000 + serial).collect::<Vec<_>>();
    let values = new
        .iter()
        .map(|serial| InodeUpdate {
            serial: *serial,
            value: typed(InodeKind::RegularFile),
        })
        .collect::<Vec<_>>();
    let input = update_input(
        &original,
        &edits,
        &values,
        &new,
        FilesystemResources::default(),
    );
    let mut records = Records::default();
    let (actual, _, _) = backed(&store, &input, &mut records, false, None);
    let actual = actual.unwrap();
    let expected = update_filesystem(
        &mut FilesystemObjects::new(&store, &mut TreeStore::new()),
        &input,
        None,
    )
    .unwrap();
    assert_eq!((actual.root, actual.value), (expected.root, expected.value));
    assert_eq!(records.root_jobs, 2, "64 roots and the other 36");

    let mut refused = Records {
        refuse_key: Some(key(ROOT, 90)),
        ..Default::default()
    };
    let (result, emitted, _) = backed(&store, &input, &mut refused, false, None);
    assert_eq!(
        result,
        Err(ContentError::ProviderFailure {
            what: "filesystem backing precondition"
        })
    );
    let written = refused.values.keys().filter(|key| key.kind == ROOT);
    assert_eq!(written.count(), 64);
    assert_eq!(refused.original.as_ref().unwrap().len(), 36);
    assert_eq!(refused.after_failure, 0);
    no_final(&emitted);
}

#[test]
fn a_released_inode_is_left_by_its_supplied_value_as_on_the_resident_route() {
    let directories = [
        directory(1, &[("gone", 5), ("keep", 3), ("top", 10), ("under", 11)]),
        directory(10, &[("a", 2), ("b", 3)]),
        directory(11, &[("c", 4), ("inner", 12)]),
        directory(12, &[("d", 6)]),
        directory(20, &[]),
    ];
    let files = [2, 3, 4, 5, 6].map(|serial| (serial, InodeKind::RegularFile));
    let mut kinds = vec![(1, InodeKind::Directory)];
    kinds.extend(files);
    kinds.extend([10, 11, 12, 20].map(|serial| (serial, InodeKind::Directory)));
    let mut directories = directories.to_vec();
    directories[0]
        .changes
        .insert(0, (name_of("empty"), Some(20)));
    let (store, original) = base(&directories, &kinds);
    let empty = TreeReader::new(&store, original.root)
        .unwrap()
        .resolve_inode(20)
        .unwrap()
        .value
        .content_root;
    let leaves = |parent, names: &[&str]| DirectoryUpdate {
        parent,
        changes: names.iter().map(|name| (name_of(name), None)).collect(),
    };
    let supplied = |serial, kind| InodeUpdate {
        serial,
        value: InodeValue {
            content_root: empty,
            ..typed(kind)
        },
    };
    let all = [leaves(1, &["gone", "top", "under"])];
    let with_b = [leaves(1, &["top"]), leaves(10, &["b"])];
    let cases: [(&[DirectoryUpdate], &[InodeUpdate], u64); 6] = [
        // Both files of 10, the file and the directory of 11, the file of 12.
        (&all, &[], 5),
        // Directory 10 loses `b` first: only `a` is left to walk.
        (&with_b, &[], 1),
        // A value that names an empty listing, and one that says "file", leave
        // no name of the directory to walk; so with a directory further down.
        (&all, &[supplied(10, InodeKind::Directory)], 3),
        (&all, &[supplied(10, InodeKind::RegularFile)], 3),
        (&all, &[supplied(12, InodeKind::Symlink)], 4),
        // A released file given an empty listing has no name either.
        (&all, &[supplied(5, InodeKind::Directory)], 5),
    ];
    for (edits, values, released) in cases {
        let input = update_input(
            &original,
            edits,
            values,
            &[],
            FilesystemResources::default(),
        );
        let resident = update_filesystem(
            &mut FilesystemObjects::new(&store, &mut TreeStore::new()),
            &input,
            None,
        );
        let (result, _, _) = backed(&store, &input, &mut Records::default(), true, None);
        let result = result.unwrap();
        assert_eq!(result.counters.release.released, released, "{values:?}");
        if let Ok(resident) = resident {
            assert_eq!((result.root, result.value), (resident.root, resident.value));
        }
    }
    // A root the records lost is refused, whatever the walk did with it.
    let input = update_input(&original, &with_b, &[], &[], FilesystemResources::default());
    let mut lost = Records {
        missing_kind: Some(ROOT),
        ..Default::default()
    };
    let (result, emitted, _) = backed(&store, &input, &mut lost, true, None);
    assert_eq!(
        result,
        Err(ContentError::InvalidRecord(
            "filesystem rebuilt root missing"
        ))
    );
    no_final(&emitted);
}

#[test]
fn a_value_may_change_the_kind_of_an_inode() {
    let directories = [directory(1, &[("a", 2), ("b", 3)])];
    let (store, original) = base(
        &directories,
        &[
            (1, InodeKind::Directory),
            (2, InodeKind::RegularFile),
            (3, InodeKind::Symlink),
        ],
    );
    let values =
        [(2, InodeKind::Symlink), (3, InodeKind::RegularFile)].map(|(serial, kind)| InodeUpdate {
            serial,
            value: typed(kind),
        });
    let input = update_input(&original, &[], &values, &[], FilesystemResources::default());
    let expected = update_filesystem(
        &mut FilesystemObjects::new(&store, &mut TreeStore::new()),
        &input,
        None,
    )
    .unwrap();
    let (result, _, _) = backed(&store, &input, &mut Records::default(), false, None);
    assert_eq!(result.unwrap().root, expected.root);
    assert_ne!(expected.root, original.root);
}

#[test]
fn new_inodes_whose_serials_do_not_follow_their_names_are_asked_for_in_serial_order() {
    // Three hundred files in ten folders, made one folder after the other in
    // turn: the serials of a folder's names are ten apart.
    let (store, original) = base(&[directory(1, &[])], &[(1, InodeKind::Directory)]);
    let (folders, files) = (10u64, 300u64);
    let first = 2 + folders;
    let mut edits = vec![DirectoryUpdate {
        parent: 1,
        changes: (0..folders)
            .map(|folder| (name_of(&format!("d{folder}")), Some(2 + folder)))
            .collect(),
    }];
    edits.extend((0..folders).map(|folder| {
        DirectoryUpdate {
            parent: 2 + folder,
            changes: (0..files / folders)
                .map(|row| {
                    (
                        name_of(&format!("f{row:03}")),
                        Some(first + row * folders + folder),
                    )
                })
                .collect(),
        }
    }));
    let new = (2..first + files).collect::<Vec<_>>();
    let values = new
        .iter()
        .map(|serial| InodeUpdate {
            serial: *serial,
            value: typed(if *serial < first {
                InodeKind::Directory
            } else {
                InodeKind::RegularFile
            }),
        })
        .collect::<Vec<_>>();
    let input = update_input(
        &original,
        &edits,
        &values,
        &new,
        FilesystemResources::default(),
    );
    let rows = Rows::of(&input);
    let mut records = Records::default();
    let actual = update_filesystem_streamed_backed(
        &mut FilesystemObjects::new(&store, &mut TreeStore::new()),
        &prepared(&rows),
        &mut records,
        None,
    )
    .unwrap();
    let expected = update_filesystem(
        &mut FilesystemObjects::new(&store, &mut TreeStore::new()),
        &input,
        None,
    )
    .unwrap();
    assert_eq!((actual.root, actual.value), (expected.root, expected.value));
    // One write for every 64 inodes, whatever the order of the names, and no
    // row is read before its write: they left the window in serial order.
    let inodes = folders + files;
    assert_eq!(records.row_jobs as u64, inodes.div_ceil(64));
    assert_eq!(records.wide_reads, 0);
    // The kinds are asked a classification window at a time, sorted.
    let asked = rows.value_windows.borrow();
    assert!(asked
        .iter()
        .all(|serials| serials.windows(2).all(|two| two[0] < two[1])));
    let kinds = asked.iter().map(Vec::len).sum::<usize>() as u64;
    assert_eq!(kinds, inodes, "once for each new name");
    assert!(asked.len() as u64 <= 2 * inodes.div_ceil(64));
}
