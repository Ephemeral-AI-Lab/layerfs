//! Acceptance (layerfs-project#469 Step 5 and its read-ahead follow-up) on a
//! multi-leaf base directory `flat` of `FILES` regular files, through the
//! public `BaseView` and `VisitFacts` API with an upstream that records every
//! grouped object demand:
//!
//! - one `stat(flat)` reads no leaf page of `flat` and no child inode page
//!   (no child-directory count is derived any more), and scattered single
//!   lookups below it read no bulk window of leaves;
//! - sequential `readdir` continuations read the remaining directory leaves
//!   in few grouped demands of at most 32 pages, each page once, and list
//!   exactly what `list` lists;
//! - a sequential `stat` of every file batches directory leaves, inode
//!   leaves and lengths in bounded demands, within the cache allowance.
use crate::common;
use common::{file, metadata, name, Store};
use layerfs_content::filesystem::{
    build_filesystem, scope_for_seed, DirectoryUpdate, FilesystemInput, FilesystemObjects,
    FilesystemResources, InodeUpdate,
};
use layerfs_content::object::inode_leaf::{InodeKind, InodeMetadata, InodeValue};
use layerfs_content::{AuthenticatedObjects, ContentResult, ObjectId};
use layerfs_vfs::{BaseView, CanonicalCache, CanonicalClient, Need, VisitFacts};
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

const FILES: u64 = 4_000;
const FLAT: u64 = 2;
const ALLOWANCE: usize = 16 * 1024 * 1024;

/// Upstream that records the ids of every grouped demand, in order.
#[derive(Clone)]
struct Recording {
    store: Store,
    demands: Arc<Mutex<Vec<Vec<ObjectId>>>>,
}
impl Recording {
    fn record(&self, ids: &[ObjectId]) {
        self.demands.lock().unwrap().push(ids.to_vec());
    }
    /// Demands recorded since `from`.
    fn since(&self, from: usize) -> Vec<Vec<ObjectId>> {
        self.demands.lock().unwrap()[from..].to_vec()
    }
    fn mark(&self) -> usize {
        self.demands.lock().unwrap().len()
    }
}
impl AuthenticatedObjects for Recording {
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        self.record(ids);
        self.store.read_canonical_batch(ids)
    }
    fn read_canonical_each(&self, ids: &[ObjectId]) -> ContentResult<Vec<ContentResult<Vec<u8>>>> {
        self.record(ids);
        self.store.read_canonical_each(ids)
    }
    fn reads_each_at_once(&self) -> bool {
        self.store.reads_each_at_once()
    }
}

fn file_name(n: u64) -> String {
    format!("flat-entry-name-padding-{n:05}.txt")
}
fn content(n: u64) -> String {
    format!("content of file {n}\n")
}

struct Flat {
    store: Store,
    root: layerfs_content::filesystem::FilesystemRootId,
    scope: layerfs_content::filesystem::InodeScope,
}
impl Flat {
    /// Root 1 holds `flat` (serial 2), which holds `FILES` files, serials 3..
    fn build() -> Self {
        let store = Store::default();
        let scope = scope_for_seed([91; 32]);
        let dir_meta = metadata(&store, InodeKind::Directory);
        let file_meta = metadata(&store, InodeKind::RegularFile);
        let mut inodes = Vec::new();
        for serial in [1, FLAT] {
            inodes.push(InodeUpdate {
                serial,
                value: InodeValue {
                    kind: InodeKind::Directory,
                    content_root: ObjectId::for_bytes(b"new-directory"),
                    metadata_root: InodeMetadata::Root(dir_meta),
                    namespace_ref_count: 0,
                },
            });
        }
        let mut changes = Vec::new();
        for n in 0..FILES {
            inodes.push(InodeUpdate {
                serial: 3 + n,
                value: InodeValue {
                    kind: InodeKind::RegularFile,
                    content_root: file(&store, content(n).as_bytes()),
                    metadata_root: InodeMetadata::Root(file_meta),
                    namespace_ref_count: 0,
                },
            });
            changes.push((name(&file_name(n)), Some(3 + n)));
        }
        let directories = vec![
            DirectoryUpdate {
                parent: 1,
                changes: vec![(name("flat"), Some(FLAT))],
            },
            DirectoryUpdate {
                parent: FLAT,
                changes,
            },
        ];
        let new: Vec<u64> = (1..=2 + FILES).collect();
        let mut sink = store.clone();
        let mut objects = FilesystemObjects::new(&store, &mut sink);
        let root = build_filesystem(
            &mut objects,
            &FilesystemInput {
                base: None,
                scope,
                root_serial: 1,
                directories: &directories,
                inodes: &inodes,
                new_inodes: &new,
                resources: FilesystemResources::default(),
            },
            None,
        )
        .unwrap()
        .root;
        Self { store, root, scope }
    }
    /// A fresh view over a cold cache of `allowance` bytes.
    fn view(&self, allowance: usize) -> (BaseView, Recording, Arc<CanonicalCache>) {
        let recording = Recording {
            store: self.store.clone(),
            demands: Arc::default(),
        };
        let cache = Arc::new(CanonicalCache::new(allowance));
        let client = Arc::new(CanonicalClient::with_cache(
            Arc::new(recording.clone()),
            Some(Arc::new(self.store.clone())),
            cache.clone(),
        ));
        let view = BaseView::open(client, self.root, self.scope).unwrap();
        (view, recording, cache)
    }
}
fn ids(demands: &[Vec<ObjectId>]) -> usize {
    demands.iter().map(Vec::len).sum()
}

