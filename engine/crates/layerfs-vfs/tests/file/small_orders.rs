//! layerfs-project#461: which small files come beside the one a read waits for,
//! for the orders in which programs read a tree. Every read is checked byte for
//! byte; the counts are demands for contents and how many bytes they brought.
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

const FOLDERS: u64 = 80;
const FILES: u64 = 60;
const ALL: u64 = FOLDERS * FILES;
/// A quarter of it, 4 MiB, holds files brought and not read; the tree has 20 MB.
const CACHE: usize = 16 * 1024 * 1024;

struct Tree {
    view: BaseView,
    cache: Arc<CanonicalCache>,
}
/// One file of each folder is wide: 20 KiB and more.
const WIDE: u64 = 40;
/// The file `n` of `folder`, both from 0 on: about 4 KiB but for [`WIDE`], each
/// its own.
fn text(folder: u64, n: u64) -> Vec<u8> {
    let times = if n == WIDE { 4_000 } else { 700 };
    format!("{folder} {n} ").into_bytes().repeat(times)
}
fn serial(folder: u64, n: u64) -> u64 {
    2 + FOLDERS + folder * FILES + n
}

fn tree() -> Tree {
    let store = Store::default();
    let scope = scope_for_seed([61; 32]);
    let directory = metadata(&store, InodeKind::Directory);
    let regular = metadata(&store, InodeKind::RegularFile);
    let inode = |serial, kind, content_root, metadata| InodeUpdate {
        serial,
        value: InodeValue {
            kind,
            content_root,
            metadata_root: InodeMetadata::Root(metadata),
            namespace_ref_count: 0,
        },
    };
    let mut inodes: Vec<_> = (1..=1 + FOLDERS)
        .map(|serial| {
            let root = ObjectId::for_bytes(format!("folder-{serial}").as_bytes());
            inode(serial, InodeKind::Directory, root, directory)
        })
        .collect();
    let folders = (0..FOLDERS).map(|folder| (name(&format!("d{folder:03}")), Some(2 + folder)));
    let mut directories = vec![DirectoryUpdate {
        parent: 1,
        changes: folders.collect(),
    }];
    for folder in 0..FOLDERS {
        let mut changes = vec![];
        for n in 0..FILES {
            let root = file(&store, &text(folder, n));
            inodes.push(inode(
                serial(folder, n),
                InodeKind::RegularFile,
                root,
                regular,
            ));
            changes.push((name(&format!("f{n:02}")), Some(serial(folder, n))));
        }
        directories.push(DirectoryUpdate {
            parent: 2 + folder,
            changes,
        });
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
    let cache = Arc::new(CanonicalCache::new(CACHE));
    let lengths = Arc::new(store.clone());
    let client = CanonicalClient::with_cache(Arc::new(store), Some(lengths), cache.clone());
    let view = BaseView::open(Arc::new(client), root, scope).unwrap();
    Tree { view, cache }
}

impl Tree {
    /// Looks up and reads `files` in that order: the demands for contents, and
    /// the bytes they brought.
    fn read(&self, files: &[(u64, u64)]) -> (u64, u64) {
        let work = || {
            let work = self.cache.diagnostics().unwrap();
            (work.payload_batches, work.payload_bytes)
        };
        let before = work();
        for &(folder, n) in files {
            let need = [Need::Name(2 + folder, name(&format!("f{n:02}")))];
            VisitFacts::default()
                .supply(&self.view, &need, None)
                .unwrap();
            let mut out = Vec::new();
            let read = self.view.plan_read(serial(folder, n), 0, 128 * 1024);
            read.unwrap().emit(&mut out).unwrap();
            assert_eq!(out, text(folder, n), "{folder}/{n}");
        }
        let after = work();
        (after.0 - before.0, after.1 - before.1)
    }
}
/// The bytes of `files` as the Store has them: each with a few of its own.
fn stored(files: &[(u64, u64)]) -> u64 {
    let head = layerfs_content::policy::WHOLE_FILE_CANONICAL_OVERHEAD;
    let sizes = files
        .iter()
        .map(|(folder, n)| text(*folder, *n).len() + head);
    sizes.sum::<usize>() as u64
}
fn all(folders: std::ops::Range<u64>) -> Vec<(u64, u64)> {
    folders
        .flat_map(|folder| (0..FILES).map(move |n| (folder, n)))
        .collect()
}
/// `files` in an order with no pattern, the same each time.
fn shuffled(mut files: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    files.sort_by_key(|(folder, n)| {
        *ObjectId::for_bytes(format!("order {folder} {n}").as_bytes()).as_bytes()
    });
    files
}

#[test]
fn a_walk_comes_in_batches_either_way() {
    let files = all(0..FOLDERS);
    let back: Vec<_> = files.iter().rev().copied().collect();
    for (files, way) in [(files, "forwards"), (back, "backwards")] {
        let (demands, bytes) = tree().read(&files);
        println!("{demands} demands {way}");
        assert!(demands <= FOLDERS + 4, "{demands} demands {way}");
        assert_eq!(bytes, stored(&files), "{way}");
    }
}

#[test]
fn a_tree_read_in_random_order_costs_no_more_than_alone() {
    let files = shuffled(all(0..FOLDERS));
    let (demands, bytes) = tree().read(&files);
    assert!(demands <= ALL, "{demands} demands for {ALL} files");
    // Neighbours one after the other come now and then.
    let once = stored(&files);
    println!("{demands} demands for {ALL} files, {bytes} bytes for {once}");
    assert!(bytes <= once + once / 10, "{bytes} bytes for {once}");
}

/// The first file of each folder, and files far apart: each comes alone.
#[test]
fn files_here_and_there_come_alone() {
    let middle: Vec<_> = (0..FOLDERS).map(|folder| (folder, 31)).collect();
    assert_eq!(tree().read(&middle), (FOLDERS, stored(&middle)));
    let few: Vec<_> = (0..FOLDERS)
        .flat_map(|folder| [(folder, 50), (folder, 7), (folder, 29)])
        .collect();
    assert_eq!(tree().read(&few), (3 * FOLDERS, stored(&few)));
}

/// A program that stopped in the middle leaves files brought and not read.
/// Nothing tells that it ended, and nothing has to.
#[test]
fn what_an_ended_program_left_does_not_slow_the_next_one() {
    let half = FOLDERS / 2;
    let clean = tree().read(&all(half..FOLDERS));
    let tree = tree();
    for folder in 0..half {
        tree.read(&[(folder, 0), (folder, 1)]);
    }
    let after = tree.read(&all(half..FOLDERS));
    assert!(after.0 <= clean.0 + 2, "{after:?}, without it {clean:?}");
}

/// A program that reads two neighbours and goes away brings no more than the
/// first step each time.
#[test]
fn neighbours_bring_the_first_step_only() {
    let pairs: Vec<_> = (0..FOLDERS).flat_map(|d| [(d, 20), (d, 21)]).collect();
    let (demands, bytes) = tree().read(&pairs);
    assert_eq!(demands, 2 * FOLDERS);
    let most = stored(&pairs) + FOLDERS * 36 * 1024;
    assert!(bytes <= most, "{bytes} bytes, at most {most}");
}

/// A program that loads files of a folder in no order brings none beside them,
/// however many it loads; nor does a file that is wide for a first batch come
/// with its neighbours.
#[test]
fn files_out_of_order_and_a_wide_one_bring_nothing() {
    let order: Vec<_> = (0..10)
        .flat_map(|n| [(3, 2 * n), (3, 59 - 2 * n)])
        .collect();
    assert_eq!(tree().read(&order), (20, stored(&order)));
    let tree = tree();
    let before = [(5, WIDE - 3), (5, WIDE - 2)];
    let brought = [before[0], before[1], (5, WIDE - 1)];
    assert_eq!(tree.read(&before), (2, stored(&brought)));
    assert_eq!(tree.read(&[(5, WIDE - 1)]), (0, 0));
}

/// Whoever read a folder's last file gets the next one in batches from its first
/// file on, wherever that folder is; whoever stopped before it does not.
#[test]
fn a_folder_read_to_its_end_lets_the_next_begin_with_a_batch() {
    for (last, demands) in [(59, 1), (58, 2)] {
        let tree = tree();
        tree.read(&[(9, 50), (9, last)]);
        let (asked, bytes) = tree.read(&[(40, 0), (40, 1), (40, 2)]);
        assert_eq!(asked, demands, "after {last}");
        assert!(bytes <= demands * 36 * 1024, "{bytes} bytes");
    }
}

/// Several threads read one folder from many places. What one of them showed of
/// the folder, the next place in it begins with, and no other folder does.
#[test]
fn a_folder_read_in_batches_gives_the_next_place_in_it_a_large_one() {
    let tree = tree();
    let place = |folder, from| [(folder, from), (folder, from + 1), (folder, from + 2)];
    let first = tree.read(&place(3, 45));
    assert_eq!(first.0, 2, "one alone, and the first step");
    // The first step was read, and the batch after it is the folder's rest.
    let (demands, _) = tree.read(&(48..60).map(|n| (3, n)).collect::<Vec<_>>());
    assert!(demands <= 2, "{demands} demands");
    let (demands, bytes) = tree.read(&place(3, 1));
    assert_eq!(demands, 2);
    assert!(bytes > 36 * 1024 * 2, "{bytes} bytes");
    let (demands, bytes) = tree.read(&place(4, 1));
    assert_eq!(demands, 2);
    assert!(bytes <= 36 * 1024 * 2, "{bytes} bytes");
}
