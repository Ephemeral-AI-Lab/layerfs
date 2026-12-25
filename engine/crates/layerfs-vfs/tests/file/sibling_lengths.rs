//! #356 F-032: a looked-up regular file's length is asked together with the
//! lengths of the files listed after it in the same base directory, in one
//! provider demand bounded by a window, so a tree walk's later lookups are
//! answered from memory. Public API over a content-built base.
use crate::common;
use common::{file, metadata, name, Store};
use layerfs_content::filesystem::{
    build_filesystem, scope_for_seed, DirectoryUpdate, FilesystemInput, FilesystemObjects,
    FilesystemResources, InodeUpdate,
};
use layerfs_content::object::inode_leaf::{InodeKind, InodeMetadata, InodeValue};
use layerfs_content::{AuthenticatedObjects, ContentError, ObjectId};
use layerfs_vfs::{
    BaseView, CanonicalCache, CanonicalClient, FileLengths, Need, VisitFacts, WorkspaceResult,
};
use std::sync::{atomic::Ordering, Arc, Mutex};

const FILES: u64 = 300;
/// The window: the looked-up file and this many listed after it.
const WINDOW: u64 = 128;

struct Counting {
    store: Store,
    /// Ids per demand, in order.
    demands: Mutex<Vec<usize>>,
}
impl FileLengths for Counting {
    fn file_length(&self, id: ObjectId) -> WorkspaceResult<u64> {
        self.demands.lock().unwrap().push(1);
        self.store.file_length(id)
    }
    fn file_lengths(&self, ids: &[ObjectId]) -> WorkspaceResult<Vec<u64>> {
        self.demands.lock().unwrap().push(ids.len());
        ids.iter().map(|id| self.store.file_length(*id)).collect()
    }
}