#[test]
fn directory_read_ahead_cases_stat_of_multi_leaf_directory_is_constant() {
    let flat = Flat::build();
    let (view, recording, cache) = flat.view(ALLOWANCE);
    let resident = view.with_client(Arc::new(CanonicalClient::resident(cache.clone())));

    // stat(flat): a lookup in the root and the facts of `flat` itself.
    let mark = recording.mark();
    VisitFacts::default()
        .supply(&view, &[Need::Name(1, name("flat"))], None)
        .unwrap();
    let stat_demands = recording.since(mark);
    // The root's path, flat's inode and attribute objects and flat's root
    // page are a handful of single objects; flat has more than 32 leaves.
    assert!(
        ids(&stat_demands) <= 16,
        "stat(flat) must not scan flat's leaves or children: {} objects in {} demands",
        ids(&stat_demands),
        stat_demands.len()
    );
    assert!(
        resident.list(FLAT, None, 1, usize::MAX).is_err(),
        "stat(flat) read no directory leaf of flat"
    );
    // Serial 3 shares an inode leaf with `flat` itself; these do not.
    for serial in [3 + FILES / 2, 2 + FILES] {
        assert!(
            resident.inode(serial).is_err(),
            "stat(flat) read no child inode page ({serial})"
        );
    }

    // Scattered single lookups: each reads its own path and a bounded sibling
    // window, never a bulk read-ahead of flat's leaves.
    for n in [10, 1_900, 3_700, 400] {
        let mark = recording.mark();
        VisitFacts::default()
            .supply(&view, &[Need::Name(FLAT, name(&file_name(n)))], None)
            .unwrap();
        let demands = recording.since(mark);
        assert!(
            ids(&demands) <= 12 && demands.iter().all(|demand| demand.len() <= 4),
            "random lookup {n}: {:?} objects per demand",
            demands.iter().map(Vec::len).collect::<Vec<_>>()
        );
        assert_eq!(
            view.stat(3 + n).unwrap().logical_len,
            content(n).len() as u64
        );
    }
    assert!(cache.diagnostics().unwrap().charged_cache_bytes <= ALLOWANCE);
}

