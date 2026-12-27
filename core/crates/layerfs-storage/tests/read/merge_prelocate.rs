//! A merge walk locates each window's directory listings in one demand
//! (#355 piece 3), on a provider whose every read is a round trip.
//!
//! Ours adds `n` folders of `files` files under `/a` and theirs `n` under
//! `/b`, so ours' walk reads one new listing per folder. Each arm merges
//! over a fresh handle on a copy of the Store (cold caches) through a
//! reader that forwards [`AuthenticatedObjects::prelocate`] to the Save or
//! drops it (today's walk). Two shapes, each pinned at two sizes at least
//! 10x apart: one file per folder (a window holds about 128 folders; the
//! larger size is past the 4,096-entry locator cache) and 50 per folder (a
//! window holds about 5; the larger size changes 5,100 serials a side):
//! - locate calls go from at least one per folder to at most one per
//!   window of 256 changed serials per pass, plus a fixed few;
//! - locate and pack-read calls together fall: pack reads do not rise;
//! - over-fetch, listings located before per listing then read, is at most 2;
//! - the merged roots are equal;
//! - without batched chain reads (SQLite) the calls are the same, call for
//!   call, with or without the prelocate;
//! - a Save that joins its metadata reads sends no prelocate: its reads
//!   locate in their own joined (and, captured, scoped) form, so its calls
//!   are the same, call for call, with or without the prelocate.
//!
//! A failed prelocate is one attempt: the merge fails with it, the Save is
//! terminal, and no locate follows.
//!
//! The time phase's derived-artifact walk (`/.lww` rules: base to result in
//! full, every folder entered) prelocates each window of a listing's
//! folders the same way: its locates go from at least one per folder to at
//! most one per window of 64 names plus a fixed few, both one-sided (the
//! bench's c1) and both-sided (c3), and the whole time phase stamps the
//! same root with fewer locates and no more pack reads.
use crate::{chains::ChainProvider, metadata::MemoryMetadata};

use layerfs_content::compare::{ChangeWalk, EntryFacts, TreeTable};
use layerfs_content::filesystem::tree::attribute::portable::PortableMetadata;
use layerfs_content::filesystem::{
    build_filesystem, scope_for_seed, update_filesystem, DirectoryUpdate, FilesystemInput,
    FilesystemObjects, FilesystemResources, FilesystemRootId, InodeScope, InodeUpdate, PathName,
};
use layerfs_content::merge::{
    merge_roots, stamp_branch_merge, MergeInput, MergeOutcome, MergeTimeContext, Rules, RulesFrom,
    WalkSide,
};
use layerfs_content::object::inode_leaf::{InodeKind, InodeMetadata, InodeValue};
use layerfs_content::{
    AuthenticatedObjects, ConstructionPolicy, ConstructionRecordApply, ConstructionRecordChange,
    ConstructionRecordExpected, ConstructionRecordKey, ContentResult, FinalizedConsumer,
    FinalizedObject, IndexedConstructionBacking, ObjectId,
};
use layerfs_storage::port::PersistenceError;
use layerfs_storage::{Save, Storage, StorageError, StoragePolicy};
use layerfs_telemetry::timer::TimingScope;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// The walk's window of changed serials.
const WINDOW: u64 = 256;
/// Locates a merge sends whatever its size: rule files, roots, the
/// inode-table pages of three trees.
const FIXED: u64 = 24;
/// Prelocated listings whose read missed the locator cache, at most: the
/// measured worst case (4,400 folders past the 4,096-entry cache).
const MAX_SHORTFALL: u64 = 1;
/// Inode rows one fixture update holds: a resident update's ordering has a
/// bound.
const ROWS: u64 = 800;

#[derive(Default)]
struct Emitted(Vec<FinalizedObject>);
impl FinalizedConsumer for Emitted {
    fn accept(&mut self, object: FinalizedObject) -> ContentResult<()> {
        self.0.push(object);
        Ok(())
    }
}

fn metadata(mode: u32) -> InodeMetadata {
    InodeMetadata::Inline(PortableMetadata {
        mode,
        mtime_seconds: 1_700_000_000,
        mtime_nanoseconds: 0,
    })
}

fn directory() -> InodeValue {
    InodeValue {
        kind: InodeKind::Directory,
        namespace_ref_count: 1,
        content_root: ObjectId::for_bytes(b"prelocate/unused"),
        metadata_root: metadata(0o755),
    }
}

