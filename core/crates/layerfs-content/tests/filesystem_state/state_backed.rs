//! Public serial-state construction through the existing neutral raw port.
use crate::support;
use layerfs_content::filesystem::construction::input::RowSource;
use layerfs_content::filesystem::construction::operation::update_filesystem_streamed_backed_counted;
use layerfs_content::filesystem::construction::statistics::{
    logical_size_and_directories, LENGTH_WINDOW,
};
use layerfs_content::filesystem::{
    build_filesystem, build_filesystem_streamed_backed, scope_for_seed, update_filesystem,
    update_filesystem_streamed_backed, DirectoryChangeLookup, DirectoryChangeSource,
    DirectoryHeader, DirectoryHeaderSource, DirectoryUpdate, FilesystemInput, FilesystemObjects,
    FilesystemResources, FilesystemResult, FilesystemRootId, InodeRowSource, InodeUpdate, PathName,
    SerialRowSource, StreamedFilesystemInput, StreamedRowSource,
};
use layerfs_content::object::inode_leaf::{InodeKind, InodeValue};
use layerfs_content::{
    ContentError, ContentResult, EditRecordApply, EditRecordChange, EditRecordExpected,
    EditRecordKey, IndexedEditBacking, ObjectId, ObjectRole,
};
use std::cell::Cell;
use std::collections::BTreeMap;
use support::filesystem::{name_of, synthetic, value, Session, TreeReader, TreeStore};

const CONTEXT: u32 = 0x4653_0000;
const PARENT: u32 = CONTEXT + 1;
const ROOT: u32 = CONTEXT + 2;
const COUNT: u32 = CONTEXT + 3;
const ROW: u32 = CONTEXT + 5;
const LENGTHS: u32 = CONTEXT + 0x30;
const PROVISIONAL: u32 = CONTEXT + 0x31;
const CERTIFIED: u32 = CONTEXT + 0x32;
#[derive(Default)]
struct Records {
    values: BTreeMap<EditRecordKey, Vec<u8>>,
    retire: bool,
    calls: usize,
    after_failure: usize,
    terminal: bool,
    fail_apply: Option<u32>,
    fail_get: Option<u32>,
    refuse_apply: Option<u32>,
    corrupt_root: bool,
    missing_root: bool,
    missing_count: bool,
    /// The first rebuilt root is lost before the pass that reads them back.
    lose_root: bool,
    root_reads: usize,
    root_pages: usize,
    fail_count_read: Option<usize>,
    count_reads: usize,
    maximum_job: usize,
    binding_pages: [usize; 2],
    binding_writes: [usize; 2],
    spare_binding_capacity: bool,
    original: Option<Vec<EditRecordChange>>,
}
impl Records {
    fn enter(&mut self) -> ContentResult<()> {
        if self.terminal {
            self.after_failure += 1;
            return Err(ContentError::ProviderFailure {
                what: "fixture terminal",
            });
        }
        self.calls += 1;
        Ok(())
    }
    fn fail(&mut self) -> ContentError {
        self.terminal = true;
        ContentError::ProviderFailure {
            what: "original filesystem record refusal",
        }
    }
}
impl IndexedEditBacking for Records {
    fn release_kinds(&mut self, first: u32, last: u32) -> ContentResult<()> {
        if self.retire {
            self.enter()?;
            self.values
                .retain(|key, _| !(first..=last).contains(&key.kind));
        }
        Ok(())
    }
    fn get(&mut self, key: EditRecordKey) -> ContentResult<Option<Vec<u8>>> {
        self.enter()?;
        if self.fail_get == Some(key.kind) {
            return Err(self.fail());
        }
        if key.kind == ROOT {
            self.root_reads += 1;
        }
        if key.kind == COUNT {
            self.count_reads += 1;
            if self.fail_count_read == Some(self.count_reads) {
                return Err(self.fail());
            }
            if self.missing_count {
                return Ok(None);
            }
        }
        if self.missing_root && key.kind == ROOT {
            return Ok(None);
        }
        if self.corrupt_root && key.kind == ROOT && self.values.contains_key(&key) {
            return Ok(Some(vec![255]));
        }
        Ok(self.values.get(&key).map(|value| {
            let mut value = value.clone();
            if self.spare_binding_capacity && matches!(key.kind, PROVISIONAL | CERTIFIED) {
                value.reserve(70_000);
            }
            value
        }))
    }
    fn entries_after(
        &mut self,
        kind: u32,
        after: Option<[u8; 32]>,
    ) -> ContentResult<Option<layerfs_content::IndexedRecordPage>> {
        match kind {
            PROVISIONAL | CERTIFIED if self.spare_binding_capacity => return Ok(None),
            PROVISIONAL | CERTIFIED | ROW | ROOT => self.enter()?,
            _ => return Ok(None),
        }
        match kind {
            PROVISIONAL => self.binding_pages[0] += 1,
            CERTIFIED => self.binding_pages[1] += 1,
            ROOT => {
                self.root_pages += 1;
                if self.lose_root {
                    let lost = self.values.keys().find(|key| key.kind == ROOT).copied();
                    self.values.remove(&lost.expect("a rebuilt root"));
                }
            }
            _ => {}
        }
        let mut bytes = 0;
        let mut page = Vec::new();
        for (key, value) in &self.values {
            if key.kind == kind && after.is_none_or(|after| key.key > after) {
                if page.len() == 64 || bytes + value.len() > 65_536 {
                    return Ok(Some((page, false)));
                }
                bytes += value.len();
                page.push((key.key, value.clone()));
            }
        }
        let ended = page.len() < 64;
        Ok(Some((page, ended)))
    }

