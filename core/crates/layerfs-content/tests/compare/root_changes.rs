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

#[test]
fn locate_first_name_pays_only_for_one_names_window_at_both_widths() {
    use layerfs_content::filesystem::tree::directory::read::{list_after, DirectoryReadWork};
    use layerfs_content::filesystem::tree::entries::{locate, TreeTable};
    use layerfs_content::filesystem::tree::pages::DirectoryRoot;
    for width in [513, 2049] {
        let mut shape = Shape::new();
        let first = shape.file(ROOT, "0000");
        for i in 1..width {
            shape.file(ROOT, &format!("{i:04}"));
        }
        let tree = shape.build();
        let table = TreeTable::open(&tree.store, tree.root).unwrap();
        let one = CountingProvider::new(&tree.store);
        let dir = table.value(&one, ROOT).unwrap().unwrap().content_root;
        let page = list_after(
            &one,
            DirectoryRoot(dir),
            None,
            256,
            256 * 300,
            &mut DirectoryReadWork::default(),
        )
        .unwrap();
        assert!(page.continuation.is_some());
        let actual = CountingProvider::new(&tree.store);
        let paths = locate(&actual, &table, &[first].into(), 4096).unwrap();
        assert_eq!(paths[&first], "/0000");
        assert_eq!(actual.calls(), one.calls(), "{width} children");
    }
}

#[test]
fn locate_keeps_the_breadth_first_representative_and_directory_budget() {
    use layerfs_content::filesystem::tree::entries::{locate, TreeTable};
    let mut shape = Shape::new();
    let a = shape.dir(ROOT, "a");
    let b = shape.dir(ROOT, "b");
    let deep = shape.dir(a, "deep");
    let target = shape.file(deep, "alias");
    shape.link(b, "shallow", target);
    let tree = shape.build();
    let table = TreeTable::open(&tree.store, tree.root).unwrap();
    let wanted = [target].into();
    assert!(locate(&tree.store, &table, &wanted, 2).unwrap().is_empty());
    assert_eq!(
        locate(&tree.store, &table, &wanted, 3).unwrap()[&target],
        "/b/shallow"
    );
}

#[test]
fn locate_descends_into_a_directory_on_either_side_of_a_full_kind_group() {
    use layerfs_content::filesystem::tree::entries::{locate, TreeTable};
    // 4,096 children share one child-kind lookup.
    for files in [4095, 4096, 4097] {
        let mut shape = Shape::new();
        for i in 0..files {
            shape.file(ROOT, &format!("{i:05}"));
        }
        let holder = shape.dir(ROOT, "zz");
        let target = shape.file(holder, "target");
        let tree = shape.build();
        let table = TreeTable::open(&tree.store, tree.root).unwrap();
        let paths = locate(&tree.store, &table, &[target].into(), 4096).unwrap();
        assert_eq!(paths[&target], "/zz/target", "{files} files before it");
    }
}

#[test]
fn locate_classifies_the_whole_group_before_taking_the_first_directory_by_name() {
    use layerfs_content::filesystem::tree::entries::{locate, TreeTable};
    use layerfs_content::ContentError;

    // The directory with the lower serial sorts last. Only one directory
    // after the root fits, and the target has a name in both.
    let mut shape = Shape::new();
    let z = shape.dir(ROOT, "z");
    let a = shape.dir(ROOT, "a");
    let target = shape.file(z, "last");
    shape.link(a, "first", target);
    let mut tail = 0;
    for i in 0..513 {
        tail = shape.file(ROOT, &format!("m{i:04}"));
    }
    let mut tree = shape.build();
    let table = TreeTable::open(&tree.store, tree.root).unwrap();
    let wanted = [target].into();
    let reader = CountingProvider::new(&tree.store);
    let paths = locate(&reader, &table, &wanted, 2).unwrap();
    assert_eq!(paths[&target], "/a/first");

    // Classification must still read the last inode leaf even though
    // either earlier directory would fill the queue.
    let probe = CountingProvider::new(&tree.store);
    table.value(&probe, tail).unwrap().unwrap();
    let leaf = probe.calls().last().unwrap()[0];
    assert!(reader.demanded().contains(&leaf));
    tree.store.overwrite(leaf, Vec::new());
    assert!(matches!(
        locate(&tree.store, &table, &wanted, 2),
        Err(ContentError::IdentityMismatch)
    ));
}