fn file(serial: u64) -> InodeValue {
    InodeValue {
        kind: InodeKind::RegularFile,
        namespace_ref_count: 1,
        content_root: ObjectId::for_bytes(&serial.to_le_bytes()),
        metadata_root: metadata(0o644),
    }
}

fn name(text: String) -> PathName {
    PathName::new(&text).unwrap()
}

/// Builds or updates a tree and saves its objects; returns its root.
fn save_tree(
    storage: &Storage,
    base: Option<ObjectId>,
    scope: InodeScope,
    directories: &[DirectoryUpdate],
    inodes: &[InodeUpdate],
    new_inodes: &[u64],
) -> ObjectId {
    let reader = storage.reader().unwrap();
    let mut emitted = Emitted::default();
    let input = FilesystemInput {
        base: base.map(FilesystemRootId),
        scope,
        root_serial: 1,
        directories,
        inodes,
        new_inodes,
        resources: FilesystemResources::default(),
    };
    let root = {
        let mut objects = FilesystemObjects::new(&reader, &mut emitted);
        match base {
            None => build_filesystem(&mut objects, &input, None),
            Some(_) => update_filesystem(&mut objects, &input, None),
        }
        .unwrap()
        .root
        .0
    };
    drop(reader);
    let save = storage.begin_save().unwrap();
    for object in emitted.0 {
        save.accept(object).unwrap();
    }
    save.finish().unwrap();
    root
}

/// The shape of one side's change: `n` new folders of `files` files.
#[derive(Clone, Copy)]
struct Shape {
    n: u64,
    files: u64,
}
impl Shape {
    /// Serials one folder takes: itself and its files.
    fn stride(self) -> u64 {
        self.files + 1
    }
    /// Serials ours' walk visits: the folders, their files and `/a`.
    fn changed(self) -> u64 {
        self.n * self.stride() + 1
    }
    fn windows(self) -> u64 {
        self.changed().div_ceil(WINDOW)
    }
}

/// `shape`'s folders under `parent`, serials from `first`, a few hundred
/// inode rows per update.
fn add_folders(
    storage: &Storage,
    mut base: ObjectId,
    scope: InodeScope,
    parent: u64,
    first: u64,
    shape: Shape,
) -> ObjectId {
    let chunk = (ROWS / shape.stride()).max(1);
    let folder = |i: u64| first + shape.stride() * i;
    for start in (0..shape.n).step_by(chunk as usize) {
        let end = (start + chunk).min(shape.n);
        let mut directories = vec![DirectoryUpdate {
            parent,
            changes: (start..end)
                .map(|i| (name(format!("d{i:05}")), Some(folder(i))))
                .collect(),
        }];
        let mut inodes = Vec::new();
        for f in (start..end).map(folder) {
            directories.push(DirectoryUpdate {
                parent: f,
                changes: (1..=shape.files)
                    .map(|k| (name(format!("f{k:02}.js")), Some(f + k)))
                    .collect(),
            });
            inodes.push(InodeUpdate {
                serial: f,
                value: directory(),
            });
            for k in 1..=shape.files {
                inodes.push(InodeUpdate {
                    serial: f + k,
                    value: file(f + k),
                });
            }
        }
        let new: Vec<u64> = (folder(start)..folder(end)).collect();
        base = save_tree(storage, Some(base), scope, &directories, &inodes, &new);
    }
    base
}

/// A Save's reader that records what the walk prelocates and reads, and
/// forwards the prelocate only when `ahead`; with `fault`, the first
/// forwarded prelocate's locate fails.
struct Watched<'a, 's> {
    save: &'a Save<'s>,
    provider: &'a ChainProvider,
    ahead: bool,
    fault: bool,
    /// The provider's call count when the fault was armed.
    armed: Cell<Option<usize>>,
    located: RefCell<BTreeSet<ObjectId>>,
    read: RefCell<BTreeSet<ObjectId>>,
    demands: Cell<u64>,
}
impl AuthenticatedObjects for Watched<'_, '_> {
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        self.read.borrow_mut().extend(ids.iter().copied());
        self.save.read_canonical_batch(ids)
    }
    fn canonical_lengths(&self, ids: &[ObjectId]) -> ContentResult<Option<Vec<usize>>> {
        AuthenticatedObjects::canonical_lengths(self.save, ids)
    }
    fn read_canonical_batch_within(
        &self,
        ids: &[ObjectId],
        bytes: usize,
        scope: TimingScope<'_>,
    ) -> ContentResult<Vec<Vec<u8>>> {
        self.read.borrow_mut().extend(ids.iter().copied());
        self.save.read_canonical_batch_within(ids, bytes, scope)
    }
    fn prelocate(&self, ids: &[ObjectId]) -> ContentResult<()> {
        self.located.borrow_mut().extend(ids.iter().copied());
        self.demands.set(self.demands.get() + 1);
        if !self.ahead {
            return Ok(());
        }
        if self.fault && self.armed.get().is_none() {
            let calls = self.provider.inner.calls.lock().unwrap().len();
            self.armed.set(Some(calls));
            *self.provider.fail_locate.lock().unwrap() = Some(PersistenceError::BackendUnavailable);
        }
        AuthenticatedObjects::prelocate(self.save, ids)
    }
}

