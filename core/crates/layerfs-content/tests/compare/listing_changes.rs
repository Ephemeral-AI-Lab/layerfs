//! The names that differ between two listings of many directories, read a
//! window of directories at a time.
use crate::support::{
    filesystem::{CountingProvider, TreeStore},
    topology::{update_resident, Rowset, Shape, ROOT},
};
use layerfs_content::compare::{
    binding_changes, inode_differences, listing_changes, ChangedDirectory, DifferenceWork,
    DIRECTORY_WINDOW,
};
use layerfs_content::filesystem::tree::entries::TreeTable;
use layerfs_content::filesystem::{FilesystemResources, FilesystemRootId};
use layerfs_content::object::inode_leaf::{InodeKind, InodeValue};
use layerfs_content::ContentError;

const SMALL: usize = 300;
const WIDE: usize = 4_000;

/// 300 directories that each lose a name and get one, one of 4,000 names that
/// loses its first and its last, and a new directory.
fn changed() -> (TreeStore, Vec<ChangedDirectory>) {
    let mut shape = Shape::new();
    let small = (0..SMALL)
        .map(|index| {
            let directory = shape.dir(ROOT, &format!("d{index:03}"));
            shape.file(directory, "gone");
            shape.file(directory, "kept");
            directory
        })
        .collect::<Vec<_>>();
    let wide = shape.dir(ROOT, "wide");
    for index in 0..WIDE {
        shape.file(wide, &format!("f{index:05}"));
    }
    let mut tree = shape.build();
    let mut next = tree.next;
    let mut rows = Rowset::new()
        .unbind(wide, "f00000")
        .unbind(wide, &format!("f{:05}", WIDE - 1));
    for directory in small {
        rows = rows
            .unbind(directory, "gone")
            .fresh(next, InodeKind::RegularFile)
            .bind(directory, "new", next);
        next += 1;
    }
    let rows = rows
        .mkdir(ROOT, "made", next)
        .fresh(next + 1, InodeKind::RegularFile)
        .bind(next, "inside", next + 1);
    let (after, emitted) = update_resident(&tree, &rows, FilesystemResources::default());
    tree.store.absorb(&emitted);
    let changed = directories(&tree.store, tree.root, after.unwrap().root);
    (tree.store, changed)
}

fn directories(
    store: &TreeStore,
    before: FilesystemRootId,
    after: FilesystemRootId,
) -> Vec<ChangedDirectory> {
    let [left, right] = [before, after].map(|root| TreeTable::open(store, root).unwrap());
    let listing = |value: Option<&InodeValue>| {
        value
            .filter(|value| value.kind == InodeKind::Directory)
            .map(|value| value.content_root)
    };
    let mut changed = Vec::new();
    let mut work = DifferenceWork::default();
    inode_differences(store, Some(&left), &right, &mut work, |serial, was, now| {
        if let Some(now) = listing(now) {
            changed.push((serial, listing(was), now));
        }
        Ok(())
    })
    .unwrap();
    changed
}

#[test]
fn many_listings_give_the_names_each_gives_alone_in_one_demand_a_window() {
    let (store, changed) = changed();
    assert_eq!(changed.len(), 1 + SMALL + 1 + 1, "with the root directory");
    let mut expected = Vec::new();
    let alone = CountingProvider::new(&store);
    for (parent, was, now) in &changed {
        let mut work = DifferenceWork::default();
        binding_changes(
            &alone,
            *was,
            Some(*now),
            &mut work,
            |name, before, after| {
                expected.push((*parent, name.clone(), before, after));
                Ok(())
            },
        )
        .unwrap();
    }
    let reader = CountingProvider::new(&store);
    let mut actual = Vec::new();
    listing_changes(&reader, &changed, |parent, name, before, after| {
        actual.push((parent, name.clone(), before, after));
        Ok(())
    })
    .unwrap();
    assert_eq!(actual, expected);
    assert_eq!(actual.len(), 1 + 2 * SMALL + 2 + 1);
    // Both root pages of every directory of a window come in one demand. Only
    // the two directories of more than one page ask for more.
    let windows = changed.len().div_ceil(DIRECTORY_WINDOW);
    let several_pages = 2;
    let waves = reader.waves();
    println!(
        "{} demands alone, {waves:?} by windows",
        alone.waves().len()
    );
    assert!(alone.waves().len() >= changed.len());
    assert!(waves.len() <= windows + 2 * several_pages, "{waves:?}");
    assert_eq!(reader.peak_wave(), 2 * DIRECTORY_WINDOW);
}

#[test]
fn a_refused_name_stops_the_walk() {
    let (store, changed) = changed();
    let reader = CountingProvider::new(&store);
    let mut names = 0;
    let stopped = listing_changes(&reader, &changed[1..], |_, _, _, _| {
        names += 1;
        if names == 10 {
            return Err(ContentError::OutputRejected);
        }
        Ok(())
    });
    assert_eq!(stopped, Err(ContentError::OutputRejected));
    assert_eq!(names, 10);
    assert_eq!(reader.waves().len(), 1, "the first window's root pages");
}
