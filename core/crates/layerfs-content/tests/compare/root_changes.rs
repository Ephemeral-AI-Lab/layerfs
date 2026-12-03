use crate::support::{
    filesystem::{with_objects, CountingProvider, TreeStore},
    topology::{update_resident, Rowset, Shape, ROOT},
};
use layerfs_content::compare::{root_changes, ChangeKind};
use layerfs_content::filesystem::tree::attribute::{portable_root, PortableMetadata};
use layerfs_content::filesystem::FilesystemResources;
use layerfs_content::object::inode_leaf::{InodeKind, InodeMetadata, InodeValue};

fn portable_mode(mode: u32) -> PortableMetadata {
    PortableMetadata {
        mode,
        mtime_seconds: 0,
        mtime_nanoseconds: 0,
    }
}

fn mode(mut value: InodeValue, mode: u32) -> InodeValue {
    value.metadata_root = InodeMetadata::Inline(portable_mode(mode));
    value
}

#[test]
fn directory_metadata_and_child_bindings_are_reported_independently() {
    let mut shape = Shape::new();
    let docs = shape.dir(ROOT, "docs");
    let mut tree = shape.build();
    let old_mode = Rowset::new().value(docs, mode(tree.stored(docs), 0o755));
    let (base, emitted) = update_resident(&tree, &old_mode, FilesystemResources::default());
    tree.store.absorb(&emitted);
    tree.root = base.unwrap().root;

    let chmod = Rowset::new().value(docs, mode(tree.stored(docs), 0o700));
    let add_child = |rows: Rowset| {
        rows.fresh(tree.next, InodeKind::RegularFile)
            .bind(docs, "new", tree.next)
    };
    for (name, rows, expected) in [
        (
            "child only",
            add_child(Rowset::new()),
            vec![("/docs/new", ChangeKind::Added)],
        ),
        (
            "chmod",
            chmod.clone(),
            vec![("/docs", ChangeKind::Modified)],
        ),
        (
            "chmod and child",
            add_child(chmod),
            vec![
                ("/docs", ChangeKind::Modified),
                ("/docs/new", ChangeKind::Added),
            ],
        ),
    ] {
        let (after, emitted) = update_resident(&tree, &rows, FilesystemResources::default());
        tree.store.absorb(&emitted);
        let reader = CountingProvider::new(&tree.store);
        let report = root_changes(&reader, tree.root, after.unwrap().root, 16).unwrap();
        let actual = report
            .entries
            .iter()
            .map(|entry| (entry.path.as_str(), entry.kind))
            .collect::<Vec<_>>();
        println!(
            "{name}: {} object demands, {} waves",
            reader.demands(),
            reader.waves().len()
        );
        assert_eq!(actual, expected, "{name}");
        assert!(!report.truncated, "{name}");
    }
}

#[test]
fn moved_directory_metadata_keeps_the_binding_changes() {
    let mut shape = Shape::new();
    let docs = shape.dir(ROOT, "docs");
    let destination = shape.dir(ROOT, "destination");
    let mut tree = shape.build();
    let old_mode = Rowset::new().value(docs, mode(tree.stored(docs), 0o755));
    let (base, emitted) = update_resident(&tree, &old_mode, FilesystemResources::default());
    tree.store.absorb(&emitted);
    tree.root = base.unwrap().root;

    let moved = Rowset::new()
        .unbind(ROOT, "docs")
        .bind(destination, "docs", docs)
        .value(docs, mode(tree.stored(docs), 0o700));
    let (after, emitted) = update_resident(&tree, &moved, FilesystemResources::default());
    tree.store.absorb(&emitted);
    let report = root_changes(&tree.store, tree.root, after.unwrap().root, 16).unwrap();
    let actual = report
        .entries
        .iter()
        .map(|entry| (entry.path.as_str(), entry.kind))
        .collect::<Vec<_>>();
    assert_eq!(
        actual,
        [
            ("/destination/docs", ChangeKind::Added),
            ("/docs", ChangeKind::Removed)
        ]
    );
    assert!(!report.truncated);
}

#[test]
fn directory_metadata_compares_portable_values_across_encodings() {
    let mut shape = Shape::new();
    let docs = shape.dir(ROOT, "docs");
    let mut tree = shape.build();
    let mut before = tree.stored(docs);
    let metadata = with_objects(&mut tree.store, |objects| {
        portable_root(
            &TreeStore::new(),
            objects,
            InodeKind::Directory,
            portable_mode(0o755),
            None,
        )
    })
    .unwrap();
    before.metadata_root = InodeMetadata::Root(metadata);
    let old_mode = Rowset::new().value(docs, before);
    let (base, emitted) = update_resident(&tree, &old_mode, FilesystemResources::default());
    tree.store.absorb(&emitted);
    tree.root = base.unwrap().root;
    assert_eq!(tree.stored(docs).metadata_root, before.metadata_root);

    for (new_mode, paths) in [
        (0o755, vec!["/docs/new"]),
        (0o700, vec!["/docs", "/docs/new"]),
    ] {
        let rows = Rowset::new()
            .value(docs, mode(before, new_mode))
            .fresh(tree.next, InodeKind::RegularFile)
            .bind(docs, "new", tree.next);
        let (after, emitted) = update_resident(&tree, &rows, FilesystemResources::default());
        tree.store.absorb(&emitted);
        let reader = CountingProvider::new(&tree.store);
        let report = root_changes(&reader, tree.root, after.unwrap().root, 16).unwrap();
        let actual = report
            .entries
            .iter()
            .map(|entry| entry.path.as_str())
            .collect::<Vec<_>>();
        println!(
            "rooted 0755 to inline {new_mode:o} with child: {} object demands, {} waves",
            reader.demands(),
            reader.waves().len()
        );
        assert_eq!(actual, paths);
        assert!(reader.demanded().contains(&metadata));
        assert!(!report.truncated);
    }
}