/// One arm's provider calls.
#[derive(Debug)]
struct Arm {
    root: ObjectId,
    calls: Vec<(&'static str, usize)>,
    locates: u64,
    pack_reads: u64,
    joined: u64,
    located: usize,
    located_then_read: usize,
    demands: u64,
    locator_hits: u64,
    locator_evictions: u64,
}

const PACK_READS: [&str; 4] = [
    "read_groups",
    "read_packs",
    "read_pack_selection",
    "read_scoped_pack",
];

#[derive(Clone, Copy)]
struct Mode {
    batched: bool,
    ahead: bool,
    join: bool,
    fault: bool,
}

fn run<T>(
    memory: &MemoryMetadata,
    roots: [ObjectId; 3],
    mode: Mode,
    then: impl FnOnce(ContentResult<MergeOutcome>, &Watched<'_, '_>, &Storage, &ChainProvider) -> T,
) -> T {
    let mut provider = ChainProvider::new(crate::chains::copy(memory));
    provider.batched = mode.batched;
    let provider = Arc::new(provider);
    let storage = Storage::new(provider.clone()).unwrap();
    let save = storage.begin_save().unwrap();
    let save = if mode.join {
        save.joining_metadata_reads()
    } else {
        save
    };
    let watched = Watched {
        save: &save,
        provider: &provider,
        ahead: mode.ahead,
        fault: mode.fault,
        armed: Cell::new(None),
        located: RefCell::new(BTreeSet::new()),
        read: RefCell::new(BTreeSet::new()),
        demands: Cell::new(0),
    };
    let policy = ConstructionPolicy::frozen_default();
    let capacities = policy.capacities();
    let mut next: u64 = 1 << 40;
    let mut fresh = || {
        next += 1;
        Ok(next - 1)
    };
    let merged = layerfs_telemetry::timer::Timing::disabled("merge", |timing| {
        merge_roots(
            &watched,
            &mut save.sink(),
            &MergeInput {
                base: FilesystemRootId(roots[0]),
                ours: FilesystemRootId(roots[1]),
                theirs: FilesystemRootId(roots[2]),
                labels: ["ours", "theirs"],
                rules_from: RulesFrom::Ours,
                reuse_rules: None,
                policy,
                capacities: &capacities,
                hints: None,
                decide_from: WalkSide::Ours,
                bound: None,
            },
            &mut fresh,
            None,
            timing,
        )
    })
    .0;
    then(merged, &watched, &storage, &provider)
}

fn merge(memory: &MemoryMetadata, roots: [ObjectId; 3], mode: Mode) -> Arm {
    run(memory, roots, mode, |merged, watched, storage, provider| {
        let merged = merged.unwrap();
        assert!(merged.conflicts.is_empty(), "{:?}", merged.conflicts);
        let calls = provider.inner.calls.lock().unwrap().clone();
        let count = |names: &[&str]| calls.iter().filter(|(c, _)| names.contains(c)).count() as u64;
        let located = watched.located.borrow();
        let read = watched.read.borrow();
        let diagnostics = storage.diagnostics();
        Arm {
            root: merged.root.0,
            locates: count(&["locate"]),
            pack_reads: count(&PACK_READS),
            joined: diagnostics.joined_pack_locates,
            located: located.len(),
            located_then_read: located.intersection(&read).count(),
            demands: watched.demands.get(),
            locator_hits: diagnostics.locator_hits,
            locator_evictions: diagnostics.locator_evictions,
            calls: calls.clone(),
        }
    })
}

/// Base, ours and theirs of `shape` a side.
fn fixture(shape: Shape) -> (Arc<MemoryMetadata>, [ObjectId; 3]) {
    let memory = Arc::new(MemoryMetadata::default());
    memory.state.lock().unwrap().policy = StoragePolicy::default();
    let storage = Storage::new(memory.clone()).unwrap();
    let scope = scope_for_seed([0x35; 32]);
    let base = save_tree(
        &storage,
        None,
        scope,
        &[
            DirectoryUpdate {
                parent: 1,
                changes: vec![
                    (name("a".to_owned()), Some(2)),
                    (name("b".to_owned()), Some(3)),
                ],
            },
            DirectoryUpdate {
                parent: 2,
                changes: vec![(name("seed".to_owned()), Some(4))],
            },
            DirectoryUpdate {
                parent: 3,
                changes: vec![(name("seed".to_owned()), Some(5))],
            },
        ],
        &[
            InodeUpdate {
                serial: 1,
                value: directory(),
            },
            InodeUpdate {
                serial: 2,
                value: directory(),
            },
            InodeUpdate {
                serial: 3,
                value: directory(),
            },
            InodeUpdate {
                serial: 4,
                value: file(4),
            },
            InodeUpdate {
                serial: 5,
                value: file(5),
            },
        ],
        &[1, 2, 3, 4, 5],
    );
    let ours = add_folders(&storage, base, scope, 2, 100, shape);
    let theirs_first = 100 + shape.n * shape.stride() + 10;
    let theirs = add_folders(&storage, base, scope, 3, theirs_first, shape);
    (memory, [base, ours, theirs])
}

const fn mode(batched: bool, ahead: bool, join: bool) -> Mode {
    Mode {
        batched,
        ahead,
        join,
        fault: false,
    }
}

/// Today's and the prelocating walk's locates at `shape`, both checked.
fn check(shape: Shape) -> (u64, u64) {
    let (memory, roots) = fixture(shape);
    let Shape { n, files } = shape;
    // SQLite: no batched chain reads, so the prelocate does nothing.
    let plain = merge(&memory, roots, mode(false, false, false));
    let plain_ahead = merge(&memory, roots, mode(false, true, false));
    assert_eq!(
        plain_ahead.calls, plain.calls,
        "{n}x{files}: SQLite unchanged"
    );
    assert_eq!(plain_ahead.root, plain.root);
    // PostgreSQL-like: every read a round trip.
    let before = merge(&memory, roots, mode(true, false, false));
    let after = merge(&memory, roots, mode(true, true, false));
    assert_eq!(after.root, before.root, "{n}x{files}: the same merged root");
    assert_eq!(after.root, plain.root);
    // A Save that joins its metadata reads sends no prelocate.
    let joined_before = merge(&memory, roots, mode(true, false, true));
    let joined = merge(&memory, roots, mode(true, true, true));
    assert_eq!(joined.root, plain.root);
    assert_eq!(
        joined.calls, joined_before.calls,
        "{n}x{files}: a joining Save unchanged"
    );
    // Listings prelocated then read whose read found no cached locator.
    let shortfall =
        (before.locator_hits + after.located_then_read as u64).saturating_sub(after.locator_hits);
    println!(
        "PRELOCATE {{\"folders\":{n},\"files\":{files},\"changed_serials\":{},\"windows\":{},\"before\":{{\"locates\":{},\"pack_reads\":{},\"locator_hits\":{}}},\"after\":{{\"locates\":{},\"pack_reads\":{},\"locator_hits\":{},\"demands\":{},\"located\":{},\"located_then_read\":{},\"shortfall\":{},\"locator_evictions\":{},\"evictions_before\":{}}},\"joined\":{{\"locates\":{} ,\"before\":{}}}}}",
        shape.changed(),
        shape.windows(),
        before.locates,
        before.pack_reads,
        before.locator_hits,
        after.locates,
        after.pack_reads,
        after.locator_hits,
        after.demands,
        after.located,
        after.located_then_read,
        shortfall,
        after.locator_evictions,
        before.locator_evictions,
        joined.locates,
        joined_before.locates,
    );
    // No plain-Save locate is joined: it sends the form its reads send.
    assert_eq!(after.joined, before.joined, "{n}x{files}");
    let windows = shape.windows();
    // Today: one locate per new folder's listing at least.
    assert!(before.locates >= n, "{n}x{files}: {before:?}");
    // With it: at most one per window per pass, plus the fixed few.
    assert!(
        after.locates <= 2 * windows + FIXED,
        "{n}x{files}: {} locates for {windows} windows",
        after.locates
    );
    // Locates and pack reads together fall; pack reads do not rise.
    assert!(after.pack_reads <= before.pack_reads, "{n}x{files}");
    assert!(
        after.locates + after.pack_reads < before.locates + before.pack_reads,
        "{n}x{files}"
    );
    // Over-fetch: at most 2 located per listing then read.
    assert!(after.located_then_read > 0);
    assert!(
        after.located <= 2 * after.located_then_read,
        "{n}x{files}: over-fetch {} / {}",
        after.located,
        after.located_then_read
    );
    // The reads found what was located: a cached locator consult for every
    // listing prelocated and then read but `shortfall`. A shortfall is a
    // prelocated locator the 4,096-entry cache evicted for capacity before
    // its read, so it comes only with evictions; its read locates it again,
    // which the bound on locates above already counts. Measured: 1 at 4,400 folders, 0 elsewhere.
    assert!(
        shortfall <= MAX_SHORTFALL,
        "{n}x{files}: hits {} -> {}, shortfall {shortfall}",
        before.locator_hits,
        after.locator_hits
    );
    assert!(shortfall == 0 || after.locator_evictions > 0, "{n}x{files}");
    // At most one demand per window per pass.
    assert!(
        after.demands <= 2 * windows,
        "{n}x{files}: {}",
        after.demands
    );
    (before.locates, after.locates)
}

#[test]
fn a_merge_locates_each_window_of_listings_in_one_demand() {
    for (small, large) in [
        (Shape { n: 400, files: 1 }, Shape { n: 4_400, files: 1 }),
        (Shape { n: 10, files: 50 }, Shape { n: 100, files: 50 }),
    ] {
        let (small_before, small_after) = check(small);
        let (large_before, large_after) = check(large);
        // The shape: today's locates grow with the folders, at least as
        // the size; with the prelocate they grow with the windows.
        assert!(
            large_before - small_before >= large.n - small.n,
            "{small_before} -> {large_before}"
        );
        assert!(large_after <= 2 * large.windows() + FIXED);
        assert!(small_after <= 2 * small.windows() + FIXED);
    }
}

#[test]
fn a_failed_prelocate_fails_the_merge_once_and_ends_the_save() {
    let shape = Shape { n: 400, files: 1 };
    let (memory, roots) = fixture(shape);
    let fault = Mode {
        fault: true,
        ..mode(true, true, false)
    };
    run(&memory, roots, fault, |merged, watched, _, provider| {
        assert!(merged.is_err(), "the merge fails with its prelocate");
        assert_eq!(watched.demands.get(), 1, "no second prelocate");
        assert!(
            provider.fail_locate.lock().unwrap().is_none(),
            "the failing locate was sent"
        );
        let armed = watched.armed.get().expect("the fault was armed");
        let calls = provider.inner.calls.lock().unwrap();
        assert!(
            !calls[armed..].iter().any(|(call, _)| *call == "locate"),
            "no locate after the failure: {:?}",
            &calls[armed..]
        );
        drop(calls);
        assert!(
            matches!(watched.save.take_failure(), Some(StorageError::Io(_))),
            "the Save keeps the provider's failure"
        );
        assert!(matches!(
            watched.save.read_objects(&[roots[1]]),
            Err(StorageError::Aborted)
        ));
    });
}

/// Merge records kept in memory, as a bounded merge keeps them.
#[derive(Default)]
struct Records(BTreeMap<ConstructionRecordKey, Vec<u8>>);
impl Records {
    fn window(&self, kind: u32, after: Option<[u8; 32]>) -> impl Iterator<Item = [u8; 32]> + '_ {
        let start = ConstructionRecordKey {
            kind,
            key: after.unwrap_or([0; 32]),
        };
        self.0
            .range(start..)
            .map(|(key, _)| *key)
            .take_while(move |key| key.kind == kind)
            .filter(move |key| Some(key.key) != after)
            .map(|key| key.key)
    }
}
impl IndexedConstructionBacking for Records {
    fn contains(&mut self, key: ConstructionRecordKey) -> ContentResult<bool> {
        Ok(self.0.contains_key(&key))
    }
    fn get(&mut self, key: ConstructionRecordKey) -> ContentResult<Option<Vec<u8>>> {
        Ok(self.0.get(&key).cloned())
    }
    fn apply(
        &mut self,
        changes: Vec<ConstructionRecordChange>,
    ) -> ContentResult<ConstructionRecordApply> {
        for (index, change) in changes.iter().enumerate() {
            let actual = self.0.get(&change.key);
            let matches = match &change.expected {
                ConstructionRecordExpected::Missing => actual.is_none(),
                ConstructionRecordExpected::ExactBytes(bytes) => actual == Some(bytes),
            };
            if !matches {
                return Ok(ConstructionRecordApply::NotApplied {
                    index,
                    key: change.key,
                    actual: actual.cloned(),
                });
            }
        }
        for change in changes {
            match change.value {
                Some(value) => self.0.insert(change.key, value),
                None => self.0.remove(&change.key),
            };
        }
        Ok(ConstructionRecordApply::Applied)
    }
    fn first_keys(
        &mut self,
        kind: u32,
        excluded: Option<[u8; 32]>,
    ) -> ContentResult<Vec<[u8; 32]>> {
        Ok(self
            .window(kind, None)
            .filter(|key| Some(*key) != excluded)
            .take(64)
            .collect())
    }
    fn keys_after(&mut self, kind: u32, after: Option<[u8; 32]>) -> ContentResult<Vec<[u8; 32]>> {
        Ok(self.window(kind, after).take(64).collect())
    }
}

