//! #412: small files whose names are not remembered come with the ones after
//! them when they are read in the order of their inode numbers, as a walk over
//! an imported tree reads them. A reader that skips files, goes back or jumps
//! about gets each file alone, and so does one that reads no more than three
//! files one after the other.
use crate::common;
use common::{file, metadata, name, Store};
use layerfs_content::filesystem::{
    build_filesystem, scope_for_seed, DirectoryUpdate, FilesystemInput, FilesystemObjects,
    FilesystemResources, InodeUpdate,
};
use layerfs_content::object::inode_leaf::{InodeKind, InodeMetadata, InodeValue};
use layerfs_content::{policy::WHOLE_FILE_CANONICAL_OVERHEAD, AuthenticatedObjects, ObjectId};
use layerfs_vfs::{BaseView, CanonicalCache, CanonicalClient};
use std::sync::Arc;

/// Files in the length tests.
const FILES: usize = 600;
const LARGE: usize = 100 * 1024;
/// The cache's allowance; a quarter of it is probation's.
const ALLOWANCE: usize = 8 * 1024 * 1024;

struct Tree {
    view: BaseView,
    cache: Arc<CanonicalCache>,
    lengths: Vec<usize>,
    /// The content of each file.
    contents: Vec<ObjectId>,
}

/// One folder with files of these lengths, numbered from 3 on, over an empty
/// cache: no lookup and no listing names them to it.
fn tree(lengths: Vec<usize>) -> Tree {
    let store = Store::default();
    let scope = scope_for_seed([43; 32]);
    let inode = |serial, kind, content_root| InodeUpdate {
        serial,
        value: InodeValue {
            kind,
            content_root,
            metadata_root: InodeMetadata::Root(metadata(&store, kind)),
            namespace_ref_count: 0,
        },
    };
    let folder = |serial| inode(serial, InodeKind::Directory, ObjectId::for_bytes(b"folder"));
    let mut inodes = vec![folder(1), folder(2)];
    let (mut changes, mut contents) = (vec![], vec![]);
    for (n, length) in lengths.iter().enumerate() {
        let content = file(&store, &bytes(n, *length));
        inodes.push(inode(serial(n), InodeKind::RegularFile, content));
        contents.push(content);
        changes.push((name(&format!("f{n:04}")), Some(serial(n))));
    }
    let new: Vec<_> = (1..=inodes.len() as u64).collect();
    let directories = [(1, vec![(name("folder"), Some(2))]), (2, changes)];
    let mut sink = store.clone();
    let root = build_filesystem(
        &mut FilesystemObjects::new(&store, &mut sink),
        &FilesystemInput {
            base: None,
            scope,
            root_serial: 1,
            directories: &directories.map(|(parent, changes)| DirectoryUpdate { parent, changes }),
            inodes: &inodes,
            new_inodes: &new,
            resources: FilesystemResources::default(),
        },
        None,
    )
    .unwrap()
    .root;
    let cache = Arc::new(CanonicalCache::new(ALLOWANCE));
    let known = Arc::new(store.clone());
    let client = CanonicalClient::with_cache(Arc::new(store), Some(known), cache.clone());
    Tree {
        view: BaseView::open(Arc::new(client), root, scope).unwrap(),
        cache,
        lengths,
        contents,
    }
}

const fn serial(n: usize) -> u64 {
    n as u64 + 3
}

fn bytes(n: usize, length: usize) -> Vec<u8> {
    let line = format!("{n:07}\n").into_bytes();
    line.into_iter().cycle().take(length).collect()
}

impl Tree {
    /// Reads these files, each from its start to its end, and answers how many
    /// demands for file contents that took and how many bytes they fetched.
    fn read(&self, files: impl IntoIterator<Item = usize>) -> (u64, u64) {
        let work = || self.cache.diagnostics().unwrap();
        let before = work();
        for n in files {
            let mut out = Vec::new();
            let read = self.view.plan_read(serial(n), 0, 128 * 1024).unwrap();
            read.emit(&mut out).unwrap();
            assert!(out == bytes(n, self.lengths[n]), "file {n}");
        }
        let after = work();
        (
            after.payload_batches - before.payload_batches,
            after.payload_bytes - before.payload_bytes,
        )
    }
    /// How many of these files' contents the cache holds.
    fn held(&self, files: impl IntoIterator<Item = usize>) -> usize {
        let roots: Vec<ObjectId> = files.into_iter().map(|n| self.contents[n]).collect();
        let memory = CanonicalClient::resident(self.cache.clone());
        let found = memory.cached_canonical_batch(&roots, usize::MAX).unwrap();
        found.into_iter().flatten().count()
    }
    /// The bytes of these files' objects.
    fn stored(&self, files: impl IntoIterator<Item = usize>) -> u64 {
        let object = |n: usize| (self.lengths[n] + WHOLE_FILE_CANONICAL_OVERHEAD) as u64;
        files.into_iter().map(object).sum()
    }
}