    fn apply(&mut self, changes: Vec<EditRecordChange>) -> ContentResult<EditRecordApply> {
        self.enter()?;
        assert!(changes.windows(2).all(|p| p[0].key < p[1].key));
        // Serial state and reference rows, plus the validation's topology
        // evidence in its own reserved kinds.
        assert!(changes
            .iter()
            .all(|c| (CONTEXT..=CONTEXT + 9).contains(&c.key.kind)
                || (CONTEXT + 0x20..=LENGTHS).contains(&c.key.kind)
                || matches!(c.key.kind, PROVISIONAL | CERTIFIED)));
        let bytes = changes.capacity() * std::mem::size_of::<EditRecordChange>()
            + changes
                .iter()
                .map(|change| {
                    let old = match &change.expected {
                        EditRecordExpected::Missing => 0,
                        EditRecordExpected::ExactBytes(bytes) => bytes.capacity(),
                    };
                    old + change.value.as_ref().map_or(0, Vec::capacity)
                })
                .sum::<usize>();
        assert!(bytes <= 65_536);
        self.maximum_job = self.maximum_job.max(bytes);
        if let Some(index) = changes.first().and_then(|change| match change.key.kind {
            PROVISIONAL => Some(0),
            CERTIFIED => Some(1),
            _ => None,
        }) {
            self.binding_writes[index] += 1;
        }
        if changes.iter().any(|c| Some(c.key.kind) == self.fail_apply) {
            self.original = Some(changes);
            return Err(self.fail());
        }
        for (index, change) in changes.iter().enumerate() {
            let actual = self.values.get(&change.key);
            let valid = match (&change.expected, actual) {
                (EditRecordExpected::Missing, None) => true,
                (EditRecordExpected::ExactBytes(expected), Some(actual)) => expected == actual,
                _ => false,
            };
            if !valid || self.refuse_apply == Some(change.key.kind) {
                let result = EditRecordApply::NotApplied {
                    index,
                    key: change.key,
                    actual: actual.cloned(),
                };
                self.original = Some(changes);
                self.terminal = true;
                return Ok(result);
            }
        }
        for change in changes {
            if let Some(value) = change.value {
                self.values.insert(change.key, value);
            } else {
                self.values.remove(&change.key);
            }
        }
        Ok(EditRecordApply::Applied)
    }
    fn keys_after(&mut self, kind: u32, after: Option<[u8; 32]>) -> ContentResult<Vec<[u8; 32]>> {
        self.enter()?;
        // The rooted proof enumerates the placements classification sealed; the
        // destructive release FIFO always asks from the start.
        assert!(
            kind == CONTEXT + 0x20 || (kind == CONTEXT + 7 && after.is_none()),
            "rows and roots are paged"
        );
        Ok(self
            .values
            .keys()
            .filter(|key| key.kind == kind && after.is_none_or(|after| key.key > after))
            .take(64)
            .map(|key| key.key)
            .collect())
    }
}
struct Headers<'a>(std::slice::Iter<'a, DirectoryUpdate>);
impl DirectoryHeaderSource for Headers<'_> {
    fn next_row(&mut self) -> ContentResult<Option<DirectoryHeader>> {
        Ok(self.0.next().map(|row| DirectoryHeader {
            parent: row.parent,
            change_rows: row.changes.len() as u64,
        }))
    }
}
struct Changes<'a>(std::slice::Iter<'a, (PathName, Option<u64>)>);
impl DirectoryChangeSource for Changes<'_> {
    fn next_row(&mut self) -> ContentResult<Option<(PathName, Option<u64>)>> {
        Ok(self.0.next().cloned())
    }
}
/// The rows, and how many names were asked for one at a time.
struct Rows<'a>(&'a FilesystemInput<'a>, Cell<usize>);
impl<'a> Rows<'a> {
    fn of(input: &'a FilesystemInput<'a>) -> Self {
        Self(input, Cell::new(0))
    }
}
impl StreamedRowSource for Rows<'_> {
    fn directory_rows(&self) -> usize {
        self.0.directories.len()
    }
    fn inode_rows(&self) -> usize {
        self.0.inodes.len()
    }
    fn new_rows(&self) -> usize {
        self.0.new_inodes.len()
    }
    fn directory_headers(&self) -> ContentResult<Box<dyn DirectoryHeaderSource + '_>> {
        Ok(Box::new(Headers(self.0.directories.iter())))
    }
    fn directory_header(&self, parent: u64) -> ContentResult<Option<DirectoryHeader>> {
        Ok(self
            .0
            .directories
            .iter()
            .find(|row| row.parent == parent)
            .map(|row| DirectoryHeader {
                parent,
                change_rows: row.changes.len() as u64,
            }))
    }
    fn directory_changes(&self, parent: u64) -> ContentResult<Box<dyn DirectoryChangeSource + '_>> {
        let row = self
            .0
            .directories
            .iter()
            .find(|row| row.parent == parent)
            .expect("sealed header");
        Ok(Box::new(Changes(row.changes.iter())))
    }
    fn directory_change(
        &self,
        parent: u64,
        name: &PathName,
    ) -> ContentResult<DirectoryChangeLookup> {
        self.1.set(self.1.get() + 1);
        Ok(self
            .0
            .directories
            .iter()
            .find(|row| row.parent == parent)
            .and_then(|row| row.changes.iter().find(|(key, _)| key == name))
            .map_or(DirectoryChangeLookup::Unchanged, |(_, binding)| {
                binding.map_or(DirectoryChangeLookup::Removed, DirectoryChangeLookup::Bound)
            }))
    }
    fn inodes(&self) -> ContentResult<Box<dyn InodeRowSource + '_>> {
        self.0.inodes()
    }
    fn new_inodes(&self) -> ContentResult<Box<dyn SerialRowSource + '_>> {
        self.0.new_inodes()
    }
    fn value_for(&self, serial: u64) -> ContentResult<Option<InodeValue>> {
        self.0.value_for(serial)
    }
    fn new_position(&self, serial: u64) -> ContentResult<Option<usize>> {
        self.0.new_position(serial)
    }
}
fn prepared<'a>(rows: &'a Rows<'a>) -> StreamedFilesystemInput<'a> {
    StreamedFilesystemInput {
        base: rows.0.base,
        scope: rows.0.scope,
        root_serial: rows.0.root_serial,
        resources: rows.0.resources,
        rows,
    }
}
struct Fixture {
    directories: Vec<DirectoryUpdate>,
    inodes: Vec<InodeUpdate>,
    new: Vec<u64>,
}
impl Fixture {
    fn input(&self, resources: FilesystemResources) -> FilesystemInput<'_> {
        FilesystemInput {
            base: None,
            scope: scope_for_seed([53; 32]),
            root_serial: 1,
            directories: &self.directories,
            inodes: &self.inodes,
            new_inodes: &self.new,
            resources,
        }
    }
}
fn typed(kind: InodeKind) -> InodeValue {
    value(kind, synthetic("content"), synthetic("metadata"))
}
fn directory_fixture(count: usize, dropped: bool) -> Fixture {
    let root = DirectoryUpdate {
        parent: 1,
        changes: (0..count)
            .map(|index| (name_of(&format!("d{index:05}")), Some(index as u64 + 2)))
            .collect(),
    };
    let mut directories = vec![root];
    directories.extend((2..count as u64 + 2).map(|parent| DirectoryUpdate {
        parent,
        changes: Vec::new(),
    }));
    if dropped {
        directories.push(DirectoryUpdate {
            parent: count as u64 + 2,
            changes: Vec::new(),
        });
    }
    let last = count as u64 + 1 + u64::from(dropped);
    Fixture {
        directories,
        inodes: (1..=last)
            .map(|serial| InodeUpdate {
                serial,
                value: typed(InodeKind::Directory),
            })
            .collect(),
        new: (1..=last).collect(),
    }
}
fn file_fixture(count: usize, alias: bool) -> Fixture {
    let mut changes = (0..count)
        .map(|index| (name_of(&format!("f{index:05}")), Some(index as u64 + 2)))
        .collect::<Vec<_>>();
    if alias {
        changes.push((name_of("zz-alias"), Some(2)));
    }
    Fixture {
        directories: vec![DirectoryUpdate { parent: 1, changes }],
        inodes: (1..=count as u64 + 1)
            .map(|serial| InodeUpdate {
                serial,
                value: typed(if serial == 1 {
                    InodeKind::Directory
                } else {
                    InodeKind::RegularFile
                }),
            })
            .collect(),
        new: (1..=count as u64 + 1).collect(),
    }
}
fn build(
    fixture: &Fixture,
    resources: FilesystemResources,
    records: &mut Records,
    sink: &mut TreeStore,
) -> ContentResult<FilesystemResult> {
    let input = fixture.input(resources);
    let rows = Rows::of(&input);
    build_filesystem_streamed_backed(
        &mut FilesystemObjects::new(&TreeStore::new(), sink),
        &prepared(&rows),
        records,
        None,
    )
}

