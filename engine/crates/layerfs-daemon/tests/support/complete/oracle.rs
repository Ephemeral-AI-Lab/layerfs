//! Independent expected names, portable metadata and every logical byte.
use super::{bytes, fixture};
use layerfs_content::{
    file::mapping::decode_file_state,
    filesystem::{
        tree::{
            attribute::{read_portable, AttributeReadWork, PortableMetadata},
            directory::read::{list_after, DirectoryReadWork, ListingPage},
            entries::TreeTable,
        },
        DirectoryRoot, PathName, SymlinkTarget,
    },
    object::inode_leaf::{InodeKind, InodeValue},
    AuthenticatedObjects, ObjectId,
};
use layerfs_daemon::store::StoreOperation;
use layerfs_telemetry::timer::Timing;
use std::{
    collections::BTreeSet,
    time::{Duration, Instant},
};

pub fn run(f: &fixture::Fixture, operation: &StoreOperation) {
    let start = Instant::now();
    let base = operation.workspace().base().unwrap();
    let tree = TreeTable::open(operation.client(), base.identity()).unwrap();
    let root = inode(&tree, operation, "");
    assert_eq!(portable(operation, &root.1), f.root_metadata);
    match f.shape {
        fixture::Shape::Mixed => mixed(f, &tree, operation),
        fixture::Shape::Wide => wide(f, &tree, operation),
        fixture::Shape::Dense | fixture::Shape::Sparse => {
            let file = base
                .child(
                    base.root().root_inode().serial(),
                    &PathName::new("file").unwrap(),
                )
                .unwrap();
            let (len, pattern) = if matches!(f.shape, fixture::Shape::Dense) {
                (bytes::DENSE, bytes::Pattern::Dense)
            } else {
                (bytes::SPARSE, bytes::Pattern::Sparse)
            };
            let stat = base.stat(file.serial).unwrap();
            assert_eq!(stat.logical_len, len);
            assert_eq!(stat.metadata, f.file_metadata);
            let root = operation
                .client()
                .read_canonical(file.value.content_root)
                .unwrap();
            let state = decode_file_state(&root).unwrap();
            assert_eq!(state.tree_level, 2, "two branch levels: {state:?}");
            let mut sink = bytes::Oracle::new(pattern);
            while sink.position < len {
                let n = (len - sink.position).min(bytes::WINDOW as u64) as u32;
                base.plan_read(file.serial, sink.position, n)
                    .unwrap()
                    .emit(&mut sink)
                    .unwrap();
                assert!(
                    start.elapsed() < Duration::from_secs(10),
                    "full oracle exceeded existing independent-proof budget"
                );
            }
            assert_eq!(sink.position, len);
            assert_eq!(base.plan_read(file.serial, len, 1).unwrap().length(), 0);
            let entries = base
                .list(base.root().root_inode().serial(), None, 2, 1024)
                .unwrap();
            assert_eq!(
                entries.entries,
                vec![(PathName::new("file").unwrap(), file.serial)]
            );
            assert!(entries.continuation.is_none());
            println!(
                "Q1_FULL_BYTES pattern={pattern:?} compared={len} window={} metadata=exact",
                bytes::WINDOW
            );
        }
    }
    assert!(
        start.elapsed() < Duration::from_secs(10),
        "independent proof budget"
    );
    assert!(operation.ports().failure().unwrap().is_none());
    println!(
        "Q1_ORACLE shape={:?} passed=true source_absent=true sealed_absent=true",
        f.shape
    );
}
fn inode(tree: &TreeTable, operation: &StoreOperation, path: &str) -> (u64, InodeValue) {
    let serial = tree.at(operation.client(), path).unwrap().expect(path);
    let value = tree.value(operation.client(), serial).unwrap();
    (serial, value.expect(path))
}
fn portable(operation: &StoreOperation, value: &InodeValue) -> PortableMetadata {
    let work = &mut AttributeReadWork::default();
    read_portable(operation.client(), value.metadata_root, value.kind, work).unwrap()
}
fn page(
    operation: &StoreOperation,
    directory: ObjectId,
    after: Option<&PathName>,
    entries: usize,
    bytes: usize,
) -> ListingPage {
    let work = &mut DirectoryReadWork::default();
    let root = DirectoryRoot(directory);
    list_after(operation.client(), root, after, entries, bytes, work).unwrap()
}
fn mixed(f: &fixture::Fixture, tree: &TreeTable, operation: &StoreOperation) {
    for (path, metadata) in &f.metadata {
        let (_, value) = inode(tree, operation, path);
        assert_eq!(portable(operation, &value), *metadata, "{path}");
        if fixture::DIRS.contains(&path.as_str()) {
            assert_eq!(value.kind, InodeKind::Directory);
            let expected = f
                .metadata
                .iter()
                .filter_map(|(p, _)| {
                    let (parent, name) = p.rsplit_once('/').unwrap_or(("", p));
                    (parent == path && !p.is_empty()).then_some(name.to_owned())
                })
                .collect::<BTreeSet<_>>();
            let mut names = BTreeSet::new();
            let mut after = None;
            loop {
                let page = page(operation, value.content_root, after.as_ref(), 2, 1024);
                for (name, _) in page.entries {
                    assert!(names.insert(name.as_str().to_owned()));
                }
                match page.continuation {
                    Some(next) => after = Some(next),
                    None => break,
                }
            }
            assert_eq!(names, expected, "{path}");
        } else if let Some((_, target)) = fixture::LINKS.iter().find(|(name, _)| *name == path) {
            assert_eq!(value.kind, InodeKind::Symlink);
            let stored = operation
                .client()
                .read_canonical(value.content_root)
                .unwrap();
            assert_eq!(SymlinkTarget::decode(&stored).unwrap().as_bytes(), *target);
        } else {
            assert_eq!(value.kind, InodeKind::RegularFile);
            let expected = fixture::FILES
                .iter()
                .find(|(name, _)| *name == path)
                .map_or(fixture::FILES[1].1, |(_, body)| *body);
            let mut actual = Vec::new();
            Timing::disabled("q1.small.read", |scope| {
                layerfs_content::read_all(
                    operation.client(),
                    value.content_root,
                    &mut actual,
                    scope.child("file"),
                )
            })
            .0
            .unwrap();
            assert_eq!(actual, expected, "{path}");
        }
    }
    let a = inode(tree, operation, ".git/index");
    let b = inode(tree, operation, ".cache/index-alias");
    let c = inode(tree, operation, "output/index-copy");
    assert_eq!(a.0, b.0);
    assert_ne!(a.0, c.0);
    assert_eq!(a.1.namespace_ref_count, 2);
    assert_eq!(c.1.namespace_ref_count, 1);
    assert_eq!(a.1.content_root, c.1.content_root);
    assert_eq!(tree.at(operation.client(), "external").unwrap(), None);
    println!("Q1_MIXED paths={} hard_links=exact separate_equal_file=distinct raw_targets=exact portable_metadata=all",f.metadata.len());
}
fn wide(f: &fixture::Fixture, tree: &TreeTable, operation: &StoreOperation) {
    let (_, root) = inode(tree, operation, "");
    let mut after = None;
    let mut n = 0;
    let mut windows = 0;
    loop {
        let page = page(operation, root.content_root, after.as_ref(), 64, 32768);
        let serials = page
            .entries
            .iter()
            .map(|(_, serial)| *serial)
            .collect::<Vec<_>>();
        let values = tree
            .values(operation.client(), &serials)
            .unwrap()
            .into_iter()
            .map(Option::unwrap)
            .collect::<Vec<_>>();
        let ids = values
            .iter()
            .flat_map(|v| [Some(v.content_root), v.metadata_root.root()])
            .flatten()
            .collect::<Vec<_>>();
        operation.client().read_canonical_batch(&ids).unwrap();
        for ((name, _), value) in page.entries.iter().zip(&values) {
            assert_eq!(name.as_str(), fixture::name(n));
            assert_eq!(value.kind, InodeKind::RegularFile);
            assert_eq!(value.namespace_ref_count, 1);
            assert_eq!(portable(operation, value), f.file_metadata);
            let mut actual = Vec::new();
            Timing::disabled("q1.wide.read", |scope| {
                layerfs_content::read_all(
                    operation.client(),
                    value.content_root,
                    &mut actual,
                    scope.child("file"),
                )
            })
            .0
            .unwrap();
            assert_eq!(actual, fixture::body(n));
            n += 1;
        }
        windows += 1;
        match page.continuation {
            Some(next) => after = Some(next),
            None => break,
        }
    }
    assert_eq!(n, fixture::NAMES);
    println!("Q1_WIDE files={n} windows={windows} window=64 all_names_bytes_metadata=exact batched_inode_and_content=true");
}
