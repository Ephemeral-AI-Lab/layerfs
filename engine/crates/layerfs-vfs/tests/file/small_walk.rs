//! #412: a walk over folders of small files goes on past the larger files it
//! reads on its way: the first file of the next folder comes with those after
//! it, as it does when the folder before held small files only.
use crate::common;
use common::{file, metadata, name, Store};
use layerfs_content::filesystem::{
    build_filesystem, scope_for_seed, DirectoryUpdate, FilesystemInput, FilesystemObjects,
    FilesystemResources, InodeUpdate,
};
use layerfs_content::object::inode_leaf::{InodeKind, InodeMetadata, InodeValue};
use layerfs_content::ObjectId;
use layerfs_vfs::{BaseView, CanonicalCache, CanonicalClient, Need, VisitFacts};
use std::sync::Arc;

/// Small files of a folder; its last file by name is `large`.
const SMALL: u64 = 16;

struct Folders {
    view: BaseView,
    cache: Arc<CanonicalCache>,
}

/// Folders 2 and 3, each with `f00` to `f15` of a few bytes and `large` of 20
/// KiB, serials from 4 on.
fn folders() -> Folders {
    let store = Store::default();
    let scope = scope_for_seed([42; 32]);
    let (folder, regular) = (
        metadata(&store, InodeKind::Directory),
        metadata(&store, InodeKind::RegularFile),
    );
    let inode = |serial, kind, content_root, metadata| InodeUpdate {
        serial,
        value: InodeValue {
            kind,
            content_root,
            metadata_root: InodeMetadata::Root(metadata),
            namespace_ref_count: 0,
        },
    };
    let mut inodes: Vec<_> = (1..=3_u64)
        .map(|serial| {
            let root = ObjectId::for_bytes(format!("folder-{serial}").as_bytes());
            inode(serial, InodeKind::Directory, root, folder)
        })
        .collect();
    let mut directories = vec![DirectoryUpdate {
        parent: 1,
        changes: vec![(name("a"), Some(2)), (name("b"), Some(3))],
    }];
    for parent in 2..=3 {
        let mut changes = vec![];
        for n in 0..=SMALL {
            let serial = inodes.len() as u64 + 1;
            let (called, bytes) = if n < SMALL {
                (format!("f{n:02}"), text(serial))
            } else {
                ("large".to_owned(), vec![parent as u8; 20 * 1024])
            };
            inodes.push(inode(
                serial,
                InodeKind::RegularFile,
                file(&store, &bytes),
                regular,
            ));
            changes.push((name(&called), Some(serial)));
        }
        directories.push(DirectoryUpdate { parent, changes });
    }
    let new: Vec<_> = (1..=inodes.len() as u64).collect();
    let mut sink = store.clone();
    let root = build_filesystem(
        &mut FilesystemObjects::new(&store, &mut sink),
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
    let lengths = Arc::new(store.clone());
    let client = CanonicalClient::with_cache(Arc::new(store), Some(lengths), cache.clone());
    let view = BaseView::open(Arc::new(client), root, scope).unwrap();
    Folders { view, cache }
}

fn text(serial: u64) -> Vec<u8> {
    format!("the small file {serial}").into_bytes()
}

impl Folders {
    /// Looks the first file of `folder` up and reads its files `range` (16 is
    /// `large`) in order; answers how many payload batches that took.
    fn walk(&self, folder: u64, range: std::ops::RangeInclusive<u64>) -> u64 {
        VisitFacts::default()
            .supply(&self.view, &[Need::Name(folder, name("f00"))], None)
            .unwrap();
        let batches = || self.cache.diagnostics().unwrap().payload_batches;
        let before = batches();
        for n in range {
            let serial = 4 + (folder - 2) * (SMALL + 1) + n;
            let mut out = Vec::new();
            let read = self.view.plan_read(serial, 0, 128 * 1024).unwrap();
            read.emit(&mut out).unwrap();
            if n < SMALL {
                assert_eq!(out, text(serial));
            } else {
                assert_eq!(out, vec![folder as u8; 20 * 1024]);
            }
        }
        batches() - before
    }
}

#[test]
fn a_walk_goes_on_past_a_larger_file() {
    let folders = folders();
    // The first file alone, then 8, then the other 7, then the large one.
    assert_eq!(folders.walk(2, 0..=SMALL), 4);
    // The walk finished the folder before: all 16 in one, and the large one.
    assert_eq!(folders.walk(3, 0..=SMALL), 2);
}

#[test]
fn a_folder_left_early_starts_the_next_one_anew() {
    let folders = folders();
    assert_eq!(folders.walk(2, 0..=9), 3);
    assert_eq!(folders.walk(2, SMALL..=SMALL), 1);
    // Its small files were not read to the end: one alone, 8, the other 7.
    assert_eq!(folders.walk(3, 0..=SMALL - 1), 3);
}

struct RemoteSiblings {
    inner: Arc<Store>,
    prefer: bool,
}

impl layerfs_vfs::SiblingReads for RemoteSiblings {
    fn read_siblings(
        &self,
        ids: &[ObjectId],
    ) -> layerfs_content::ContentResult<Vec<layerfs_content::ContentResult<Vec<u8>>>> {
        use layerfs_content::AuthenticatedObjects;
        self.inner.read_canonical_each(ids)
    }
    fn prefers_sibling_batches(&self) -> bool {
        self.prefer
    }
}

fn medium_folder(prefer: bool) -> (Folders, Vec<(u64, Vec<u8>)>) {
    let store = Arc::new(Store::default());
    let scope = scope_for_seed([43; 32]);
    let (folder, regular) = (
        metadata(store.as_ref(), InodeKind::Directory),
        metadata(store.as_ref(), InodeKind::RegularFile),
    );
    let mut inodes = vec![InodeUpdate {
        serial: 1,
        value: InodeValue {
            kind: InodeKind::Directory,
            content_root: ObjectId::for_bytes(b"med-root"),
            metadata_root: InodeMetadata::Root(folder),
            namespace_ref_count: 0,
        },
    }];
    let mut changes = Vec::new();
    let mut expected = Vec::new();
    for idx in 0..10_u64 {
        let serial = idx + 2;
        let payload = vec![idx as u8 + 1; 12 * 1024];
        inodes.push(InodeUpdate {
            serial,
            value: InodeValue {
                kind: InodeKind::RegularFile,
                content_root: file(store.as_ref(), &payload),
                metadata_root: InodeMetadata::Root(regular),
                namespace_ref_count: 0,
            },
        });
        changes.push((name(&format!("m{idx:02}.h")), Some(serial)));
        expected.push((serial, payload));
    }
    let new: Vec<_> = (1..=inodes.len() as u64).collect();
    let mut sink = (*store).clone();
    let root = build_filesystem(
        &mut FilesystemObjects::new(store.as_ref(), &mut sink),
        &FilesystemInput {
            base: None,
            scope,
            root_serial: 1,
            directories: &[DirectoryUpdate { parent: 1, changes }],
            inodes: &inodes,
            new_inodes: &new,
            resources: FilesystemResources::default(),
        },
        None,
    )
    .unwrap()
    .root;
    let cache = Arc::new(CanonicalCache::new(8 * 1024 * 1024));
    let client = CanonicalClient::with_cache(store.clone(), Some(store.clone()), cache.clone())
        .with_sibling_reads(Arc::new(RemoteSiblings {
            inner: store,
            prefer,
        }));
    let view = BaseView::open(Arc::new(client), root, scope).unwrap();
    (Folders { view, cache }, expected)
}

#[test]
fn pg_medium_sibling_batch_collapses_12k_reads_only_when_preferred() {
    let run = |prefer| {
        let (folders, files) = medium_folder(prefer);
        VisitFacts::default()
            .supply(&folders.view, &[Need::Name(1, name("m00.h"))], None)
            .unwrap();
        let before = folders.cache.diagnostics().unwrap().payload_batches;
        for (serial, expected) in files {
            let mut out = Vec::new();
            folders
                .view
                .plan_read(serial, 0, 128 * 1024)
                .unwrap()
                .emit(&mut out)
                .unwrap();
            assert_eq!(out, expected);
        }
        folders.cache.diagnostics().unwrap().payload_batches - before
    };
    assert_eq!(run(false), 10);
    assert_eq!(run(true), 2);
}

fn prng_bytes(seed: u64, len: usize) -> Vec<u8> {
    let mut x = 0x9E37_79B9_7F4A_7C15 ^ (seed.wrapping_add(1).wrapping_mul(0xBF58_476D_1CE4_E5B9));
    let mut out = Vec::with_capacity(len);
    while out.len() < len {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        out.extend_from_slice(&x.to_le_bytes());
    }
    out.truncate(len);
    out
}

#[test]
fn pg_large_files_do_not_prime_medium_cohort() {
    let store = Arc::new(Store::default());
    let scope = scope_for_seed([44; 32]);
    let (folder, regular) = (
        metadata(store.as_ref(), InodeKind::Directory),
        metadata(store.as_ref(), InodeKind::RegularFile),
    );
    let mut inodes = vec![InodeUpdate {
        serial: 1,
        value: InodeValue {
            kind: InodeKind::Directory,
            content_root: ObjectId::for_bytes(b"mixed-root"),
            metadata_root: InodeMetadata::Root(folder),
            namespace_ref_count: 0,
        },
    }];
    let specs: [(&str, usize); 4] = [
        ("a_big0", 160 * 1024),
        ("a_big1", 160 * 1024),
        ("m00", 12 * 1024),
        ("m01", 12 * 1024),
    ];
    let mut changes = Vec::new();
    let mut expected = Vec::new();
    for (idx, (called, size)) in specs.iter().enumerate() {
        let serial = idx as u64 + 2;
        let payload = prng_bytes(100 + idx as u64, *size);
        inodes.push(InodeUpdate {
            serial,
            value: InodeValue {
                kind: InodeKind::RegularFile,
                content_root: file(store.as_ref(), &payload),
                metadata_root: InodeMetadata::Root(regular),
                namespace_ref_count: 0,
            },
        });
        changes.push((name(called), Some(serial)));
        expected.push((serial, payload));
    }
    let new: Vec<_> = (1..=inodes.len() as u64).collect();
    let mut sink = (*store).clone();
    let root = build_filesystem(
        &mut FilesystemObjects::new(store.as_ref(), &mut sink),
        &FilesystemInput {
            base: None,
            scope,
            root_serial: 1,
            directories: &[DirectoryUpdate { parent: 1, changes }],
            inodes: &inodes,
            new_inodes: &new,
            resources: FilesystemResources::default(),
        },
        None,
    )
    .unwrap()
    .root;
    let cache = Arc::new(CanonicalCache::new(8 * 1024 * 1024));
    let client = CanonicalClient::with_cache(store.clone(), Some(store.clone()), cache.clone())
        .with_sibling_reads(Arc::new(RemoteSiblings {
            inner: store,
            prefer: true,
        }));
    let view = BaseView::open(Arc::new(client), root, scope).unwrap();
    VisitFacts::default()
        .supply(&view, &[Need::Name(1, name("a_big0"))], None)
        .unwrap();
    // Reading the two >128 KiB files must not prime the medium cohort.
    for (serial, bytes) in &expected[..2] {
        let mut out = Vec::new();
        for off in [0_u64, 128 * 1024] {
            let mut chunk = Vec::new();
            view.plan_read(*serial, off, 128 * 1024)
                .unwrap()
                .emit(&mut chunk)
                .unwrap();
            out.extend_from_slice(&chunk);
        }
        assert_eq!(&out, bytes);
    }
    let before = cache.diagnostics().unwrap().payload_batches;
    let mut out0 = Vec::new();
    view.plan_read(expected[2].0, 0, 64 * 1024)
        .unwrap()
        .emit(&mut out0)
        .unwrap();
    assert_eq!(out0, expected[2].1);
    assert_eq!(cache.diagnostics().unwrap().payload_batches - before, 1);
    // First medium file read was unbatched; the second medium read now fetches on its own demand.
    let mut out1 = Vec::new();
    view.plan_read(expected[3].0, 0, 64 * 1024)
        .unwrap()
        .emit(&mut out1)
        .unwrap();
    assert_eq!(out1, expected[3].1);
    assert_eq!(cache.diagnostics().unwrap().payload_batches - before, 2);
}

#[test]
fn pg_medium_cohort_evicts_within_sibling_budget() {
    let store = Arc::new(Store::default());
    let scope = scope_for_seed([45; 32]);
    let (folder, regular) = (
        metadata(store.as_ref(), InodeKind::Directory),
        metadata(store.as_ref(), InodeKind::RegularFile),
    );
    let mut inodes = vec![InodeUpdate {
        serial: 1,
        value: InodeValue {
            kind: InodeKind::Directory,
            content_root: ObjectId::for_bytes(b"evict-root"),
            metadata_root: InodeMetadata::Root(folder),
            namespace_ref_count: 0,
        },
    }];
    let mut root_changes = Vec::new();
    let mut directories = Vec::new();
    let mut files = Vec::new();
    let mut next_serial = 2_u64;
    // 80 directories > PG_MAX_DIRS (64), exercising budget + LRU eviction and bindings cleanup.
    for dir_idx in 0..80_u64 {
        let dir_serial = next_serial;
        next_serial += 1;
        inodes.push(InodeUpdate {
            serial: dir_serial,
            value: InodeValue {
                kind: InodeKind::Directory,
                content_root: ObjectId::for_bytes(format!("evict-d-{dir_idx}").as_bytes()),
                metadata_root: InodeMetadata::Root(folder),
                namespace_ref_count: 0,
            },
        });
        root_changes.push((name(&format!("d{dir_idx:03}")), Some(dir_serial)));
        let mut dir_changes = Vec::new();
        for f_idx in 0..3_u64 {
            let s = next_serial;
            next_serial += 1;
            let payload = prng_bytes(10_000 + dir_idx * 10 + f_idx, 12 * 1024);
            inodes.push(InodeUpdate {
                serial: s,
                value: InodeValue {
                    kind: InodeKind::RegularFile,
                    content_root: file(store.as_ref(), &payload),
                    metadata_root: InodeMetadata::Root(regular),
                    namespace_ref_count: 0,
                },
            });
            dir_changes.push((name(&format!("f{f_idx:02}.h")), Some(s)));
            files.push((dir_serial, s, payload));
        }
        directories.push(DirectoryUpdate {
            parent: dir_serial,
            changes: dir_changes,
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
    let mut sink = (*store).clone();
    let root = build_filesystem(
        &mut FilesystemObjects::new(store.as_ref(), &mut sink),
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
    let cap = 4 * 1024 * 1024;
    let cache = Arc::new(CanonicalCache::new(cap));
    let client = CanonicalClient::with_cache(store.clone(), Some(store.clone()), cache.clone())
        .with_sibling_reads(Arc::new(RemoteSiblings {
            inner: store,
            prefer: true,
        }));
    let view = BaseView::open(Arc::new(client), root, scope).unwrap();
    for chunk in files.chunks(3) {
        let dir_serial = chunk[0].0;
        VisitFacts::default()
            .supply(&view, &[Need::Name(dir_serial, name("f00.h"))], None)
            .unwrap();
        for &(_, serial, ref expected) in chunk {
            let mut out = Vec::new();
            view.plan_read(serial, 0, 64 * 1024)
                .unwrap()
                .emit(&mut out)
                .unwrap();
            assert_eq!(&out, expected);
        }
        assert!(cache.diagnostics().unwrap().charged_cache_bytes <= cap);
    }
}

struct GateFresh {
    inner: Arc<Store>,
    fail: bool,
    calls: Arc<std::sync::atomic::AtomicUsize>,
}

impl layerfs_content::AuthenticatedObjects for GateFresh {
    fn read_canonical_batch(
        &self,
        ids: &[ObjectId],
    ) -> layerfs_content::ContentResult<Vec<Vec<u8>>> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if self.fail {
            return Err(layerfs_content::ContentError::ProviderFailure {
                what: "injected sibling prefetch failure",
            });
        }
        self.inner.read_canonical_batch(ids)
    }
}

type LargeFolder = (
    Folders,
    Vec<(u64, Vec<u8>)>,
    Arc<std::sync::atomic::AtomicUsize>,
);

fn large_folder(prefer: bool, closing_init: bool, fail_fresh: bool) -> LargeFolder {
    let store = Arc::new(Store::default());
    let scope = scope_for_seed([46; 32]);
    let (folder, regular) = (
        metadata(store.as_ref(), InodeKind::Directory),
        metadata(store.as_ref(), InodeKind::RegularFile),
    );
    let mut inodes = vec![InodeUpdate {
        serial: 1,
        value: InodeValue {
            kind: InodeKind::Directory,
            content_root: ObjectId::for_bytes(b"large-root"),
            metadata_root: InodeMetadata::Root(folder),
            namespace_ref_count: 0,
        },
    }];
    let mut changes = Vec::new();
    let mut expected = Vec::new();
    for idx in 0..6_u64 {
        let serial = idx + 2;
        let payload = prng_bytes(20_000 + idx, 700 * 1024);
        inodes.push(InodeUpdate {
            serial,
            value: InodeValue {
                kind: InodeKind::RegularFile,
                content_root: file(store.as_ref(), &payload),
                metadata_root: InodeMetadata::Root(regular),
                namespace_ref_count: 0,
            },
        });
        changes.push((name(&format!("blob_{idx:02}.rlib")), Some(serial)));
        expected.push((serial, payload));
    }
    let new: Vec<_> = (1..=inodes.len() as u64).collect();
    let mut sink = (*store).clone();
    let root = build_filesystem(
        &mut FilesystemObjects::new(store.as_ref(), &mut sink),
        &FilesystemInput {
            base: None,
            scope,
            root_serial: 1,
            directories: &[DirectoryUpdate { parent: 1, changes }],
            inodes: &inodes,
            new_inodes: &new,
            resources: FilesystemResources::default(),
        },
        None,
    )
    .unwrap()
    .root;
    let cache = Arc::new(CanonicalCache::new(64 * 1024 * 1024));
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let closing = Arc::new(std::sync::atomic::AtomicBool::new(closing_init));
    let fresh_store = store.clone();
    let fresh_calls = calls.clone();
    let fresh = Arc::new(
        move || -> Arc<dyn layerfs_content::AuthenticatedObjects + Send + Sync> {
            Arc::new(GateFresh {
                inner: fresh_store.clone(),
                fail: fail_fresh,
                calls: fresh_calls.clone(),
            })
        },
    );
    let client = CanonicalClient::with_cache(store.clone(), Some(store.clone()), cache.clone())
        .with_sibling_reads(Arc::new(RemoteSiblings {
            inner: store,
            prefer,
        }))
        .with_fresh_source(fresh, closing);
    let view = BaseView::open(Arc::new(client), root, scope).unwrap();
    (Folders { view, cache }, expected, calls)
}

#[test]
fn pg_large_sibling_prefetch_runs_only_when_preferred_and_respects_failures() {
    let wait_bg = |cache: &CanonicalCache, min: u64| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while cache.diagnostics().unwrap().background_read_aheads < min {
            assert!(
                std::time::Instant::now() < deadline,
                "background prefetch did not start"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    };
    let read_all = |view: &BaseView, serial: u64, expected: &[u8], start_off: u64| {
        let mut out = Vec::new();
        let mut off = start_off;
        while (off as usize) < expected.len() {
            let chunk_len = 128 * 1024;
            let mut buf = Vec::new();
            view.plan_read(serial, off, chunk_len)
                .unwrap()
                .emit(&mut buf)
                .unwrap();
            assert!(!buf.is_empty());
            off += buf.len() as u64;
            out.extend_from_slice(&buf);
        }
        assert_eq!(out, expected[start_off as usize..]);
    };

    // SQLite / non-preferred: zero sibling prefetches.
    let (sq, sq_files, sq_calls) = large_folder(false, false, false);
    for (serial, bytes) in &sq_files {
        read_all(&sq.view, *serial, bytes, 0);
    }
    assert_eq!(sq.cache.diagnostics().unwrap().background_read_aheads, 0);
    assert_eq!(sq_calls.load(std::sync::atomic::Ordering::SeqCst), 0);

    // Closing token set: zero sibling prefetches even when preferred.
    let (cl, cl_files, cl_calls) = large_folder(true, true, false);
    for (serial, bytes) in &cl_files {
        read_all(&cl.view, *serial, bytes, 0);
    }
    assert_eq!(cl.cache.diagnostics().unwrap().background_read_aheads, 0);
    assert_eq!(cl_calls.load(std::sync::atomic::Ordering::SeqCst), 0);

    // Preferred PG: triggers background prefetches after K=3, joins cleanly (incl. offset > 0),
    // and leaves small/medium speculative_unused_evictions untouched.
    let (pg, pg_files, _) = large_folder(true, false, false);
    for (idx, (serial, bytes)) in pg_files.iter().enumerate() {
        let off = if idx == 4 { 64 * 1024 } else { 0 };
        read_all(&pg.view, *serial, bytes, off);
        if idx == 2 {
            wait_bg(&pg.cache, 1);
        }
    }
    let work = pg.cache.diagnostics().unwrap();
    assert!(work.background_read_aheads >= 1, "{work:?}");
    assert_eq!(work.read_ahead_failures, 0, "{work:?}");
    assert_eq!(work.speculative_unused_evictions, 0, "{work:?}");

    // Failing background source increments read_ahead_failures while foreground reads succeed.
    let (bad, bad_files, _) = large_folder(true, false, true);
    for (idx, (serial, bytes)) in bad_files.iter().enumerate() {
        read_all(&bad.view, *serial, bytes, 0);
        if idx == 2 {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while bad.cache.diagnostics().unwrap().read_ahead_failures == 0 {
                assert!(
                    std::time::Instant::now() < deadline,
                    "expected read_ahead_failures > 0"
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
    }
    assert!(bad.cache.diagnostics().unwrap().read_ahead_failures >= 1);
}