#[test]
fn backed_new_parent_membership_exceeds_only_the_old_map_allowance_and_drops_empty_parent() {
    let fixture = directory_fixture(33, true);
    let resources = FilesystemResources {
        ordering_bytes: 16 * 1024,
        ..Default::default()
    };
    let mut records = Records::default();
    let mut sink = TreeStore::new();
    let result = build(&fixture, resources, &mut records, &mut sink).unwrap();
    assert!(records.maximum_job <= 65_536);
    assert_eq!(result.counters.references.final_values, 34);
    let read = TreeReader::new(&sink, result.root).unwrap();
    assert_eq!(
        read.resolve_child(1, &name_of("d00032")).unwrap().serial,
        34
    );
    assert_eq!(read.resolve_inode(34).unwrap().value.namespace_ref_count, 1);
    assert_eq!(read.resolve_inode(35), Err(ContentError::PathNotFound));
    let mut resident = TreeStore::new();
    assert!(matches!(
        build_filesystem(
            &mut FilesystemObjects::new(&TreeStore::new(), &mut resident),
            &fixture.input(resources),
            None
        ),
        Err(ContentError::ObjectLimitExceeded {
            limit: 16,
            actual: 17
        })
    ));
    let expected = build_filesystem(
        &mut FilesystemObjects::new(&TreeStore::new(), &mut resident),
        &fixture.input(FilesystemResources::default()),
        None,
    )
    .unwrap();
    assert_eq!((result.root, result.value), (expected.root, expected.value));
    assert_eq!(records.after_failure, 0);
}

#[test]
fn backed_initial_counts_and_streamed_final_rows_preserve_real_alias_counts() {
    let fixture = file_fixture(257, true);
    let mut records = Records::default();
    let mut sink = TreeStore::new();
    let result = build(
        &fixture,
        FilesystemResources::default(),
        &mut records,
        &mut sink,
    )
    .unwrap();
    let read = TreeReader::new(&sink, result.root).unwrap();
    assert_eq!(
        read.resolve_child(1, &name_of("zz-alias")).unwrap().serial,
        2
    );
    assert_eq!(read.resolve_inode(2).unwrap().value.namespace_ref_count, 2);
    assert_eq!(
        read.resolve_inode(258).unwrap().value.namespace_ref_count,
        1
    );
    assert_eq!(read.resolve_inode(1).unwrap().value.namespace_ref_count, 0);
    let mut resident = TreeStore::new();
    let expected = build_filesystem(
        &mut FilesystemObjects::new(&TreeStore::new(), &mut resident),
        &fixture.input(FilesystemResources::default()),
        None,
    )
    .unwrap();
    assert_eq!((result.root, result.value), (expected.root, expected.value));
    // R4: the classification window is a route property - one window of 64
    // rows with a backing, the whole input (one header and 258 bound names)
    // without one. Every other counter is the same on both routes.
    assert_eq!(result.counters.validation.peak_window_rows, 64);
    assert_eq!(expected.counters.validation.peak_window_rows, 259);
    let mut counters = result.counters;
    counters.validation.peak_window_rows = expected.counters.validation.peak_window_rows;
    assert_eq!(counters, expected.counters);
}