/// The names one window of a full listing holds ([`ChangeWalk`]).
const LISTING_WINDOW: u64 = 64;

/// The merged root of `roots`, saved into `memory`.
fn merged(memory: &Arc<MemoryMetadata>, roots: [ObjectId; 3]) -> ObjectId {
    let storage = Storage::new(memory.clone()).unwrap();
    let save = storage.begin_save().unwrap();
    let policy = ConstructionPolicy::frozen_default();
    let capacities = policy.capacities();
    let mut next: u64 = 1 << 40;
    let mut fresh = || {
        next += 1;
        Ok(next - 1)
    };
    let merged = layerfs_telemetry::timer::Timing::disabled("merge", |timing| {
        merge_roots(
            &save,
            &mut save.sink(),
            &MergeInput {
                base: FilesystemRootId(roots[0]),
                ours: FilesystemRootId(roots[1]),
                theirs: FilesystemRootId(roots[2]),
                labels: ["ours", "theirs"],
                rules_from: RulesFrom::Ours,
                reuse_rules: None,
                policy,
                capacities: &capacities,
                hints: None,
                decide_from: WalkSide::Ours,
                bound: None,
            },
            &mut fresh,
            None,
            timing,
        )
    })
    .0
    .unwrap();
    assert!(merged.conflicts.is_empty());
    save.finish().unwrap();
    merged.root.0
}

