//! Import numbers entries breadth first by name, and yields the root and name
//! hints the whole-namespace constructor and a reader of the tree derive.
#![cfg(unix)]
use crate::support;
use layerfs_content::filesystem::tree::directory::read::{list_after, DirectoryReadWork};
use layerfs_content::filesystem::tree::entries::TreeTable;
use layerfs_content::filesystem::{scope_for_seed, DirectoryRoot, FilesystemRootId};
use layerfs_content::object::inode_leaf::{InodeKind, InodeValue};
use layerfs_content::{
    build_filesystem, compare::new_bindings, DirectoryUpdate, DiscardingConsumer, FilesystemInput,
    FilesystemObjects, FilesystemResources, InodeUpdate,
};
use layerfs_history::{catalog::write_bindings, BindingHint};
use layerfs_persistence::HINT_BATCH_ROWS;
use layerfs_project::Initialized;
use layerfs_storage::Storage;
use std::{
    collections::{BTreeMap, VecDeque},
    fs,
    os::unix::{
        ffi::OsStrExt,
        fs::{symlink, MetadataExt},
    },
    path::PathBuf,
    sync::Arc,
};
use support::{memory_history::MemoryHistory, memory_metadata::MemoryMetadata, Fixture};

const WIDE: usize = 1300;

/// The order the contract fixes: breadth first, children by name bytes,
/// later paths of one host regular file sharing its first position.
fn expected_positions(fixture: &Fixture) -> BTreeMap<String, u64> {
    let mut positions = BTreeMap::from([(String::new(), 0)]);
    let mut first = BTreeMap::new();
    let mut pending = VecDeque::from([(fixture.source.clone(), String::new())]);
    let mut next = 1;
    while let Some((directory, logical)) = pending.pop_front() {
        let mut children: Vec<PathBuf> = fs::read_dir(&directory)
            .unwrap()
            .map(|child| child.unwrap().path())
            .collect();
        children.sort_by(|a, b| {
            let (a, b) = (a.file_name().unwrap(), b.file_name().unwrap());
            a.as_bytes().cmp(b.as_bytes())
        });
        for child in children {
            let name = child.file_name().unwrap().to_str().unwrap();
            let path = if logical.is_empty() {
                name.to_owned()
            } else {
                format!("{logical}/{name}")
            };
            let metadata = fs::symlink_metadata(&child).unwrap();
            let position = if metadata.is_file() {
                *first
                    .entry((metadata.dev(), metadata.ino()))
                    .or_insert(next)
            } else {
                next
            };
            next += 1;
            positions.insert(path.clone(), position);
            if metadata.is_dir() {
                pending.push_back((child, path));
            }
        }
    }
    positions
}

/// Every path has the serial its position gives it.
fn check_positions(store: &Storage, done: &Initialized, expected: &BTreeMap<String, u64>) {
    let reader = store.reader().unwrap();
    let tree = TreeTable::open(&reader, FilesystemRootId(done.root)).unwrap();
    assert_eq!(done.entries as usize, expected.len());
    for (path, position) in expected {
        let serial = tree.at(&reader, path).unwrap();
        assert_eq!(serial, Some(done.root_serial + position), "{path}");
    }
}

/// The names recorded are those a reader finds in the saved tree, in the same
/// batches: what a Store makes of a batch depends on its rows alone.
fn check_hints(store: &Storage, done: &Initialized, history: &MemoryHistory) {
    let reader = store.reader().unwrap();
    let tree = TreeTable::open(&reader, FilesystemRootId(done.root)).unwrap();
    let mut read: Vec<Vec<BindingHint>> = Vec::new();
    write_bindings(
        HINT_BATCH_ROWS,
        |rows| {
            read.push(rows.to_vec());
            Ok(())
        },
        |visit| new_bindings(&reader, None, &tree, visit),
    )
    .unwrap();
    assert_eq!(*history.bindings.lock().unwrap(), read);
}