#[test]
fn exact_context_marker_refuses_reuse_before_new_effects_and_retains_original_batch() {
    let fixture = file_fixture(2, false);
    let mut records = Records::default();
    let mut first = TreeStore::new();
    build(
        &fixture,
        FilesystemResources::default(),
        &mut records,
        &mut first,
    )
    .unwrap();
    let marker = records
        .values
        .iter()
        .find(|(key, _)| key.kind == CONTEXT)
        .unwrap()
        .1;
    assert_eq!(marker.len(), 106);
    assert_eq!(&marker[..2], &[1, 0]);
    assert_eq!(&marker[2..34], &[0; 32]);
    assert_eq!(
        &marker[34..66],
        scope_for_seed([53; 32]).object().as_bytes()
    );
    assert_eq!(
        &marker[66..98],
        layerfs_content::filesystem::profile_id().as_bytes()
    );
    assert_eq!(&marker[98..], &1u64.to_be_bytes());
    let retained = records.values.clone();
    let mut second = TreeStore::new();
    assert_eq!(
        build(
            &fixture,
            FilesystemResources::default(),
            &mut records,
            &mut second
        ),
        Err(ContentError::ProviderFailure {
            what: "filesystem backing precondition"
        })
    );
    assert_eq!(records.values, retained);
    assert!(second.is_empty());
    assert_eq!(records.original.as_ref().unwrap().len(), 1);
    assert_eq!(records.original.as_ref().unwrap()[0].key.kind, CONTEXT);
    assert_eq!(records.after_failure, 0);
}

#[test]
fn original_parent_count_and_post_accept_root_failures_stop_without_another_job() {
    // The parents' records are written only when a new one is left out.
    for (kind, left_out) in [(PARENT, true), (COUNT, false), (ROOT, false)] {
        let fixture = directory_fixture(2, left_out);
        let mut records = Records {
            fail_apply: Some(kind),
            ..Default::default()
        };
        let mut sink = TreeStore::new();
        assert_eq!(
            build(
                &fixture,
                FilesystemResources::default(),
                &mut records,
                &mut sink
            ),
            Err(ContentError::ProviderFailure {
                what: "original filesystem record refusal"
            })
        );
        assert_eq!(records.after_failure, 0);
        assert!(records
            .original
            .as_ref()
            .unwrap()
            .iter()
            .any(|c| c.key.kind == kind));
        assert!(!sink
            .order()
            .iter()
            .any(|(_, role)| *role == ObjectRole::FilesystemRoot));
        if kind == ROOT {
            assert!(
                !sink.is_empty(),
                "accepted directory stays in consumer custody"
            );
        } else {
            assert!(sink.is_empty());
        }
    }
}

#[test]
fn atomic_not_applied_and_malformed_root_are_refusals_not_fallbacks() {
    let fixture = directory_fixture(2, false);
    let mut refused = Records {
        refuse_apply: Some(COUNT),
        ..Default::default()
    };
    let mut sink = TreeStore::new();
    assert_eq!(
        build(
            &fixture,
            FilesystemResources::default(),
            &mut refused,
            &mut sink
        ),
        Err(ContentError::ProviderFailure {
            what: "filesystem backing precondition"
        })
    );
    assert!(!refused.values.keys().any(|key| key.kind == COUNT));
    assert_eq!(refused.after_failure, 0);
    let mut malformed = Records {
        corrupt_root: true,
        ..Default::default()
    };
    let mut sink = TreeStore::new();
    assert_eq!(
        build(
            &fixture,
            FilesystemResources::default(),
            &mut malformed,
            &mut sink
        ),
        Err(ContentError::InvalidRecord("filesystem rebuilt root state"))
    );
    assert!(!sink
        .order()
        .iter()
        .any(|(_, role)| *role == ObjectRole::FilesystemRoot));
}

#[test]
fn missing_declared_count_or_directory_root_never_uses_a_default_or_supplied_draft_root() {
    let fixture = directory_fixture(2, false);
    for (count, error) in [
        (
            true,
            ContentError::InvalidRecord("filesystem count missing"),
        ),
        (
            false,
            ContentError::InvalidRecord("filesystem rebuilt root missing"),
        ),
    ] {
        let mut records = Records {
            missing_count: count,
            missing_root: !count,
            ..Default::default()
        };
        let mut sink = TreeStore::new();
        assert_eq!(
            build(
                &fixture,
                FilesystemResources::default(),
                &mut records,
                &mut sink
            ),
            Err(error)
        );
        assert!(!sink
            .order()
            .iter()
            .any(|(_, role)| *role == ObjectRole::FilesystemRoot));
    }
}

#[test]
fn stale_serial_state_refuses_its_missing_guard_and_file_editor_kinds_remain_separate() {
    let fixture = file_fixture(2, false);
    let mut key = [0; 32];
    key[24..].copy_from_slice(&2u64.to_be_bytes());
    let mut records = Records::default();
    records
        .values
        .insert(EditRecordKey { kind: 1, key }, vec![7]);
    let mut sink = TreeStore::new();
    build(
        &fixture,
        FilesystemResources::default(),
        &mut records,
        &mut sink,
    )
    .unwrap();
    assert_eq!(
        records.values.get(&EditRecordKey { kind: 1, key }),
        Some(&vec![7])
    );
    let mut stale = Records::default();
    let mut value = vec![1];
    value.extend_from_slice(&999u64.to_be_bytes());
    stale
        .values
        .insert(EditRecordKey { kind: COUNT, key }, value.clone());
    let mut sink = TreeStore::new();
    assert_eq!(
        build(
            &fixture,
            FilesystemResources::default(),
            &mut stale,
            &mut sink
        ),
        Err(ContentError::ProviderFailure {
            what: "filesystem backing precondition"
        })
    );
    assert_eq!(
        stale.values.get(&EditRecordKey { kind: COUNT, key }),
        Some(&value)
    );
    assert!(sink.is_empty());
    assert_eq!(stale.after_failure, 0);
}