#[test]
fn a_run_of_small_files_comes_in_batches() {
    let tree = tree(vec![100; FILES]);
    // The first three alone, then 8, then as many as were read: 12, 24, 48, 96,
    // then 128 three times and the last 25.
    assert_eq!(tree.read(0..FILES), (12, tree.stored(0..FILES)));
}

#[test]
fn reads_out_of_order_come_alone() {
    let orders: [(&str, Vec<usize>); 4] = [
        ("every second", (0..FILES).step_by(2).collect()),
        ("every third", (0..FILES).step_by(3).collect()),
        ("backward", (0..FILES).rev().collect()),
        ("shuffled", (0..FILES).map(|n| n * 241 % FILES).collect()),
    ];
    for (order, files) in orders {
        let tree = tree(vec![100; FILES]);
        let expected = (files.len() as u64, tree.stored(files.clone()));
        assert_eq!(tree.read(files), expected, "{order}");
    }
}

/// Two files here and there and the first three of each folder are no run: with
/// a batch at the second file, such a reader fetched three to four times what
/// it read.
#[test]
fn a_few_files_at_a_time_come_alone() {
    for few in 1..=3 {
        let files: Vec<usize> = (0..FILES).filter(|n| n % 20 < few).collect();
        let tree = tree(vec![100; FILES]);
        let expected = (files.len() as u64, tree.stored(files.clone()));
        assert_eq!(tree.read(files), expected, "{few} of every 20");
    }
}

/// What short runs fetch and do not read waits in probation and nowhere else:
/// a longer run of other files pushes all of it out.
#[test]
fn what_short_runs_do_not_read_leaves_first() {
    const SHORT: usize = 3_400;
    let tree = tree(vec![8_000; 4_000]);
    // Eight of every twenty: the fourth brings the three behind the eighth.
    let read = |n: &usize| n % 20 < 8;
    let fetched = (0..SHORT).filter(|n| n % 20 < 11);
    let expected = (4 * SHORT as u64 / 20, tree.stored(fetched));
    assert_eq!(tree.read((0..SHORT).filter(read)), expected);
    let unread = || tree.held((0..SHORT).filter(|n| !read(n)));
    assert_ne!(unread(), 0);
    tree.read(SHORT..4_000);
    assert_eq!(unread(), 0);
}

/// Nothing reads an empty file, and a larger one comes alone: a run goes on
/// past both, and no batch holds them.
#[test]
fn a_run_goes_on_past_empty_and_larger_files() {
    let length = |n| match n % 20 {
        4 => 0,
        11 => LARGE,
        _ => 100,
    };
    let tree = tree((0..FILES).map(length).collect());
    let read = || (0..FILES).filter(|n| length(*n) != 0);
    let large = read().filter(|n| length(*n) == LARGE).count() as u64;
    let (demands, fetched) = tree.read(read());
    assert_eq!((demands - large, fetched), (12, tree.stored(read())));
}

#[test]
fn readers_at_different_places_have_their_own_runs() {
    let tree = tree(vec![100; FILES]);
    let half = FILES / 2;
    let turns = (0..half).flat_map(|n| [n, half + n]);
    // Three alone, then 8, 12, 24, 48 and 96 files each, and the last 109.
    assert_eq!(tree.read(turns), (18, tree.stored(0..FILES)));
}

#[test]
fn a_reader_that_begins_to_skip_files_leaves_its_run() {
    let tree = tree(vec![100; FILES]);
    // The files up to 190 are fetched when 159 is read.
    assert_eq!(tree.read(0..160), (8, tree.stored(0..191)));
    let skipping: Vec<usize> = (163..FILES).step_by(4).collect();
    let alone: Vec<usize> = skipping.iter().copied().filter(|n| *n >= 191).collect();
    let expected = (alone.len() as u64, tree.stored(alone));
    assert_eq!(tree.read(skipping), expected);
}
