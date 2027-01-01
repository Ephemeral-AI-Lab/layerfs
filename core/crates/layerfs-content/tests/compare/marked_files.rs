//! `MarkedFiles`: the files a conflicted merge marked, found by inode in the
//! merged root and checked in a later one.
use crate::support::{
    disabled_scope,
    filesystem::CountingProvider,
    topology::{update_resident, Rowset, Shape, Tree, ROOT},
};
use layerfs_content::compare::tree::{root_changes, RootChanges};
use layerfs_content::filesystem::{FilesystemResources, FilesystemRootId};
use layerfs_content::merge::{
    paths_with_markers, Conflict, ConflictKind, MarkedFiles, MarkerCheck,
};
use layerfs_content::{construct_bytes, ConstructionPolicy, ObjectId};

const BLOCK: &[u8] = b"<<<<<<< ours\nleft\n=======\nright\n>>>>>>> theirs\n";

/// Stores `bytes` as a file and returns its content root.
fn stored(tree: &mut Tree, bytes: &[u8]) -> ObjectId {
    let policy = ConstructionPolicy::frozen_default();
    disabled_scope(|scope| {
        construct_bytes(
            policy,
            &policy.capacities(),
            bytes,
            &mut tree.store,
            scope.child("file"),
        )
    })
    .unwrap()
    .root
}

/// `rows` with each file of `contents` given its bytes, applied to `tree`.
fn update(tree: &mut Tree, mut rows: Rowset, contents: &[(u64, &[u8])]) -> FilesystemRootId {
    for &(serial, bytes) in contents {
        let mut inode = tree.stored(serial);
        inode.content_root = stored(tree, bytes);
        rows = rows.value(serial, inode);
    }
    let (saved, emitted) = update_resident(tree, &rows, FilesystemResources::default());
    tree.store.absorb(&emitted);
    saved.unwrap().root
}

fn conflict(path: &str) -> Conflict {
    Conflict {
        path: path.to_owned(),
        kind: ConflictKind::Content,
        hunks: Vec::new(),
    }
}

/// The marked files of `merged`, with the comparison's list or none of it.
fn find(tree: &mut Tree, merged: FilesystemRootId, path: &str, listed: bool) -> MarkedFiles {
    let written = [(stored(tree, BLOCK), true)];
    let changes = if listed {
        root_changes(&tree.store, tree.root, merged, 4096).unwrap()
    } else {
        RootChanges {
            truncated: true,
            ..RootChanges::default()
        }
    };
    let conflicts = [conflict(path)];
    MarkedFiles::find(
        &tree.store,
        tree.root,
        merged,
        &written,
        &changes,
        &conflicts,
    )
    .unwrap()
}

fn check(
    tree: &Tree,
    files: &MarkedFiles,
    merged: FilesystemRootId,
    root: FilesystemRootId,
    paths: &[&str],
) -> MarkerCheck {
    let paths: Vec<String> = paths.iter().map(|path| (*path).to_owned()).collect();
    disabled_scope(|scope| {
        files
            .clone()
            .check(&tree.store, merged, root, &paths, &[], scope)
    })
    .unwrap()
}

/// The inode is found whether the comparison listed its path or stopped
/// before it. A conflict's path names it then: where it is there, or through
/// the folder it was shown in, which the merge renamed.
#[test]
fn a_marked_file_is_found_when_the_comparison_stopped() {
    let mut shape = Shape::new();
    let folder = shape.dir(ROOT, "src");
    let file = shape.file(folder, "login.ts");
    shape.file(folder, "other.ts");
    let mut tree = shape.build();
    let renamed = Rowset::new().unbind(ROOT, "src").bind(ROOT, "app", folder);
    let merged = update(&mut tree, renamed, &[(file, BLOCK)]);
    for (path, listed, name) in [
        ("/src/login.ts", true, "/app/login.ts"),
        ("/app/login.ts", false, "/app/login.ts"),
        ("/src/login.ts", false, "/src/login.ts"),
    ] {
        let names = [(name.to_owned(), folder)];
        let files = find(&mut tree, merged, path, listed);
        assert_eq!(files.serials, [file], "{path} {listed}");
        assert_eq!(files.names, names, "{path} {listed}");
        let found = check(&tree, &files, merged, merged, &[path]);
        assert_eq!(found.marked, ["/app/login.ts"], "{path} {listed}");
    }
    // A merge that wrote no block has no marked file.
    let changes = root_changes(&tree.store, tree.root, merged, 4096).unwrap();
    let plain = [(stored(&mut tree, BLOCK), false)];
    let files = MarkedFiles::find(&tree.store, tree.root, merged, &plain, &changes, &[]).unwrap();
    assert_eq!(files, MarkedFiles::default());
}