#[test]
fn late_initial_count_read_failure_keeps_accepted_inode_pages_and_no_final_root() {
    let fixture = file_fixture(257, false);
    let mut records = Records {
        // A second complete inode page makes the first one final/accepted;
        // the unfinished sibling remains private when this later read fails.
        fail_count_read: Some(257 + 230),
        ..Default::default()
    };
    let mut sink = TreeStore::new();
    assert_eq!(
        build(
            &fixture,
            FilesystemResources::default(),
            &mut records,
            &mut sink
        ),
        Err(ContentError::ProviderFailure {
            what: "original filesystem record refusal"
        })
    );
    assert_eq!(records.after_failure, 0);
    assert!(sink
        .order()
        .iter()
        .any(|(_, role)| *role == ObjectRole::InodeLeaf));
    assert!(!sink
        .order()
        .iter()
        .any(|(_, role)| *role == ObjectRole::FilesystemRoot));
}

#[test]
fn backed_update_consumes_rebuilt_roots_in_order_before_values_and_matches_move_alias_result() {
    let mut session = Session::new(1).unwrap();
    let dir = session.allocate();
    let file = session.allocate();
    session
        .apply(
            &[
                DirectoryUpdate {
                    parent: 1,
                    changes: vec![(name_of("dir"), Some(dir)), (name_of("file"), Some(file))],
                },
                DirectoryUpdate {
                    parent: dir,
                    changes: Vec::new(),
                },
            ],
            &[
                InodeUpdate {
                    serial: dir,
                    value: typed(InodeKind::Directory),
                },
                InodeUpdate {
                    serial: file,
                    value: typed(InodeKind::RegularFile),
                },
            ],
            &[dir, file],
        )
        .unwrap();
    let directories = [
        DirectoryUpdate {
            parent: 1,
            changes: vec![
                (name_of("dir"), None),
                (name_of("file"), None),
                (name_of("linked"), Some(file)),
                (name_of("moved"), Some(dir)),
            ],
        },
        DirectoryUpdate {
            parent: dir,
            changes: vec![(name_of("inner"), Some(file))],
        },
    ];
    let input = FilesystemInput {
        base: Some(FilesystemRootId(session.root)),
        scope: session.scope,
        root_serial: 1,
        resources: FilesystemResources {
            base_read_batch: 1,
            ..Default::default()
        },
        directories: &directories,
        inodes: &[],
        new_inodes: &[],
    };
    let rows = Rows::of(&input);
    let mut records = Records {
        retire: true,
        ..Default::default()
    };
    let mut emitted = TreeStore::new();
    let actual = update_filesystem_streamed_backed(
        &mut FilesystemObjects::new(&session.store, &mut emitted),
        &prepared(&rows),
        &mut records,
        None,
    )
    .unwrap();
    let mut resident = TreeStore::new();
    let expected = update_filesystem(
        &mut FilesystemObjects::new(&session.store, &mut resident),
        &input,
        None,
    )
    .unwrap();
    assert_eq!((actual.root, actual.value), (expected.root, expected.value));
    session.store.absorb(&emitted);
    let read = TreeReader::new(&session.store, actual.root).unwrap();
    assert_eq!(
        read.resolve_child(1, &name_of("moved")).unwrap().serial,
        dir
    );
    assert_eq!(
        read.resolve_child(dir, &name_of("inner")).unwrap().serial,
        file
    );
    assert_eq!(
        read.resolve_inode(file).unwrap().value.namespace_ref_count,
        2
    );
    assert!(records.values.keys().all(|key| key.kind == CONTEXT));
    let marker = records
        .values
        .iter()
        .find(|(key, _)| key.kind == CONTEXT)
        .unwrap()
        .1;
    assert_eq!(&marker[..2], &[1, 1]);
    assert_eq!(&marker[2..34], session.root.as_bytes());
}

#[test]
fn a_backed_update_checks_each_name_once_and_asks_no_file_for_a_root() {
    let mut session = Session::new(1).unwrap();
    let dir = session.allocate();
    let folder = InodeUpdate {
        serial: dir,
        value: typed(InodeKind::Directory),
    };
    session
        .apply(
            &[
                DirectoryUpdate {
                    parent: 1,
                    changes: vec![(name_of("dir"), Some(dir))],
                },
                DirectoryUpdate {
                    parent: dir,
                    changes: Vec::new(),
                },
            ],
            &[folder],
            &[dir],
        )
        .unwrap();
    let new: Vec<u64> = (0..5).map(|_| session.allocate()).collect();
    let directories = [
        DirectoryUpdate {
            parent: 1,
            changes: vec![(name_of("a"), Some(new[0])), (name_of("b"), Some(new[1]))],
        },
        DirectoryUpdate {
            parent: dir,
            changes: vec![
                (name_of("c"), Some(new[2])),
                (name_of("d"), Some(new[3])),
                (name_of("e"), Some(new[4])),
            ],
        },
    ];
    let mut inodes = vec![folder];
    inodes.extend(new.iter().map(|serial| InodeUpdate {
        serial: *serial,
        value: typed(InodeKind::RegularFile),
    }));
    let input = FilesystemInput {
        base: Some(FilesystemRootId(session.root)),
        scope: session.scope,
        root_serial: 1,
        resources: FilesystemResources::default(),
        directories: &directories,
        inodes: &inodes,
        new_inodes: &new,
    };
    let rows = Rows::of(&input);
    let mut records = Records::default();
    let mut emitted = TreeStore::new();
    let actual = update_filesystem_streamed_backed(
        &mut FilesystemObjects::new(&session.store, &mut emitted),
        &prepared(&rows),
        &mut records,
        None,
    )
    .unwrap();
    let expected = update_filesystem(
        &mut FilesystemObjects::new(&session.store, &mut TreeStore::new()),
        &input,
        None,
    )
    .unwrap();
    assert_eq!((actual.root, actual.value), (expected.root, expected.value));
    assert_eq!(rows.1.get(), new.len());
    // The final rows read both rebuilt roots as one page, and none by itself.
    assert_eq!((records.root_pages, records.root_reads), (1, 0));
    // Only the five new files changed a binding.
    let rows = records.values.keys().filter(|key| key.kind == ROW).count();
    assert_eq!(rows, new.len());
}