#[test]
fn wide_nested_aliased_root_equals_the_whole_namespace_constructor() {
    let fixture = Fixture::new(0);
    let source = &fixture.source;
    for directory in ["wide/zz-dir", "empty", "a/b/c", "a/empty-too"] {
        fs::create_dir_all(source.join(directory)).unwrap();
    }
    // Created in descending order: name order is Init's, not the host's.
    for n in (0..WIDE).rev() {
        let body = vec![(n % 251) as u8; n % 97 + 1];
        fs::write(source.join(format!("wide/n{n:05}")), body).unwrap();
    }
    fs::write(source.join("wide/zz-dir/inner"), b"inner").unwrap();
    fs::write(source.join("a/b/c/file"), b"deep").unwrap();
    symlink("n00003", source.join("wide/aa-link")).unwrap();
    symlink("../missing", source.join("a/dangling")).unwrap();
    fs::hard_link(source.join("wide/n00007"), source.join("a/alias")).unwrap();
    fs::hard_link(source.join("wide/n00007"), source.join("a/b/alias-two")).unwrap();
    let expected = expected_positions(&fixture);

    let store = support::storage(Arc::new(MemoryMetadata::default()));
    let history = MemoryHistory::default();
    let initialized = fixture.run(&store, &history);
    let work = initialized.namespace_work;
    assert_eq!(initialized.entries as usize, expected.len());
    assert_eq!(work.entries, expected.len());
    assert_eq!(work.directory_children, WIDE + 2);
    assert_eq!(work.regular_aliases, 2);
    assert_eq!(work.unique_files, WIDE + 2);
    assert_eq!(work.directory_bindings, expected.len() - 1);
    let left: Vec<_> = fs::read_dir(&fixture.path)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(left, [std::ffi::OsString::from("input")]);

    check_positions(&store, &initialized, &expected);
    check_hints(&store, &initialized, &history);

    // Read the published tree back and restate it as one whole-namespace input.
    let reader = store.reader().unwrap();
    let tree = TreeTable::open(&reader, FilesystemRootId(initialized.root)).unwrap();
    let inode = |serial| tree.value(&reader, serial).unwrap().expect("bound inode");
    let resolve = |path: &str| {
        let serial = tree.at(&reader, path).unwrap().expect(path);
        (serial, inode(serial))
    };
    let root_serial = initialized.root_serial;
    let (_, alias) = resolve("a/b/alias-two");
    assert_eq!(alias.kind, InodeKind::RegularFile);
    assert_eq!(alias.namespace_ref_count, 3);
    let empty = resolve("empty");
    let other = resolve("a/empty-too");
    assert_eq!(empty.1.content_root, other.1.content_root);
    assert_ne!(empty.0, other.0);

    let mut values: BTreeMap<u64, InodeValue> = BTreeMap::new();
    let mut directories = Vec::new();
    let mut pending = VecDeque::from([root_serial]);
    values.insert(root_serial, inode(root_serial));
    while let Some(parent) = pending.pop_front() {
        let mut changes = Vec::new();
        let mut after = None;
        loop {
            let page = list_after(
                &reader,
                DirectoryRoot(values[&parent].content_root),
                after.as_ref(),
                100,
                1 << 16,
                &mut DirectoryReadWork::default(),
            )
            .unwrap();
            for (name, serial) in page.entries {
                let value = inode(serial);
                if values.insert(serial, value).is_none() && value.kind == InodeKind::Directory {
                    pending.push_back(serial);
                }
                changes.push((name, Some(serial)));
            }
            match page.continuation {
                Some(next) => after = Some(next),
                None => break,
            }
        }
        directories.push(DirectoryUpdate { parent, changes });
    }
    directories.sort_by_key(|directory| directory.parent);
    let (wide, _) = resolve("wide");
    let listed = directories
        .iter()
        .find(|directory| directory.parent == wide)
        .unwrap();
    assert_eq!(listed.changes.len(), WIDE + 2);
    let serials: Vec<u64> = values.keys().copied().collect();
    let inodes: Vec<InodeUpdate> = values
        .iter()
        .map(|(serial, value)| InodeUpdate {
            serial: *serial,
            value: InodeValue {
                namespace_ref_count: 0,
                // The constructor must derive every directory root and count.
                content_root: match value.kind {
                    InodeKind::Directory => {
                        value.metadata_root.root().unwrap_or(value.content_root)
                    }
                    _ => value.content_root,
                },
                ..*value
            },
        })
        .collect();
    let input = FilesystemInput {
        base: None,
        scope: scope_for_seed([29; 32]),
        root_serial,
        directories: &directories,
        inodes: &inodes,
        new_inodes: &serials,
        resources: FilesystemResources::default(),
    };
    let mut discard = DiscardingConsumer::new();
    let rebuilt = {
        let mut objects = FilesystemObjects::new(&reader, &mut discard);
        build_filesystem(&mut objects, &input, None).unwrap()
    };
    assert_eq!(rebuilt.root.0, initialized.root);
    println!("S9_POSITIONS entries={} work={work:?}", initialized.entries);
}