#[test]
fn directory_read_ahead_cases_sequential_readdir_batches_continuations() {
    let flat = Flat::build();
    // What the whole directory lists, in one call over its own cold view.
    let (reference, _, _) = flat.view(ALLOWANCE);
    let expected = reference
        .list(FLAT, None, usize::MAX, usize::MAX)
        .unwrap()
        .entries;
    assert_eq!(expected.len() as u64, FILES);
    let built: Vec<(String, u64)> = (0..FILES).map(|n| (file_name(n), 3 + n)).collect();
    let listed: Vec<(String, u64)> = expected
        .iter()
        .map(|(entry, serial)| (entry.as_str().to_owned(), *serial))
        .collect();
    assert_eq!(listed, built);

    let (view, recording, cache) = flat.view(ALLOWANCE);
    // The first page reads only what it needs.
    let mark = recording.mark();
    let first = view.list_after_bytes(FLAT, None, 100, 64 * 1024).unwrap();
    assert_eq!(first.entries.len(), 100);
    let first_demands = recording.since(mark);
    assert!(
        ids(&first_demands) <= 8,
        "the first page must not read ahead: {} objects",
        ids(&first_demands)
    );

    // Continuations, page by page as a `readdir` does.
    let mut observed = first.entries;
    let mut after = first.continuation.map(|n| n.as_bytes().to_vec());
    let mark = recording.mark();
    while let Some(cursor) = after {
        let page = view
            .list_after_bytes(FLAT, Some(&cursor), 100, 64 * 1024)
            .unwrap();
        assert!(page.entries.len() <= 100);
        observed.extend(page.entries);
        after = page.continuation.map(|n| n.as_bytes().to_vec());
    }
    assert_eq!(observed, expected, "item by item what `list` lists");

    let demands = recording.since(mark);
    let pages = ids(&demands);
    let distinct: BTreeSet<ObjectId> = demands.iter().flatten().copied().collect();
    assert_eq!(distinct.len(), pages, "every directory page is read once");
    assert!(pages >= 32, "flat has many leaves: {pages}");
    assert!(
        demands.iter().all(|demand| demand.len() <= 32),
        "each grouped demand holds at most 32 leaves: {:?}",
        demands.iter().map(Vec::len).collect::<Vec<_>>()
    );
    assert!(
        demands.len() <= pages.div_ceil(32) + 2,
        "{} continuation demands for {pages} leaves",
        demands.len()
    );
    assert!(cache.diagnostics().unwrap().charged_cache_bytes <= ALLOWANCE);
}

#[test]
fn directory_read_ahead_cases_sequential_stat_batches_siblings() {
    let flat = Flat::build();
    let (view, recording, cache) = flat.view(ALLOWANCE);
    let mark = recording.mark();
    for n in 0..FILES {
        VisitFacts::default()
            .supply(&view, &[Need::Name(FLAT, name(&file_name(n)))], None)
            .unwrap();
        assert_eq!(
            view.stat(3 + n).unwrap().logical_len,
            content(n).len() as u64,
            "file {n}"
        );
    }
    let demands = recording.since(mark);
    let sizes: Vec<usize> = demands.iter().map(Vec::len).collect();
    assert!(
        sizes.iter().all(|size| *size <= 256),
        "each grouped demand is bounded: {sizes:?}"
    );
    assert!(
        demands.len() <= 24,
        "a sequential stat of {FILES} files batches leaves: {} demands {sizes:?}",
        demands.len()
    );
    assert!(cache.diagnostics().unwrap().charged_cache_bytes <= ALLOWANCE);
}

#[test]
fn a_failed_sibling_page_does_not_fail_or_repeat_a_sequential_lookup() {
    let flat = Flat::build();
    // Discover a directory leaf and an inode leaf well past the original
    // 128 siblings, but inside the second (516-file) window.
    let (probe, log, _) = flat.view(ALLOWANCE);
    let serial = probe.child(FLAT, &name(&file_name(500))).unwrap().serial;
    let (dir, trace, _) = flat.view(ALLOWANCE);
    dir.list(FLAT, Some(&name(&file_name(499))), 1, 4096)
        .unwrap();
    let directory_leaf = *trace.since(0).last().unwrap().last().unwrap();
    let inode_leaf = *log.since(0).last().unwrap().last().unwrap();
    assert_eq!(serial, 503);
    assert_ne!(directory_leaf, inode_leaf);
    for missing in [directory_leaf, inode_leaf] {
        let (view, recording, _) = flat.view(ALLOWANCE);
        let lookup = |n| {
            VisitFacts::default()
                .supply(&view, &[Need::Name(FLAT, name(&file_name(n)))], None)
                .unwrap();
            assert_eq!(
                view.stat(3 + n).unwrap().logical_len,
                content(n).len() as u64
            );
        };
        lookup(0);
        let bytes = flat.store.objects.lock().unwrap().remove(&missing).unwrap();
        let mark = recording.mark();
        lookup(129);
        let requests = recording.since(mark);
        assert_eq!(
            requests
                .iter()
                .flatten()
                .filter(|&&id| id == missing)
                .count(),
            1,
            "{requests:?}"
        );
        flat.store.objects.lock().unwrap().insert(missing, bytes);
    }
}