#[test]
fn a_lost_rebuilt_root_cannot_be_replaced_by_a_supplied_directory_value() {
    let mut session = Session::new(1).unwrap();
    let file = session.allocate();
    session
        .apply(
            &[DirectoryUpdate {
                parent: 1,
                changes: vec![(name_of("file"), Some(file))],
            }],
            &[InodeUpdate {
                serial: file,
                value: typed(InodeKind::RegularFile),
            }],
            &[file],
        )
        .unwrap();
    let original = TreeReader::new(&session.store, FilesystemRootId(session.root))
        .unwrap()
        .resolve_inode(1)
        .unwrap()
        .value;
    let inodes = [InodeUpdate {
        serial: 1,
        value: original,
    }];
    let directories = [DirectoryUpdate {
        parent: 1,
        changes: vec![(name_of("linked"), Some(file))],
    }];
    let input = FilesystemInput {
        base: Some(FilesystemRootId(session.root)),
        scope: session.scope,
        root_serial: 1,
        resources: FilesystemResources::default(),
        directories: &directories,
        inodes: &inodes,
        new_inodes: &[],
    };
    let rows = Rows::of(&input);
    let mut records = Records {
        lose_root: true,
        ..Default::default()
    };
    let mut sink = TreeStore::new();
    assert_eq!(
        update_filesystem_streamed_backed(
            &mut FilesystemObjects::new(&session.store, &mut sink),
            &prepared(&rows),
            &mut records,
            None,
        ),
        Err(ContentError::InvalidRecord(
            "filesystem rebuilt root missing"
        ))
    );
    assert_eq!(records.root_pages, 1);
    assert_eq!(records.after_failure, 0);
    assert!(
        sink.order()
            .iter()
            .any(|(_, role)| *role == ObjectRole::DirectoryLeaf),
        "accepted rebuilt directory remains in consumer custody"
    );
    assert!(!sink
        .order()
        .iter()
        .any(|(_, role)| *role == ObjectRole::FilesystemRoot));

    // No directory header means a legitimate supplied metadata/value update;
    // its existing authenticated content root is retained without a ROOT slot.
    let metadata = FilesystemInput {
        directories: &[],
        ..input
    };
    let rows = Rows::of(&metadata);
    let mut records = Records::default();
    let mut sink = TreeStore::new();
    let unchanged = update_filesystem_streamed_backed(
        &mut FilesystemObjects::new(&session.store, &mut sink),
        &prepared(&rows),
        &mut records,
        None,
    )
    .unwrap();
    assert_eq!(unchanged.root.0, session.root);
}

#[test]
fn canonical_logical_transitions_match_root_diff_across_the_length_window() {
    let count = LENGTH_WINDOW / 2 + 1;
    let fixture = file_fixture(count, true);
    let mut store = TreeStore::new();
    let base = build(
        &fixture,
        FilesystemResources::default(),
        &mut Records::default(),
        &mut store,
    )
    .unwrap()
    .root;
    // Remove one alias, update all other roots, and introduce a fresh file.
    // The signed count for the former hardlink must use its actual old count.
    let fresh = count as u64 + 2;
    let directories = [DirectoryUpdate {
        parent: 1,
        changes: vec![
            (name_of("zz-alias"), None),
            (name_of("zz-new"), Some(fresh)),
        ],
    }];
    let new_root = synthetic("changed payload");
    let inodes = (2..=fresh)
        .map(|serial| InodeUpdate {
            serial,
            value: value(InodeKind::RegularFile, new_root, synthetic("metadata")),
        })
        .collect::<Vec<_>>();
    let input = FilesystemInput {
        base: Some(base),
        directories: &directories,
        inodes: &inodes,
        new_inodes: &[fresh],
        ..fixture.input(FilesystemResources::default())
    };
    let rows = Rows::of(&input);
    let mut records = Records {
        spare_binding_capacity: true,
        ..Records::default()
    };
    let mut emitted = TreeStore::new();
    let (built, mut changes) = update_filesystem_streamed_backed_counted(
        &mut FilesystemObjects::new(&store, &mut emitted),
        &prepared(&rows),
        &mut records,
    )
    .unwrap();
    assert!(changes.matches(base, built.root));
    assert!(!changes.matches(built.root, base));
    assert_eq!(
        records
            .values
            .keys()
            .filter(|key| key.kind == LENGTHS)
            .count(),
        1
    );
    store.absorb(&emitted);
    let plan = changes.take_bindings().unwrap();
    let mut staged_bindings = Vec::new();
    plan.visit(&mut records, &mut |child, parent, name| {
        staged_bindings.push((parent, name.clone(), child));
        Ok(())
    })
    .unwrap();
    assert_eq!(staged_bindings, [(1, name_of("zz-new"), fresh)]);
    let lengths = |ids: &[ObjectId]| -> Vec<u64> {
        ids.iter()
            .map(|id| if *id == new_root { 7 } else { 3 })
            .collect()
    };
    let mut lookup_windows = Vec::new();
    let known = (count as u64 + 1) * 3;
    let (logical, directories) = changes
        .count(&mut records, known, &mut |ids| {
            lookup_windows.push(ids.to_vec());
            Ok(lengths(ids))
        })
        .unwrap();
    assert_eq!(logical, (count as u64 + 1) * 7);
    assert_eq!(
        lookup_windows.iter().map(Vec::len).collect::<Vec<_>>(),
        [LENGTH_WINDOW, 3]
    );
    let mut ordinary_directories = layerfs_content::compare::ChangedDirectories::default();
    let mut ordinary_windows = Vec::new();
    let ordinary = logical_size_and_directories(
        &store,
        base,
        built.root,
        known,
        &mut |ids| {
            ordinary_windows.push(ids.to_vec());
            Ok(lengths(ids))
        },
        Some(&mut ordinary_directories),
    )
    .unwrap();
    assert_eq!(logical, ordinary);
    assert_eq!(directories, ordinary_directories);
    assert_eq!(lookup_windows, ordinary_windows);

    // The first backing refusal is returned before any file length demand.
    let mut records = Records::default();
    let (_, changes) = update_filesystem_streamed_backed_counted(
        &mut FilesystemObjects::new(&store, &mut TreeStore::new()),
        &prepared(&rows),
        &mut records,
    )
    .unwrap();
    records.fail_get = Some(LENGTHS);
    assert_eq!(
        changes.count(&mut records, known, &mut |_| panic!(
            "lengths after backing failure"
        )),
        Err(ContentError::ProviderFailure {
            what: "original filesystem record refusal"
        })
    );
    assert_eq!(records.after_failure, 0);
}