/// Folders of a few names around 512, which older versions numbered by
/// another way: files, folders and links between them, and names of files in
/// one of the other folders.
#[test]
fn folders_of_511_to_513_names_are_numbered_alike() {
    let fixture = Fixture::new(0);
    for width in [511, 512, 513] {
        let folder = fixture.source.join(format!("w{width}"));
        fs::create_dir(&folder).unwrap();
        for n in (0..width).rev() {
            let name = folder.join(format!("n{:03}", n * 7919 % width));
            match n % 16 {
                0 => fs::create_dir(name).unwrap(),
                1 => symlink(format!("to-{n}"), name).unwrap(),
                2 if width > 511 => {
                    let other = format!("w511/n{:03}", n * 7919 % 511);
                    fs::hard_link(fixture.source.join(other), name).unwrap();
                }
                _ => fs::write(name, format!("{width}-{n}")).unwrap(),
            }
        }
    }
    let store = support::storage(Arc::new(MemoryMetadata::default()));
    let history = MemoryHistory::default();
    let initialized = fixture.run(&store, &history);
    assert_eq!(initialized.namespace_work.directory_children, 513);
    assert_eq!(initialized.namespace_work.regular_aliases, 64);
    check_positions(&store, &initialized, &expected_positions(&fixture));
    check_hints(&store, &initialized, &history);
}

/// Names that fill several batches of hints, and link targets that are far
/// larger together than what is kept of them.
const VERY_WIDE: usize = 17_000;

#[test]
fn a_very_wide_folder_of_links_is_in_name_order() {
    let fixture = Fixture::new(0);
    let wide = fixture.source.join("wide");
    fs::create_dir(&wide).unwrap();
    // Opaque dangling targets near the host path limit; never traversed.
    let long = "missing/".repeat(120);
    for n in 0..VERY_WIDE {
        let name = (n * 7919) % VERY_WIDE;
        symlink(format!("{long}{name}"), wide.join(format!("s{name:05}"))).unwrap();
    }
    let store = support::storage(Arc::new(MemoryMetadata::default()));
    let history = MemoryHistory::default();
    let initialized = fixture.run(&store, &history);
    let work = initialized.namespace_work;
    assert_eq!(initialized.entries as usize, VERY_WIDE + 2);
    assert_eq!(work.directory_children, VERY_WIDE);
    assert_eq!(work.directory_bindings, VERY_WIDE + 1);
    assert_eq!(work.unique_files, 0);
    // The targets alone are over 16 MB; the blocks of the rows are under 5.
    assert!(work.rows_bytes < 5 << 20, "{work:?}");
    check_hints(&store, &initialized, &history);

    let reader = store.reader().unwrap();
    let tree = TreeTable::open(&reader, FilesystemRootId(initialized.root)).unwrap();
    let parent = tree.at(&reader, "wide").unwrap().unwrap();
    assert_eq!(parent, initialized.root_serial + 1);
    let directory = tree.value(&reader, parent).unwrap().unwrap();
    let (mut after, mut listed) = (None, 0usize);
    loop {
        let page = list_after(
            &reader,
            DirectoryRoot(directory.content_root),
            after.as_ref(),
            500,
            1 << 16,
            &mut DirectoryReadWork::default(),
        )
        .unwrap();
        for (name, serial) in page.entries {
            assert_eq!(name.as_bytes(), format!("s{listed:05}").as_bytes());
            assert_eq!(serial, parent + 1 + listed as u64);
            listed += 1;
        }
        match page.continuation {
            Some(next) => after = Some(next),
            None => break,
        }
    }
    assert_eq!(listed, VERY_WIDE);
    let last = format!("wide/s{:05}", VERY_WIDE - 1);
    let last = tree.at(&reader, &last).unwrap().unwrap();
    let last = tree.value(&reader, last).unwrap().unwrap();
    assert_eq!(last.kind, InodeKind::Symlink);
    println!("S9_POSITIONS_WIDE work={work:?}");
}