/// Of [`fixture`]'s Store and roots, base, ours with `shape` under `/a`, and
/// theirs that adds one folder of one file under `/b`: one side changed much
/// (the bench's c1).
fn one_sided(
    memory: Arc<MemoryMetadata>,
    [base, ours, _]: [ObjectId; 3],
    shape: Shape,
) -> (Arc<MemoryMetadata>, [ObjectId; 3]) {
    let storage = Storage::new(memory.clone()).unwrap();
    let scope = scope_for_seed([0x35; 32]);
    let first = 100 + shape.n * shape.stride() + 10;
    let theirs = add_folders(&storage, base, scope, 3, first, Shape { n: 1, files: 1 });
    (memory, [base, ours, theirs])
}

/// One arm of a time-phase count: locate calls, pack reads, prelocate
/// demands, and what the arm returned.
#[derive(Debug)]
struct Counted {
    root: Option<ObjectId>,
    folders: u64,
    locates: u64,
    /// Locate calls that asked for any folder listing the walk entered.
    listing_locates: u64,
    pack_reads: u64,
    demands: u64,
    locator_evictions: u64,
}

/// Runs `body` over a fresh handle on a copy of `memory` (cold caches),
/// every read a round trip, through a reader that forwards prelocate only
/// when `ahead`.
fn counted(
    memory: &MemoryMetadata,
    ahead: bool,
    listings: &BTreeSet<ObjectId>,
    body: impl FnOnce(&Watched<'_, '_>, &Save<'_>) -> (Option<ObjectId>, u64),
) -> Counted {
    let mut provider = ChainProvider::new(crate::chains::copy(memory));
    provider.batched = true;
    let provider = Arc::new(provider);
    let storage = Storage::new(provider.clone()).unwrap();
    let save = storage.begin_save().unwrap();
    let watched = Watched {
        save: &save,
        provider: &provider,
        ahead,
        fault: false,
        armed: Cell::new(None),
        located: RefCell::new(BTreeSet::new()),
        read: RefCell::new(BTreeSet::new()),
        demands: Cell::new(0),
    };
    let (root, folders) = body(&watched, &save);
    let calls = provider.inner.calls.lock().unwrap();
    let count = |names: &[&str]| calls.iter().filter(|(c, _)| names.contains(c)).count() as u64;
    let asked = provider.asked.lock().unwrap();
    Counted {
        root,
        folders,
        locates: count(&["locate"]),
        listing_locates: asked
            .iter()
            .filter(|ids| ids.iter().any(|id| listings.contains(id)))
            .count() as u64,
        pack_reads: count(&PACK_READS),
        demands: watched.demands.get(),
        locator_evictions: storage.diagnostics().locator_evictions,
    }
}

/// The derived-artifact walk of the time phase alone: base to result in
/// full, entering every folder; returns the folders entered and notes their
/// listings, both sides, in `listings`.
fn walk(
    reader: &dyn AuthenticatedObjects,
    base: ObjectId,
    result: ObjectId,
    ahead: bool,
    listings: &mut BTreeSet<ObjectId>,
) -> u64 {
    let base = TreeTable::open(reader, FilesystemRootId(base)).unwrap();
    let result = TreeTable::open(reader, FilesystemRootId(result)).unwrap();
    let walk = ChangeWalk::full(reader, &base, &result, None).unwrap();
    let mut walk = if ahead { walk.prelocating() } else { walk };
    let mut folders = 0;
    while let Some(pair) = walk.next_pair().unwrap() {
        let folder = |entry: &Option<EntryFacts>| {
            entry.is_some_and(|entry| entry.value.kind == InodeKind::Directory)
        };
        if folder(&pair.1) || folder(&pair.2) {
            folders += 1;
            for entry in [pair.1, pair.2].into_iter().flatten() {
                if entry.value.kind == InodeKind::Directory {
                    listings.insert(entry.value.content_root);
                }
            }
            walk.enter(&pair).unwrap();
        }
    }
    folders
}

/// The whole time phase of the merge of `roots` into ours.
fn stamp(
    reader: &dyn AuthenticatedObjects,
    save: &Save<'_>,
    roots: [ObjectId; 3],
    merged: ObjectId,
    rules: &Rules,
) -> ObjectId {
    let mut records = Records::default();
    layerfs_telemetry::timer::Timing::disabled("time", |timing| {
        stamp_branch_merge(
            reader,
            &mut save.sink(),
            FilesystemRootId(roots[1]),
            FilesystemRootId(merged),
            (1_800_000_000, 0),
            Some(MergeTimeContext {
                base: FilesystemRootId(roots[0]),
                theirs: FilesystemRootId(roots[2]),
                derived: Some(rules),
            }),
            &mut records,
            timing,
        )
    })
    .0
    .unwrap()
    .root
    .0
}

/// The time phase's locates for `/.lww` rules matching both sides' new
/// folders, without and with the prelocate. Two counts: locate calls that
/// ask for a folder listing the walk enters, which the prelocate makes one
/// per window of a listing (64 names), and all locate calls, which also
/// locate the inode-table pages the walk reads (a page holds many rows, so
/// those follow the inodes, not the folders).
///
/// `slack` loosens the listing bound for a shape whose depth-first walk
/// evicts prelocated listings before they are read.
fn check_time(
    label: &str,
    memory: &Arc<MemoryMetadata>,
    roots: [ObjectId; 3],
    slack: u64,
) -> (u64, u64) {
    let result = merged(memory, roots);
    let rules = Rules::of(&["a/".to_owned(), "b/".to_owned()]);
    // The folder listings the walk enters, from a walk of its own.
    let mut listings = BTreeSet::new();
    counted(memory, false, &BTreeSet::new(), |reader, _| {
        (None, walk(reader, roots[0], result, false, &mut listings))
    });
    let walked = |ahead| {
        counted(memory, ahead, &listings, |reader, _| {
            let mut seen = BTreeSet::new();
            (None, walk(reader, roots[0], result, ahead, &mut seen))
        })
    };
    let (walk_before, walk_after) = (walked(false), walked(true));
    let stamped = |ahead| {
        counted(memory, ahead, &listings, |reader, save| {
            (Some(stamp(reader, save, roots, result, &rules)), 0)
        })
    };
    let (before, after) = (stamped(false), stamped(true));
    let folders = walk_after.folders;
    let windows = folders.div_ceil(LISTING_WINDOW);
    println!(
        "TIME_PRELOCATE {{\"case\":\"{label}\",\"folders\":{folders},\"windows\":{windows},\"walk\":{{\"listing_locates\":[{},{}],\"locates\":[{},{}],\"pack_reads\":[{},{}],\"demands\":{},\"evictions\":[{},{}]}},\"stamp\":{{\"listing_locates\":[{},{}],\"locates\":[{},{}],\"pack_reads\":[{},{}],\"demands\":{},\"evictions\":[{},{}]}}}}",
        walk_before.listing_locates,
        walk_after.listing_locates,
        walk_before.locates,
        walk_after.locates,
        walk_before.pack_reads,
        walk_after.pack_reads,
        walk_after.demands,
        walk_before.locator_evictions,
        walk_after.locator_evictions,
        before.listing_locates,
        after.listing_locates,
        before.locates,
        after.locates,
        before.pack_reads,
        after.pack_reads,
        after.demands,
        before.locator_evictions,
        after.locator_evictions,
    );
    assert_eq!(walk_before.folders, folders);
    // Today the walk locates each folder's listing on its own.
    assert!(
        walk_before.listing_locates >= folders - 1,
        "{label}: {walk_before:?}"
    );
    // With it: one demand per window of a listing, plus the fixed few.
    assert!(
        walk_after.listing_locates <= windows + FIXED + slack,
        "{label}: {} listing locates for {folders} folders",
        walk_after.listing_locates
    );
    assert!(walk_after.demands <= windows + FIXED, "{label}");
    assert!(walk_after.locates < walk_before.locates, "{label}");
    assert!(walk_after.pack_reads <= walk_before.pack_reads, "{label}");
    // The whole time phase: the same root, its listing locates one per
    // window too, fewer locates, no more pack reads.
    assert_eq!(after.root, before.root, "{label}: the same stamped root");
    assert!(
        after.listing_locates <= windows + FIXED + slack,
        "{label}: {after:?}"
    );
    assert!(after.locates < before.locates, "{label}");
    assert!(after.pack_reads <= before.pack_reads, "{label}");
    (walk_before.listing_locates, walk_after.listing_locates)
}

#[test]
fn the_time_walk_locates_each_window_of_folder_listings_in_one_demand() {
    for (small, large) in [
        (Shape { n: 400, files: 1 }, Shape { n: 4_400, files: 1 }),
        (Shape { n: 10, files: 50 }, Shape { n: 100, files: 50 }),
    ] {
        let mut walked = Vec::new();
        for shape in [small, large] {
            let label = format!("{}x{}", shape.n, shape.files);
            let (memory, roots) = fixture(shape);
            // The same Store for each: the check saves its merge in it.
            let again = crate::chains::copy(&memory);
            walked.push(check_time(&format!("both {label}"), &memory, roots, 0));
            let (memory, roots) = one_sided(again, roots, shape);
            check_time(&format!("one-sided {label}"), &memory, roots, 0);
        }
        // Today's walk grows with the folders; with it, with their windows.
        assert!(walked[1].0 - walked[0].0 >= large.n - small.n);
    }
    // Depth first: one folder of more than 4,096 descendants, then its 63
    // window siblings. Walking the first one's subtree passes the 4,096-entry
    // locator cache before the siblings are entered, so their prelocated
    // listings can be evicted and located again, one each: the bound allows
    // the window's 63 others more. The stamped root is the same.
    let (memory, roots) = nested();
    check_time("nested 4,200 then 63", &memory, roots, 63);
}

/// Ours adds 64 folders of one file under `/a`; the first of them also
/// holds 4,200 folders of one file (8,400 descendants), so a depth-first
/// walk enters 8,400 entries before the other 63. Theirs adds one folder
/// under `/b`.
fn nested() -> (Arc<MemoryMetadata>, [ObjectId; 3]) {
    let (memory, [base, _, _]) = fixture(Shape { n: 0, files: 1 });
    let storage = Storage::new(memory.clone()).unwrap();
    let scope = scope_for_seed([0x35; 32]);
    let ours = add_folders(&storage, base, scope, 2, 100, Shape { n: 64, files: 1 });
    // The first folder, `/a/d00000`, is serial 100.
    let ours = add_folders(
        &storage,
        ours,
        scope,
        100,
        1_000,
        Shape { n: 4_200, files: 1 },
    );
    let theirs = add_folders(&storage, base, scope, 3, 20_000, Shape { n: 1, files: 1 });
    (memory, [base, ours, theirs])
}