#[test]
fn canonical_logical_transitions_count_dropped_descendants_and_skip_unchanged_values() {
    let mut session = Session::new(1).unwrap();
    let directory = session.allocate();
    let detached = session.allocate();
    let kept = session.allocate();
    session
        .apply(
            &[
                DirectoryUpdate {
                    parent: 1,
                    changes: vec![
                        (name_of("dir"), Some(directory)),
                        (name_of("kept"), Some(kept)),
                    ],
                },
                DirectoryUpdate {
                    parent: directory,
                    changes: vec![(name_of("file"), Some(detached))],
                },
            ],
            &[
                InodeUpdate {
                    serial: directory,
                    value: typed(InodeKind::Directory),
                },
                InodeUpdate {
                    serial: detached,
                    value: typed(InodeKind::RegularFile),
                },
                InodeUpdate {
                    serial: kept,
                    value: typed(InodeKind::RegularFile),
                },
            ],
            &[directory, detached, kept],
        )
        .unwrap();
    let before = FilesystemRootId(session.root);
    let input = FilesystemInput {
        base: Some(before),
        scope: session.scope,
        root_serial: 1,
        directories: &[DirectoryUpdate {
            parent: 1,
            changes: vec![(name_of("dir"), None)],
        }],
        inodes: &[InodeUpdate {
            serial: kept,
            value: typed(InodeKind::RegularFile),
        }],
        new_inodes: &[],
        resources: FilesystemResources::default(),
    };
    let mut records = Records::default();
    let mut emitted = TreeStore::new();
    let (built, changes) = update_filesystem_streamed_backed_counted(
        &mut FilesystemObjects::new(&session.store, &mut emitted),
        &prepared(&Rows::of(&input)),
        &mut records,
    )
    .unwrap();
    session.store.absorb(&emitted);
    let mut hits = 0;
    let (logical, directories) = changes
        .count(&mut records, 14, &mut |roots| {
            hits += 1;
            assert_eq!(roots, &[synthetic("content")]);
            Ok(vec![7])
        })
        .unwrap();
    assert_eq!((logical, hits), (7, 1));
    let mut ordinary = layerfs_content::compare::ChangedDirectories::default();
    assert_eq!(
        logical_size_and_directories(
            &session.store,
            before,
            built.root,
            14,
            &mut |_| Ok(vec![7]),
            Some(&mut ordinary),
        )
        .unwrap(),
        logical
    );
    assert_eq!(directories, ordinary);
}