/// Root 1 holds directory 2, which holds files f000..f299 (serials 3..),
/// each with its own content.
fn base() -> (Store, BaseView, Arc<CanonicalCache>, Arc<Counting>) {
    let store = Store::default();
    let scope = scope_for_seed([12; 32]);
    let dir_meta = metadata(&store, InodeKind::Directory);
    let file_meta = metadata(&store, InodeKind::RegularFile);
    let mut inodes = vec![];
    for serial in 1..=2 {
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
    let mut changes = vec![];
    for n in 0..FILES {
        let root = file(&store, format!("file {n} of the sibling window").as_bytes());
        inodes.push(InodeUpdate {
            serial: 3 + n,
            value: InodeValue {
                kind: InodeKind::RegularFile,
                content_root: root,
                metadata_root: InodeMetadata::Root(file_meta),
                namespace_ref_count: 0,
            },
        });
        changes.push((name(&format!("f{n:03}")), Some(3 + n)));
    }
    let directories = vec![
        DirectoryUpdate {
            parent: 1,
            changes: vec![(name("dir"), Some(2))],
        },
        DirectoryUpdate { parent: 2, changes },
    ];
    let new: Vec<_> = (1..=2 + FILES).collect();
    let mut sink = store.clone();
    let mut objects = FilesystemObjects::new(&store, &mut sink);
    let input = FilesystemInput {
        base: None,
        scope,
        root_serial: 1,
        directories: &directories,
        inodes: &inodes,
        new_inodes: &new,
        resources: FilesystemResources::default(),
    };
    let root = build_filesystem(&mut objects, &input, None).unwrap().root;
    let lengths = Arc::new(Counting {
        store: store.clone(),
        demands: Mutex::new(vec![]),
    });
    let cache = Arc::new(CanonicalCache::new(8 * 1024 * 1024));
    let client = Arc::new(CanonicalClient::with_cache(
        Arc::new(store.clone()),
        Some(lengths.clone()),
        cache.clone(),
    ));
    let view = BaseView::open(client, root, scope).unwrap();
    (store, view, cache, lengths)
}

#[test]
fn a_lookup_supplies_its_siblings_lengths_in_one_demand() {
    let (_store, base, cache, lengths) = base();
    let resident = base.with_client(Arc::new(CanonicalClient::resident(cache.clone())));
    let mut facts = VisitFacts::default();
    facts
        .supply(&base, &[Need::Name(2, name("f000"))], None)
        .unwrap();
    // One demand: f000 and the WINDOW files listed after it.
    assert_eq!(*lengths.demands.lock().unwrap(), vec![1 + WINDOW as usize]);
    // Those answer from memory, with their own lengths; the next does not.
    for n in 0..=WINDOW {
        let stat = resident.stat(3 + n).unwrap();
        assert_eq!(
            stat.logical_len,
            format!("file {n} of the sibling window").len() as u64
        );
    }
    assert!(resident.stat(3 + WINDOW + 1).is_err());
    // A lookup whose length is remembered asks nothing more.
    let mut facts = VisitFacts::default();
    facts
        .supply(&base, &[Need::Name(2, name("f005"))], None)
        .unwrap();
    assert_eq!(lengths.demands.lock().unwrap().len(), 1);
    // Past the window, one more demand covers the next window, and the
    // listing's end bounds the last one.
    let mut facts = VisitFacts::default();
    facts
        .supply(&base, &[Need::Name(2, name("f129"))], None)
        .unwrap();
    let mut facts = VisitFacts::default();
    facts
        .supply(&base, &[Need::Name(2, name("f258"))], None)
        .unwrap();
    assert_eq!(
        *lengths.demands.lock().unwrap(),
        vec![129, 129, (FILES - 258) as usize]
    );
}

/// Cache pressure can evict lengths while the bounded sibling window remains.
#[test]
fn lookup_recovers_a_bound_sibling_after_its_length_is_evicted() {
    let (store, base, cache, lengths) = base();
    let lookup = |n: u64| {
        VisitFacts::default()
            .supply(&base, &[Need::Name(2, name(&format!("f{n:03}")))], None)
            .unwrap();
    };
    lookup(0);
    assert_eq!(*lengths.demands.lock().unwrap(), [129]);
    let reader = CanonicalClient::with_cache(Arc::new(store.clone()), None, cache.clone());
    for byte in 1..=3 {
        let object =
            layerfs_content::object::encode_bytes_object(&vec![byte; 3 * 1024 * 1024]).unwrap();
        let id = ObjectId::for_bytes(&object);
        store.objects.lock().unwrap().insert(id, object);
        reader.read_canonical(id).unwrap();
    }
    let f005 = base.inode(3 + 5).unwrap().value.content_root;
    let resident_client = Arc::new(CanonicalClient::resident(cache.clone()));
    let resident = base.with_client(resident_client.clone());
    // Distinguish eviction of the length itself from missing inode metadata.
    assert!(resident_client.file_length(f005).is_err());
    lookup(5);
    assert_eq!(*lengths.demands.lock().unwrap(), [129]);
    assert_eq!(
        resident.stat(3 + 5).unwrap().logical_len,
        "file 5 of the sibling window".len() as u64,
    );
    // A name outside that window still falls back to the normal length demand.
    lookup(200);
    assert_eq!(lengths.demands.lock().unwrap().len(), 2);
    assert!(cache.diagnostics().unwrap().charged_cache_bytes <= 8 * 1024 * 1024);
}

fn stat(base: &BaseView, serial: u64) -> WorkspaceResult<()> {
    VisitFacts::default().supply(base, &[Need::Inode(serial)], None)
}

/// A walk repeated by inode number looks nothing up: the lengths that gave
/// way to file bodies since come many at a time as well.
#[test]
fn a_stat_supplies_the_lengths_of_the_files_after_it_in_one_demand() {
    let (store, base, cache, lengths) = base();
    let resident = base.with_client(Arc::new(CanonicalClient::resident(cache.clone())));
    // f000 and those after it, as far as its page of the inode table goes.
    stat(&base, 3).unwrap();
    let first = lengths.demands.lock().unwrap()[0] as u64;
    assert!(first > 1 && first <= WINDOW, "{first}");
    for n in 0..first {
        let expected = format!("file {n} of the sibling window").len() as u64;
        assert_eq!(resident.stat(3 + n).unwrap().logical_len, expected);
    }
    assert!(resident.stat(3 + first).is_err());
    // A walk over all of them asks each length once.
    for n in 0..FILES {
        stat(&base, 3 + n).unwrap();
    }
    let demands = std::mem::take(&mut *lengths.demands.lock().unwrap());
    assert_eq!(demands.iter().sum::<usize>(), FILES as usize);
    assert!(demands.len() < 10, "{demands:?}");
    assert!(cache.diagnostics().unwrap().charged_cache_bytes <= 8 * 1024 * 1024);
    // A cache without room for lengths nobody asked for asks for the one.
    let small = base.with_client(Arc::new(CanonicalClient::with_cache(
        Arc::new(store.clone()),
        Some(lengths.clone()),
        Arc::new(CanonicalCache::new(1024 * 1024)),
    )));
    stat(&small, 3).unwrap();
    assert_eq!(*lengths.demands.lock().unwrap(), vec![1]);
}

#[test]
fn a_length_that_fails_fails_its_own_stat_and_no_other() {
    let (store, base, _, lengths) = base();
    let root = base.inode(4).unwrap().value.content_root;
    store.lengths.lock().unwrap().remove(&root);
    stat(&base, 3).unwrap();
    // The common demand, then the file's own.
    let demands = lengths.demands.lock().unwrap().clone();
    assert!(demands.len() == 2 && demands[1] == 1, "{demands:?}");
    assert!(stat(&base, 4).is_err());
    stat(&base, 5).unwrap();
}

/// The memo of inode values keeps a file's length apart from the cache.
#[test]
fn a_lookup_asks_no_length_that_the_inode_memo_still_knows() {
    let (store, base, cache, lengths) = base();
    let last = format!("f{:03}", FILES - 1);
    let look_up = || {
        VisitFacts::default()
            .supply(&base, &[Need::Name(2, name(&last))], None)
            .unwrap();
    };
    look_up();
    assert_eq!(*lengths.demands.lock().unwrap(), vec![1]);
    // Bodies of more than the allowance take the place of the length.
    let reader = CanonicalClient::with_cache(Arc::new(store.clone()), None, cache.clone());
    for body in 1..=3 {
        let object =
            layerfs_content::object::encode_bytes_object(&vec![body; 3 * 1024 * 1024]).unwrap();
        let id = ObjectId::for_bytes(&object);
        store.objects.lock().unwrap().insert(id, object);
        reader.read_canonical(id).unwrap();
    }
    let resident = base.with_client(Arc::new(CanonicalClient::resident(cache.clone())));
    assert!(resident.stat(2 + FILES).is_err());
    look_up();
    assert_eq!(*lengths.demands.lock().unwrap(), vec![1]);
}

#[test]
fn sibling_small_file_prefetch_ramps_1_8_32_128_and_resets_on_non_sequential_read() {
    let (_store, base, cache, _lengths) = base();
    // Supply all three windows out of order: the group still follows names.
    for start in ["f129", "f258", "f000"] {
        let mut facts = VisitFacts::default();
        facts
            .supply(&base, &[Need::Name(2, name(start))], None)
            .unwrap();
    }
    let read_one = |n: u64| {
        let mut buf = Vec::new();
        base.plan_read(3 + n, 0, 4096)
            .unwrap()
            .emit(&mut buf)
            .unwrap();
        assert_eq!(buf, format!("file {n} of the sibling window").as_bytes());
    };
    let payload_batches = || cache.diagnostics().unwrap().payload_batches;
    let b0 = payload_batches();

    // 1st file (f000): fetches 1 (no speculative prefetch yet).
    read_one(0);
    assert_eq!(payload_batches() - b0, 1);

    // 2nd sequential file (f001): triggers batch of 8 (f001..=f008).
    read_one(1);
    assert_eq!(payload_batches() - b0, 2);
    for n in 2..=8 {
        read_one(n);
    }
    assert_eq!(
        payload_batches() - b0,
        2,
        "f002..=f008 must be served from the 8-file batch"
    );

    // Next sequential miss (f009): ramps to 32 (f009..=f040).
    read_one(9);
    assert_eq!(payload_batches() - b0, 3);
    for n in 10..=40 {
        read_one(n);
    }
    assert_eq!(
        payload_batches() - b0,
        3,
        "f010..=f040 must be served from the 32-file batch"
    );

    // Next sequential miss (f041): ramps to 128 (f041..=f168).
    read_one(41);
    assert_eq!(payload_batches() - b0, 4);
    for n in 42..=168 {
        read_one(n);
    }
    assert_eq!(
        payload_batches() - b0,
        4,
        "f042..=f168 must be served from the 128-file batch"
    );

    // Non-sequential jump to f200: resets ramp to 8 and fetches 1 only.
    read_one(200);
    assert_eq!(payload_batches() - b0, 5);
    // f201 (sequential after f200) prefetches 8 (f201..=f208), NOT 128!
    read_one(201);
    assert_eq!(payload_batches() - b0, 6);
    for n in 202..=208 {
        read_one(n);
    }
    assert_eq!(payload_batches() - b0, 6);
    // f209 must miss (proving the jump reset ramp from 128 back to 8).
    read_one(209);
    assert_eq!(payload_batches() - b0, 7);
}

#[test]
fn sibling_prefetch_keeps_only_the_demanded_objects_failure() {
    for demanded_missing in [false, true] {
        let (store, base, _, _) = base();
        let mut facts = VisitFacts::default();
        facts
            .supply(&base, &[Need::Name(2, name("f000"))], None)
            .unwrap();
        let serial = if demanded_missing { 4 } else { 5 };
        let root = base.inode(serial).unwrap().value.content_root;
        store.objects.lock().unwrap().remove(&root);
        let mut bytes = Vec::new();
        base.plan_read(3, 0, 4096)
            .unwrap()
            .emit(&mut bytes)
            .unwrap();
        let before = store.batches.load(Ordering::Relaxed);
        let answer = base.plan_read(4, 0, 4096);
        assert_eq!(store.batches.load(Ordering::Relaxed) - before, 1);

        if demanded_missing {
            assert!(matches!(answer, Err(ContentError::MissingObject)));
        } else {
            bytes.clear();
            answer.unwrap().emit(&mut bytes).unwrap();
            assert_eq!(bytes, b"file 1 of the sibling window");
            assert_eq!(store.batches.load(Ordering::Relaxed) - before, 1);
            assert!(matches!(
                base.plan_read(5, 0, 4096),
                Err(ContentError::MissingObject)
            ));
        }
    }
}

#[test]
fn object_batches_distinguish_whole_files_chunks_and_metadata() {
    let store = Store::default();
    let whole = file(&store, b"a complete file");
    let bytes = layerfs_content::file::mapping::encode_chunk_object(b"a chunk").unwrap();
    let chunk = ObjectId::for_bytes(&bytes);
    store.objects.lock().unwrap().insert(chunk, bytes);
    let metadata = metadata(&store, InodeKind::RegularFile);
    let reader = CanonicalClient::new(Arc::new(store), 0);
    reader
        .read_canonical_batch(&[whole, chunk, metadata])
        .unwrap();
    let mixed = reader.diagnostics().unwrap();
    assert_eq!(mixed.upstream_batches, 1);
    assert_eq!(mixed.payload_batches, 1);
    assert_eq!(mixed.metadata_batches, 1);

    reader.read_canonical(chunk).unwrap();
    let chunk_only = reader.diagnostics().unwrap();
    assert_eq!(chunk_only.upstream_batches, 2);
    assert_eq!(chunk_only.payload_batches, 1);
    assert_eq!(chunk_only.metadata_batches, 1);
}

#[test]
fn dual_window_relist_merges_without_duplicates_and_respects_cross_dir_identical_roots() {
    let store = Store::default();
    let scope = scope_for_seed([19; 32]);
    let dir_meta = metadata(&store, InodeKind::Directory);
    let file_meta = metadata(&store, InodeKind::RegularFile);
    let mut inodes = vec![];
    for serial in 1..=3 {
        inodes.push(InodeUpdate {
            serial,
            value: InodeValue {
                kind: InodeKind::Directory,
                content_root: ObjectId::for_bytes(format!("dir-{serial}").as_bytes()),
                metadata_root: InodeMetadata::Root(dir_meta),
                namespace_ref_count: 0,
            },
        });
    }
    // Shared content root present in both dir A (serial 2) and dir B (serial 3).
    let shared_root = file(&store, b"identical small payload across dirs");
    let mut dir_a = vec![];
    let mut dir_b = vec![];
    let mut next_serial = 4_u64;
    for i in 0..16_u64 {
        let root_a = if i == 1 {
            shared_root
        } else {
            file(&store, format!("dir-a-file-{i:02}").as_bytes())
        };
        inodes.push(InodeUpdate {
            serial: next_serial,
            value: InodeValue {
                kind: InodeKind::RegularFile,
                content_root: root_a,
                metadata_root: InodeMetadata::Root(file_meta),
                namespace_ref_count: 0,
            },
        });
        dir_a.push((name(&format!("a{i:02}")), Some(next_serial)));
        next_serial += 1;
    }
    let b_start = next_serial;
    for i in 0..16_u64 {
        let root_b = if i == 1 {
            shared_root
        } else {
            file(&store, format!("dir-b-file-{i:02}").as_bytes())
        };
        inodes.push(InodeUpdate {
            serial: next_serial,
            value: InodeValue {
                kind: InodeKind::RegularFile,
                content_root: root_b,
                metadata_root: InodeMetadata::Root(file_meta),
                namespace_ref_count: 0,
            },
        });
        dir_b.push((name(&format!("b{i:02}")), Some(next_serial)));
        next_serial += 1;
    }
    let directories = vec![
        DirectoryUpdate {
            parent: 1,
            changes: vec![(name("da"), Some(2)), (name("db"), Some(3))],
        },
        DirectoryUpdate {
            parent: 2,
            changes: dir_a,
        },
        DirectoryUpdate {
            parent: 3,
            changes: dir_b,
        },
    ];
    let new: Vec<_> = (1..next_serial).collect();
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
    let cache = Arc::new(CanonicalCache::new(8 * 1024 * 1024));
    let client = Arc::new(CanonicalClient::with_cache(
        Arc::new(store.clone()),
        Some(Arc::new(store)),
        cache.clone(),
    ));
    let base = BaseView::open(client, root, scope).unwrap();

    // Supply overlapping windows and distinct bindings with identical payloads.
    // Re-listing a directory does not add duplicate charges.
    let mut facts = VisitFacts::default();
    facts
        .supply(&base, &[Need::Name(3, name("b00"))], None)
        .unwrap();
    let charged_after_b = cache.diagnostics().unwrap().charged_cache_bytes;
    let mut facts = VisitFacts::default();
    facts
        .supply(&base, &[Need::Name(3, name("b02"))], None)
        .unwrap();
    assert_eq!(
        cache.diagnostics().unwrap().charged_cache_bytes,
        charged_after_b,
        "overlapping re-list of the same directory must not duplicate sibling entries"
    );
    let mut facts = VisitFacts::default();
    facts
        .supply(&base, &[Need::Name(2, name("a00"))], None)
        .unwrap();

    // Reading b00 -> b01 (shared_root) -> b02..b08 follows dir B's names.
    let before = cache.diagnostics().unwrap().payload_batches;
    let mut out = Vec::new();
    base.plan_read(b_start, 0, 4096)
        .unwrap()
        .emit(&mut out)
        .unwrap();
    assert_eq!(out, b"dir-b-file-00");
    out.clear();
    base.plan_read(b_start + 1, 0, 4096)
        .unwrap()
        .emit(&mut out)
        .unwrap();
    assert_eq!(out, b"identical small payload across dirs");
    assert_eq!(cache.diagnostics().unwrap().payload_batches - before, 2);
    // b02..b08 were prefetched with b01 in dir B!
    for i in 2..=8_u64 {
        out.clear();
        base.plan_read(b_start + i, 0, 4096)
            .unwrap()
            .emit(&mut out)
            .unwrap();
        assert_eq!(out, format!("dir-b-file-{i:02}").as_bytes());
    }
    assert_eq!(
        cache.diagnostics().unwrap().payload_batches - before,
        2,
        "shared root in dir B must prefetch dir B siblings, not jump to dir A"
    );
}

#[test]
fn sibling_group_budget_is_bounded_to_one_sixteenth_and_store_service_16mib_works() {
    // Allowances for sibling names and indexes: 1 MiB at 16 MiB,
    // and 256 KiB at the 4 MiB minimum.
    let (_store, _base_default, _cache, _lengths) = base();
    let store = Store::default();
    let scope = scope_for_seed([29; 32]);
    let dir_meta = metadata(&store, InodeKind::Directory);
    let file_meta = metadata(&store, InodeKind::RegularFile);
    let dirs = 60_u64;
    let per_dir = 100_u64; // 6,000 total exceed the group allowance at 4 MiB.
    let mut inodes = vec![InodeUpdate {
        serial: 1,
        value: InodeValue {
            kind: InodeKind::Directory,
            content_root: ObjectId::for_bytes(b"budget-root"),
            metadata_root: InodeMetadata::Root(dir_meta),
            namespace_ref_count: 0,
        },
    }];
    let mut root_changes = vec![];
    let mut directories = vec![];
    let mut next_serial = 2_u64;
    let mut dir_serials = vec![];
    for d in 0..dirs {
        let ds = next_serial;
        next_serial += 1;
        dir_serials.push(ds);
        inodes.push(InodeUpdate {
            serial: ds,
            value: InodeValue {
                kind: InodeKind::Directory,
                content_root: ObjectId::for_bytes(format!("budget-dir-{d}").as_bytes()),
                metadata_root: InodeMetadata::Root(dir_meta),
                namespace_ref_count: 0,
            },
        });
        root_changes.push((name(&format!("d{d:02}")), Some(ds)));
        let mut entries = vec![];
        for f in 0..per_dir {
            let fs = next_serial;
            next_serial += 1;
            let root = file(&store, format!("d{d:02}-f{f:02}").as_bytes());
            inodes.push(InodeUpdate {
                serial: fs,
                value: InodeValue {
                    kind: InodeKind::RegularFile,
                    content_root: root,
                    metadata_root: InodeMetadata::Root(file_meta),
                    namespace_ref_count: 0,
                },
            });
            entries.push((name(&format!("f{f:02}")), Some(fs)));
        }
        directories.push(DirectoryUpdate {
            parent: ds,
            changes: entries,
        });
    }
    directories.insert(
        0,
        DirectoryUpdate {
            parent: 1,
            changes: root_changes,
        },
    );
    let new: Vec<_> = (1..next_serial).collect();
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

    for allowance in [4 * 1024 * 1024, 16 * 1024 * 1024] {
        let cache = Arc::new(CanonicalCache::new(allowance));
        let client = Arc::new(CanonicalClient::with_cache(
            Arc::new(store.clone()),
            Some(Arc::new(store.clone())),
            cache.clone(),
        ));
        let view = BaseView::open(client, root, scope).unwrap();
        for &ds in &dir_serials {
            let mut facts = VisitFacts::default();
            facts
                .supply(&view, &[Need::Name(ds, name("f00"))], None)
                .unwrap();
        }
        let work = cache.diagnostics().unwrap();
        assert!(
            work.charged_cache_bytes <= allowance,
            "allowance={allowance} charged={}",
            work.charged_cache_bytes
        );
        // On a 4 MiB cache, 6,000 entries exceed the sibling-byte cap, so the
        // oldest directory (d00) was evicted from sibling tracking and falls
        // back to single-file reads, while the newest directory (d59) ramps.
        if allowance == 4 * 1024 * 1024 {
            let d00_first = dir_serials[0] + 1;
            let b0 = cache.diagnostics().unwrap().payload_batches;
            for f in 0..3_u64 {
                let mut buf = Vec::new();
                view.plan_read(d00_first + f, 0, 4096)
                    .unwrap()
                    .emit(&mut buf)
                    .unwrap();
            }
            assert_eq!(
                cache.diagnostics().unwrap().payload_batches - b0,
                3,
                "evicted oldest directory group must fall back to single-file reads"
            );
        }
        // Newest directory (d59) is retained at both 4 MiB and 16 MiB and ramps.
        let d59_first = *dir_serials.last().unwrap() + 1;
        let b1 = cache.diagnostics().unwrap().payload_batches;
        for f in 0..9_u64 {
            let mut buf = Vec::new();
            view.plan_read(d59_first + f, 0, 4096)
                .unwrap()
                .emit(&mut buf)
                .unwrap();
        }
        assert_eq!(
            cache.diagnostics().unwrap().payload_batches - b1,
            2,
            "newest directory must prefetch 1 + 8 on 9 sequential reads (allowance={allowance})"
        );
        // Walking to the end of d58 (100 files -> ramp reaches 128) and then
        // opening f00 of d57 carries the ramp across, fetching all 100 files of
        // d57 in a single payload batch (A2b).
        let d58_first = dir_serials[dirs as usize - 2] + 1;
        for f in 0..per_dir {
            let mut buf = Vec::new();
            view.plan_read(d58_first + f, 0, 4096)
                .unwrap()
                .emit(&mut buf)
                .unwrap();
        }
        let d57_first = dir_serials[dirs as usize - 3] + 1;
        let b2 = cache.diagnostics().unwrap().payload_batches;
        for f in 0..per_dir {
            let mut buf = Vec::new();
            view.plan_read(d57_first + f, 0, 4096)
                .unwrap()
                .emit(&mut buf)
                .unwrap();
        }
        assert_eq!(
            cache.diagnostics().unwrap().payload_batches - b2,
            1,
            "cross-directory ramp carry-over must fetch all 100 files of d57 in 1 batch"
        );
    }
}

#[test]
fn object_too_large_for_the_unreserved_cache_bypasses_retention() {
    let (store, base, cache, _) = base();
    let allowance = 8 * 1024 * 1024;
    VisitFacts::default()
        .supply(&base, &[Need::Name(2, name("f000"))], None)
        .unwrap();

    // This charge fits the total allowance, but is less than 256 bytes away
    // from its limit. Even one remembered sibling group takes more space.
    let object = layerfs_content::object::encode_bytes_object(&vec![0; allowance - 512]).unwrap();
    let id = ObjectId::for_bytes(&object);
    let bytes = object.len();
    store.objects.lock().unwrap().insert(id, object);
    let reader = CanonicalClient::with_cache(Arc::new(store), None, cache.clone());
    let before = cache.diagnostics().unwrap();
    for _ in 0..2 {
        assert_eq!(reader.read_canonical(id).unwrap().len(), bytes);
        let work = cache.diagnostics().unwrap();
        assert_eq!(work.charged_cache_bytes, before.charged_cache_bytes);
        assert_eq!(work.evictions, before.evictions);
    }
    assert_eq!(
        cache.diagnostics().unwrap().upstream_batches - before.upstream_batches,
        2
    );
}

#[test]
fn probation_caps_speculative_payloads_to_one_quarter_and_promotes_on_second_hit() {
    // Build a directory with 500 distinct 4 KiB files (~2 MiB total) and run
    // against a 4 MiB cache (probation cap = 1 MiB, so ~240 4 KiB files fit in
    // probation while >= 3 MiB stays protected for normal LRU entries).
    let store = Store::default();
    let scope = scope_for_seed([41; 32]);
    let dir_meta = metadata(&store, InodeKind::Directory);
    let file_meta = metadata(&store, InodeKind::RegularFile);
    let total_files = 500_u64;
    let mut inodes = vec![
        InodeUpdate {
            serial: 1,
            value: InodeValue {
                kind: InodeKind::Directory,
                content_root: ObjectId::for_bytes(b"prob-root"),
                metadata_root: InodeMetadata::Root(dir_meta),
                namespace_ref_count: 0,
            },
        },
        InodeUpdate {
            serial: 2,
            value: InodeValue {
                kind: InodeKind::Directory,
                content_root: ObjectId::for_bytes(b"prob-dir"),
                metadata_root: InodeMetadata::Root(dir_meta),
                namespace_ref_count: 0,
            },
        },
    ];
    let mut dir_changes = vec![];
    let mut file_roots = vec![];
    for n in 0..total_files {
        let mut payload = vec![b'a' + (n % 26) as u8; 4096];
        let tag = n.to_le_bytes();
        payload[..8].copy_from_slice(&tag);
        let root = file(&store, &payload);
        file_roots.push(root);
        inodes.push(InodeUpdate {
            serial: 3 + n,
            value: InodeValue {
                kind: InodeKind::RegularFile,
                content_root: root,
                metadata_root: InodeMetadata::Root(file_meta),
                namespace_ref_count: 0,
            },
        });
        dir_changes.push((name(&format!("p{n:04}")), Some(3 + n)));
    }
    let directories = vec![
        DirectoryUpdate {
            parent: 1,
            changes: vec![(name("d"), Some(2))],
        },
        DirectoryUpdate {
            parent: 2,
            changes: dir_changes,
        },
    ];
    let new: Vec<_> = (1..=2 + total_files).collect();
    let mut sink = store.clone();
    let mut objects = FilesystemObjects::new(&store, &mut sink);
    let fs_root = build_filesystem(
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

    let allowance = 4 * 1024 * 1024;
    let cache = Arc::new(CanonicalCache::new(allowance));
    let client = Arc::new(CanonicalClient::with_cache(
        Arc::new(store.clone()),
        Some(Arc::new(store.clone())),
        cache.clone(),
    ));
    let view = BaseView::open(client.clone(), fs_root, scope).unwrap();
    // Seed ~2.5 MiB of normal-segment objects (well below 3/4 = 3 MiB) so
    // probation hitting its 1/4 = 1 MiB ceiling must evict ONLY probation
    // entries and preserve normal objects (metadata_redemands == 0).
    let mut protected_ids = vec![];
    for i in 0..100_u32 {
        let mut blob = vec![0x5a_u8; 20 * 1024];
        blob[..4].copy_from_slice(&i.to_le_bytes());
        let id = file(&store, &blob);
        protected_ids.push(id);
        let _ = client.read_canonical(id).unwrap();
    }

    // List all 500 files into dir 2's sibling group.
    for start in [0, 129, 258, 387] {
        let mut facts = VisitFacts::default();
        facts
            .supply(&view, &[Need::Name(2, name(&format!("p{start:04}")))], None)
            .unwrap();
    }

    let read_file = |n: u64| {
        let mut buf = Vec::new();
        view.plan_read(3 + n, 0, 8192)
            .unwrap()
            .emit(&mut buf)
            .unwrap();
        assert_eq!(buf.len(), 4096);
    };

    // Read p0000 -> p0001 (triggers 8-file probation batch: p0001..=p0008).
    read_file(0);
    read_file(1);
    // Read p0002 TWICE: 1st hit marks used in probation, 2nd hit promotes to normal LRU!
    read_file(2);
    read_file(2);
    // Read p0003 ONCE: 1st hit marks used in probation, NOT promoted.
    read_file(3);
    // Leave p0004..=p0008 unread in probation, then walk p0010..p0450 (~1.8 MiB
    // > 1 MiB probation cap) so p0004..=p0008 are evicted unused while
    // protected normal-segment objects stay untouched.
    for n in 10..450_u64 {
        read_file(n);
    }

    let after_walk = cache.diagnostics().unwrap();
    assert!(after_walk.charged_cache_bytes <= allowance);
    assert!(
        after_walk.speculative_unused_evictions >= 5,
        "unread probation entries must increment speculative_unused_evictions, got {}",
        after_walk.speculative_unused_evictions
    );
    // Protected normal-segment objects must STILL be resident (0 redemands)!
    let hits_before = after_walk.cache_hits;
    for &id in &protected_ids {
        let _ = client.read_canonical(id).unwrap();
    }
    let after_check = cache.diagnostics().unwrap();
    assert_eq!(
        after_check.cache_hits - hits_before,
        protected_ids.len() as u64,
        "probation churn past 1/4 cap must not evict protected normal-segment entries"
    );
    assert_eq!(after_check.metadata_redemands, 0);

    // p0002 (promoted on 2nd hit) must STILL be cached, whereas p0003 (only 1
    // hit, stayed in FIFO probation) was evicted by probation churn!
    let batches_before = after_check.payload_batches;
    read_file(2);
    assert_eq!(
        cache.diagnostics().unwrap().payload_batches,
        batches_before,
        "2nd-hit promoted p0002 must survive probation churn in normal LRU"
    );
    read_file(3);
    assert_eq!(
        cache.diagnostics().unwrap().payload_batches,
        batches_before + 1,
        "1-hit p0003 must have been evicted from FIFO probation"
    );

    read_file(450);
    read_file(451); // Leave the new eight-file batch's siblings unread.
    let batches = cache.diagnostics().unwrap().payload_batches;
    let first = client.read_canonical_shared(file_roots[452]).unwrap();
    let second = client.read_canonical_shared(file_roots[452]).unwrap();
    assert!(Arc::ptr_eq(&first, &second));
    assert_eq!(cache.diagnostics().unwrap().payload_batches, batches);
    let before_pressure = cache.diagnostics().unwrap().speculative_unused_evictions;
    let object =
        layerfs_content::object::encode_bytes_object(&vec![0; allowance - 100 * 1024]).unwrap();
    let pressure = ObjectId::for_bytes(&object);
    store.objects.lock().unwrap().insert(pressure, object);
    client.read_canonical(pressure).unwrap();
    let after_pressure = cache.diagnostics().unwrap();
    assert!(after_pressure.charged_cache_bytes <= allowance);
    assert!(after_pressure.speculative_unused_evictions > before_pressure);
}
