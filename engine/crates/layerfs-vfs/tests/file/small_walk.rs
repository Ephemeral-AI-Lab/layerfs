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

/// Folders 2 and 3, each with `f00` to `f15` of a few bytes and `large` of 100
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
                ("large".to_owned(), vec![parent as u8; 100 * 1024])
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
                assert_eq!(out, vec![folder as u8; 100 * 1024]);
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