#[test]
fn certified_bindings_match_canonical_order_inside_a_large_directory() {
    use layerfs_content::compare::new_bindings;
    use layerfs_content::filesystem::tree::entries::TreeTable;
    let mut session = Session::new(1).unwrap();
    let child = session.allocate();
    session
        .apply(
            &[DirectoryUpdate {
                parent: 1,
                changes: vec![(name_of("seed"), Some(child))],
            }],
            &[InodeUpdate {
                serial: child,
                value: typed(InodeKind::RegularFile),
            }],
            &[child],
        )
        .unwrap();
    let before = FilesystemRootId(session.root);
    let directories = [DirectoryUpdate {
        parent: 1,
        changes: (0..4_106)
            .map(|i| (name_of(&format!("a{i:04}")), Some(child)))
            .collect(),
    }];
    let input = FilesystemInput {
        base: Some(before),
        scope: session.scope,
        root_serial: 1,
        directories: &directories,
        inodes: &[],
        new_inodes: &[],
        resources: FilesystemResources::default(),
    };
    let mut records = Records::default();
    let mut emitted = TreeStore::new();
    let (built, mut changes) = update_filesystem_streamed_backed_counted(
        &mut FilesystemObjects::new(&session.store, &mut emitted),
        &prepared(&Rows::of(&input)),
        &mut records,
    )
    .unwrap();
    assert!(changes.matches(before, built.root));
    let bindings = changes.take_bindings().unwrap();
    assert_eq!(bindings.len(), 4_106);
    let mut certified = Vec::new();
    bindings
        .visit(&mut records, &mut |child, parent, name| {
            certified.push((parent, name.clone(), child));
            Ok(())
        })
        .unwrap();
    session.store.absorb(&emitted);
    let base = TreeTable::open(&session.store, before).unwrap();
    let final_tree = TreeTable::open(&session.store, built.root).unwrap();
    let mut canonical = Vec::new();
    new_bindings(
        &session.store,
        Some(&base),
        &final_tree,
        |child, parent, name| {
            canonical.push((parent, name.clone(), child));
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(certified, canonical);
    assert_eq!(certified[4095].0, certified[4096].0);
    assert_eq!(records.binding_writes, [22, 0]);
    assert_eq!(records.binding_pages, [4, 0]);
}

#[test]
fn supplied_directory_root_without_a_merge_uses_authoritative_bindings() {
    use layerfs_content::compare::new_bindings;
    use layerfs_content::filesystem::tree::directory::update::build_directory;
    use layerfs_content::filesystem::tree::entries::TreeTable;
    let mut session = Session::new(1).unwrap();
    let child = session.allocate();
    session
        .apply(
            &[DirectoryUpdate {
                parent: 1,
                changes: vec![(name_of("seed"), Some(child))],
            }],
            &[InodeUpdate {
                serial: child,
                value: typed(InodeKind::RegularFile),
            }],
            &[child],
        )
        .unwrap();
    let before = FilesystemRootId(session.root);
    let mut listing = TreeStore::new();
    let root = build_directory(
        &mut FilesystemObjects::new(&session.store, &mut listing),
        std::iter::once(Ok((name_of("renamed"), child))),
    )
    .unwrap()
    .0;
    session.store.absorb(&listing);
    let inodes = [InodeUpdate {
        serial: 1,
        value: InodeValue {
            content_root: root.0,
            ..typed(InodeKind::Directory)
        },
    }];
    let input = FilesystemInput {
        base: Some(before),
        scope: session.scope,
        root_serial: 1,
        directories: &[],
        inodes: &inodes,
        new_inodes: &[],
        resources: FilesystemResources::default(),
    };
    let mut records = Records::default();
    let mut emitted = TreeStore::new();
    let (built, mut changes) = update_filesystem_streamed_backed_counted(
        &mut FilesystemObjects::new(&session.store, &mut emitted),
        &prepared(&Rows::of(&input)),
        &mut records,
    )
    .unwrap();
    assert!(changes.matches(before, built.root));
    assert!(changes.take_bindings().is_none());
    session.store.absorb(&emitted);
    let base = TreeTable::open(&session.store, before).unwrap();
    let final_tree = TreeTable::open(&session.store, built.root).unwrap();
    let mut canonical = Vec::new();
    new_bindings(
        &session.store,
        Some(&base),
        &final_tree,
        |child, parent, name| {
            canonical.push((parent, name.clone(), child));
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(canonical, [(1, name_of("renamed"), child)]);
}

#[test]
fn repeated_new_roots_share_one_length_demand_including_aliases() {
    let count = LENGTH_WINDOW + 1;
    let mut store = TreeStore::new();
    let base = build(
        &file_fixture(0, false),
        FilesystemResources::default(),
        &mut Records::default(),
        &mut store,
    )
    .unwrap()
    .root;
    let fixture = file_fixture(count, true);
    let input = FilesystemInput {
        base: Some(base),
        inodes: &fixture.inodes[1..],
        new_inodes: &fixture.new[1..],
        ..fixture.input(FilesystemResources::default())
    };
    let mut records = Records::default();
    let (_, changes) = update_filesystem_streamed_backed_counted(
        &mut FilesystemObjects::new(&store, &mut TreeStore::new()),
        &prepared(&Rows::of(&input)),
        &mut records,
    )
    .unwrap();
    assert!(!records.values.keys().any(|key| key.kind == LENGTHS));
    let mut demands = 0;
    let (size, _) = changes
        .count(&mut records, 0, &mut |ids| {
            demands += ids.len();
            Ok(vec![7; ids.len()])
        })
        .unwrap();
    assert_eq!(demands, 1);
    assert_eq!(size, (count as u64 + 1) * 7);
}

#[test]
fn distinct_new_roots_keep_one_digest_each_and_check_the_window_tag() {
    let mut store = TreeStore::new();
    let base = build(
        &file_fixture(0, false),
        FilesystemResources::default(),
        &mut Records::default(),
        &mut store,
    )
    .unwrap()
    .root;
    let mut fixture = file_fixture(LENGTH_WINDOW, false);
    for inode in &mut fixture.inodes[1..] {
        inode.value.content_root = synthetic(&format!("file-{}", inode.serial));
    }
    let input = FilesystemInput {
        base: Some(base),
        inodes: &fixture.inodes[1..],
        new_inodes: &fixture.new[1..],
        ..fixture.input(FilesystemResources::default())
    };
    for damaged in [false, true] {
        let mut records = Records::default();
        let (_, changes) = update_filesystem_streamed_backed_counted(
            &mut FilesystemObjects::new(&store, &mut TreeStore::new()),
            &prepared(&Rows::of(&input)),
            &mut records,
        )
        .unwrap();
        let (_, bytes) = records
            .values
            .iter_mut()
            .find(|(k, _)| k.kind == LENGTHS)
            .unwrap();
        assert_eq!((bytes[0], bytes.len()), (1, 1 + LENGTH_WINDOW * 32));
        if damaged {
            bytes[0] = 0;
            assert_eq!(
                changes.count(&mut records, 0, &mut |_| panic!(
                    "invalid window reached reader"
                )),
                Err(ContentError::InvalidRecord("logical length window size"))
            );
        } else {
            let (total, _) = changes
                .count(&mut records, 0, &mut |roots| {
                    assert!(roots
                        .iter()
                        .copied()
                        .eq(input.inodes.iter().map(|i| i.value.content_root)));
                    Ok(vec![7; roots.len()])
                })
                .unwrap();
            assert_eq!(total, 7 * LENGTH_WINDOW as u64);
        }
    }
}