/// A block behind a name nobody recorded is found by its inode, and named by
/// listing folders. Past the folders listed, the conflict's paths stand for
/// it: the check never drops it.
#[test]
fn a_marked_file_at_an_unrecorded_name_is_never_dropped() {
    for (folders, marked) in [(3, "/z-last/two"), (4200, "/a-one")] {
        let mut shape = Shape::new();
        let file = shape.file(ROOT, "a-one");
        for index in 0..folders {
            shape.dir(ROOT, &format!("d{index:04}"));
        }
        let last = shape.dir(ROOT, "z-last");
        shape.link(last, "two", file);
        let mut tree = shape.build();
        let merged = update(&mut tree, Rowset::new(), &[(file, BLOCK)]);
        let files = find(&mut tree, merged, "/a-one", true);
        assert_eq!(files.names, [("/a-one".to_owned(), ROOT)]);
        // At its reported name first; then only the other link is left.
        assert_eq!(
            check(&tree, &files, merged, merged, &["/a-one"]).marked,
            ["/a-one"]
        );
        let rows = Rowset::new().unbind(ROOT, "a-one");
        let unlinked = update(&mut tree, rows, &[(file, BLOCK)]);
        let found = check(&tree, &files, merged, unlinked, &["/a-one"]);
        assert_eq!(found.marked, [marked], "{folders} folders");
        assert_eq!(found.verdicts.len(), 1);
        // The refusal remembers the name it found, so the next check goes
        // there; one it could not name stays known by its inode.
        if folders == 3 {
            let named = found.files.names.iter().any(|(path, _)| path == marked);
            assert!(named, "{:?}", found.files);
        } else {
            assert_eq!(found.files, files);
        }
        let again = CountingProvider::new(&tree.store);
        let paths = ["/a-one".to_owned()];
        let next = disabled_scope(|scope| {
            (found.files.clone()).check(&again, merged, unlinked, &paths, &found.verdicts, scope)
        })
        .unwrap();
        assert_eq!((next.marked, next.files), (found.marked, found.files));
        if folders == 3 {
            assert!(again.waves().len() < 12, "{:?}", again.waves());
        }
    }
}

/// A retry over files still where they were reported reads what the check of
/// their paths alone read before, in the same waves.
#[test]
fn a_retry_at_the_reported_paths_reads_nothing_more() {
    let mut shape = Shape::new();
    let mut serials = Vec::new();
    let mut paths = Vec::new();
    for folder in 0..20 {
        let parent = shape.dir(ROOT, &format!("d{folder:02}"));
        for file in 0..20 {
            serials.push(shape.file(parent, &format!("f{file:02}")));
            paths.push(format!("/d{folder:02}/f{file:02}"));
        }
    }
    let mut tree = shape.build();
    let contents: Vec<_> = serials.iter().map(|&serial| (serial, BLOCK)).collect();
    let merged = update(&mut tree, Rowset::new(), &contents);
    let files = find(&mut tree, merged, &paths[0], true);
    assert_eq!((files.serials.len(), files.names.len()), (400, 400));
    let known = [(stored(&mut tree, BLOCK), true)];
    let by_path = CountingProvider::new(&tree.store);
    let before =
        disabled_scope(|scope| paths_with_markers(&by_path, merged, &paths, &known, scope))
            .unwrap();
    let by_file = CountingProvider::new(&tree.store);
    let after = disabled_scope(|scope| {
        files
            .clone()
            .check(&by_file, merged, merged, &paths, &known, scope)
    })
    .unwrap();
    assert_eq!(before.len(), 400);
    assert_eq!(after.marked, paths);
    assert_eq!(after.files, files);
    assert_eq!(by_file.demanded(), by_path.demanded());
    assert_eq!(by_file.waves(), by_path.waves());
}
