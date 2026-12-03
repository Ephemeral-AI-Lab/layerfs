use crate::support::{
    disabled_scope,
    filesystem::CountingProvider,
    topology::{update_resident, Rowset, Shape, ROOT},
};
use layerfs_content::compare::text::MAXIMUM_TEXT_BYTES;
use layerfs_content::compare::{Memo, TreeTable};
use layerfs_content::file::read_all_bounded;
use layerfs_content::filesystem::name::path::PathName;
use layerfs_content::filesystem::{FilesystemResources, FilesystemRootId};
use layerfs_content::merge::paths_with_markers;
use layerfs_content::{construct_bytes, ConstructionPolicy, ContentError, ObjectRole};

const BLOCK: &[u8] = b"<<<<<<< ours\nleft\n=======\nright\n>>>>>>> theirs";

fn save_files(files: &[(&str, &[u8])]) -> (crate::support::topology::Tree, FilesystemRootId) {
    let mut shape = Shape::new();
    let serials: Vec<_> = files
        .iter()
        .map(|(name, _)| shape.file(ROOT, name))
        .collect();
    let mut tree = shape.build();
    let mut rows = Rowset::new();
    let policy = ConstructionPolicy::frozen_default();
    for ((_, bytes), serial) in files.iter().zip(serials) {
        let mut inode = tree.stored(serial);
        let file = disabled_scope(|scope| {
            construct_bytes(
                policy,
                &policy.capacities(),
                bytes,
                &mut tree.store,
                scope.child("file"),
            )
        })
        .unwrap();
        inode.content_root = file.root;
        rows = rows.value(serial, inode);
    }
    let (saved, emitted) = update_resident(&tree, &rows, FilesystemResources::default());
    tree.store.absorb(&emitted);
    (tree, saved.unwrap().root)
}

#[test]
fn conflict_markers_are_found_across_windows_and_keep_text_semantics() {
    let window = MAXIMUM_TEXT_BYTES as usize;
    let mut split_open = vec![b'x'; window - 5];
    split_open.push(b'\n');
    split_open.extend_from_slice(BLOCK);

    let mut split_utf8 = vec![b'x'; window - 2];
    split_utf8.extend_from_slice("🦀\n".as_bytes());
    split_utf8.extend_from_slice(BLOCK);

    let mut split_separator = b"<<<<<<< ours\n".to_vec();
    split_separator.resize(2 * window - 4, b'x');
    split_separator.extend_from_slice(b"\n=======\n>>>>>>> theirs\n");
    let mut bad_separator = split_separator.clone();
    bad_separator.insert(2 * window + 4, b' ');

    let mut late_nul = BLOCK.to_vec();
    late_nul.push(b'\n');
    late_nul.resize(window + 1, b'x');
    let mut incomplete_utf8 = late_nul.clone();
    incomplete_utf8.extend_from_slice(&[0xf0, 0x9f]);
    let mut invalid_utf8 = late_nul.clone();
    invalid_utf8.extend_from_slice(&[0xe0, 0x80, 0x80]);
    late_nul.push(0);

    let (tree, root) = save_files(&[
        ("small", BLOCK),
        ("split-open", &split_open),
        ("split-utf8", &split_utf8),
        ("split-separator", &split_separator),
        ("bad-separator", &bad_separator),
        ("late-nul", &late_nul),
        ("incomplete-utf8", &incomplete_utf8),
        ("invalid-utf8", &invalid_utf8),
        ("unlisted", BLOCK),
    ]);
    let paths = [
        "/late-nul",
        "/split-separator",
        "/small",
        "/bad-separator",
        "/split-utf8",
        "/missing",
        "/split-open",
        "/incomplete-utf8",
        "/invalid-utf8",
    ]
    .map(str::to_owned);
    let found =
        disabled_scope(|scope| paths_with_markers(&tree.store, root, &paths, scope)).unwrap();
    assert_eq!(
        found,
        ["/split-separator", "/small", "/split-utf8", "/split-open"]
    );
}

#[test]
fn small_conflict_markers_keep_the_whole_file_read_path() {
    let (tree, root) = save_files(&[("small", BLOCK)]);
    let store = CountingProvider::new(&tree.store);
    let found =
        disabled_scope(|scope| paths_with_markers(&store, root, &["/small".to_owned()], scope))
            .unwrap();
    assert_eq!(found, ["/small"]);
    // The same Store work as the path lookup, its pages shared through one
    // memo (#272), plus one bounded whole-file read.
    let reference = CountingProvider::new(&tree.store);
    let pages = Memo::new(&reference);
    let table = TreeTable::open(&pages, root).unwrap();
    let name = PathName::new("small").unwrap();
    let serial = table
        .lookup(&pages, table.root_serial(), &name)
        .unwrap()
        .unwrap();
    let value = table.value(&pages, serial).unwrap().unwrap();
    let mut bytes = Vec::new();
    disabled_scope(|scope| {
        read_all_bounded(
            &reference,
            value.content_root,
            MAXIMUM_TEXT_BYTES,
            &mut bytes,
            scope.child("read"),
        )
    })
    .unwrap();
    assert_eq!(bytes, BLOCK);
    assert_eq!(store.waves(), reference.waves());
    assert_eq!(store.demanded(), reference.demanded());
}

#[test]
fn scanning_an_oversized_binary_file_stops_at_its_first_binary_window() {
    let mut bytes = BLOCK.to_vec();
    bytes.extend_from_slice(b"\n\0");
    bytes.resize(3 * MAXIMUM_TEXT_BYTES as usize, b'x');
    bytes.extend_from_slice(b"unique damaged tail");
    let (mut tree, root) = save_files(&[("binary", &bytes)]);
    let &(late_chunk, _) = tree
        .store
        .order()
        .iter()
        .rev()
        .find(|(_, role)| *role == ObjectRole::Chunk)
        .unwrap();
    tree.store.overwrite(late_chunk, Vec::new());
    // The damaged tail is never read: the NUL in the first window decides.
    let found = disabled_scope(|scope| {
        paths_with_markers(&tree.store, root, &["/binary".to_owned()], scope)
    })
    .unwrap();
    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn scanning_an_oversized_file_propagates_a_late_provider_failure() {
    let mut bytes = BLOCK.to_vec();
    bytes.push(b'\n');
    bytes.resize(MAXIMUM_TEXT_BYTES as usize + 10, b'x');
    bytes.extend_from_slice(b"unique damaged tail");
    let (mut tree, root) = save_files(&[("damaged", &bytes)]);
    let &(late_chunk, _) = tree
        .store
        .order()
        .iter()
        .rev()
        .find(|(_, role)| *role == ObjectRole::Chunk)
        .unwrap();
    tree.store.overwrite(late_chunk, Vec::new());
    let found = disabled_scope(|scope| {
        paths_with_markers(&tree.store, root, &["/damaged".to_owned()], scope)
    });
    assert!(matches!(found, Err(ContentError::IdentityMismatch)));
}
