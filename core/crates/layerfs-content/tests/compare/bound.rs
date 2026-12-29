//! Where a tree binds its inodes: recorded bindings that the tree still
//! holds, and the walk that needs no record, against every binding read from
//! the tree one directory at a time.
use crate::support::{
    filesystem::CountingProvider,
    topology::{listing, Shape, Tree, ROOT},
};
use layerfs_content::compare::{checked_bindings, walked_bindings, Bindings};
use layerfs_content::filesystem::tree::entries::TreeTable;
use layerfs_content::filesystem::PathName;
use layerfs_content::object::inode_leaf::InodeKind;
use std::collections::BTreeSet;

fn name(text: &str) -> PathName {
    PathName::new(text).unwrap()
}

/// Every binding of the tree, from one listing of each directory.
fn all(tree: &Tree) -> Bindings {
    let mut found = Bindings::new();
    let mut open = vec![ROOT];
    while let Some(directory) = open.pop() {
        for (entry, serial) in listing(&tree.store, tree.root, directory) {
            let bindings = found.entry(serial).or_default();
            bindings.push((directory, name(&entry)));
            if tree.stored(serial).kind == InodeKind::Directory {
                open.push(serial);
            }
        }
    }
    found.values_mut().for_each(|names| names.sort_unstable());
    found
}

/// The bindings of `wanted` and of every directory above them.
fn with_above(all: &Bindings, wanted: &BTreeSet<u64>) -> Bindings {
    let mut expected = Bindings::new();
    let mut open: Vec<u64> = wanted.iter().copied().collect();
    while let Some(serial) = open.pop() {
        let names = all.get(&serial).cloned().unwrap_or_default();
        open.extend(
            names
                .iter()
                .map(|(parent, _)| *parent)
                .filter(|p| *p != ROOT),
        );
        expected.insert(serial, names);
    }
    expected
}

#[test]
fn a_recorded_binding_counts_only_while_the_tree_holds_it() {
    let mut shape = Shape::new();
    let docs = shape.dir(ROOT, "docs");
    let deep = shape.dir(docs, "deep");
    let one = shape.file(deep, "one");
    let two = shape.file(deep, "two");
    shape.link(ROOT, "also-two", two);
    let other = shape.file(docs, "other");
    let absent = 9_999;
    let tree = shape.build();
    let table = TreeTable::open(&tree.store, tree.root).unwrap();
    let recorded: Bindings = [
        // its one name, among an old one that another file has now, one that
        // nothing has, and ones in a file and in a directory that is not there
        (
            one,
            vec![
                (docs, name("other")),
                (docs, name("gone")),
                (other, name("one")),
                (absent, name("one")),
                (deep, name("one")),
            ],
        ),
        // both names, in no order
        (two, vec![(deep, name("two")), (ROOT, name("also-two"))]),
        (deep, vec![(docs, name("deep"))]),
        // no record, an old one alone, the root, and an inode of another tree
        (docs, vec![]),
        (other, vec![(deep, name("other"))]),
        (ROOT, vec![]),
        (absent, vec![(docs, name("other"))]),
    ]
    .into();
    let (held, left) = checked_bindings(&tree.store, &table, recorded).unwrap();
    let expected: Bindings = [
        (one, vec![(deep, name("one"))]),
        (two, vec![(ROOT, name("also-two")), (deep, name("two"))]),
        (deep, vec![(docs, name("deep"))]),
        (ROOT, vec![]),
        (absent, vec![]),
    ]
    .into();
    assert_eq!(held, expected);
    assert_eq!(left, [(docs, vec![]), (other, vec![])].into());

    // A second name the record lacks leaves the inode over, with the name it
    // had there; the rest of a record completes it.
    let half: Bindings = [(two, vec![(docs, name("two")), (deep, name("two"))])].into();
    let (held, mut left) = checked_bindings(&tree.store, &table, half).unwrap();
    assert!(held.is_empty());
    assert_eq!(left, [(two, vec![(deep, name("two"))])].into());
    left.get_mut(&two).unwrap().push((ROOT, name("also-two")));
    let (held, left) = checked_bindings(&tree.store, &table, left).unwrap();
    assert_eq!(held[&two], expected[&two]);
    assert!(left.is_empty());
}

#[test]
fn many_recorded_bindings_are_checked_in_one_demand_a_level() {
    let mut shape = Shape::new();
    let mut files = Vec::new();
    for folder in 0..300 {
        let folder = shape.dir(ROOT, &format!("folder-{folder:03}"));
        files.extend((0..4).map(|file| shape.file(folder, &format!("file-{file}"))));
    }
    let tree = shape.build();
    let table = TreeTable::open(&tree.store, tree.root).unwrap();
    let every = all(&tree);
    let counting = CountingProvider::new(&tree.store);
    let recorded: Bindings = files
        .iter()
        .map(|file| (*file, every[file].clone()))
        .collect();
    let (held, left) = checked_bindings(&counting, &table, recorded.clone()).unwrap();
    assert_eq!(held, recorded);
    assert!(left.is_empty());
    // The inode table has two levels here, a directory one.
    assert!(counting.waves().len() <= 4, "{:?}", counting.waves());
}

/// More directories beside each other than wait at once, a chain of them, a
/// directory of many pages, and names of one file in all three.
#[test]
fn the_walk_finds_every_binding_however_wide_and_deep() {
    let mut shape = Shape::new();
    let wide = shape.dir(ROOT, "wide");
    let mut folders = Vec::new();
    for folder in 0..9_000 {
        folders.push(shape.dir(wide, &format!("folder-{folder:05}")));
    }
    let mut chain = ROOT;
    for level in 0..400 {
        chain = shape.dir(chain, &format!("level-{level}"));
    }
    let long = shape.dir(ROOT, "long");
    for file in 0..3_000 {
        shape.file(long, &format!("file-{file:05}"));
    }
    let near = shape.file(folders[0], "near");
    let last = shape.file(folders[8_999], "last");
    let file = shape.file(chain, "end");
    shape.link(folders[4_500], "end", file);
    shape.link(long, "file-01500-again", file);
    let tree = shape.build();
    let table = TreeTable::open(&tree.store, tree.root).unwrap();
    let every = all(&tree);
    for wanted in [
        BTreeSet::from([near]),
        BTreeSet::from([last]),
        BTreeSet::from([file]),
        BTreeSet::from([chain, folders[4_501], long]),
        BTreeSet::from([near, last, file, wide, ROOT]),
    ] {
        let counting = CountingProvider::new(&tree.store);
        let (found, left) = walked_bindings(&counting, &table, &wanted, usize::MAX).unwrap();
        let mut expected = with_above(&every, &wanted);
        if wanted.contains(&ROOT) {
            expected.insert(ROOT, vec![]);
        }
        assert_eq!(found, expected);
        assert!(left.is_empty());
        let waves = counting.waves().len();
        assert!(waves <= 1_300, "{waves} demands for 9,400 directories");
    }
    let nothing = walked_bindings(&tree.store, &table, &BTreeSet::new(), 1).unwrap();
    assert_eq!(nothing, (Bindings::new(), BTreeSet::new()));
    let absent = walked_bindings(&tree.store, &table, &[99_999].into(), 1).unwrap();
    assert_eq!(absent, ([(99_999, vec![])].into(), BTreeSet::new()));
}

/// A walk with a limit reads no more than about as many directories, counts a
/// long one by its names, and answers whole inodes only.
#[test]
fn a_walk_with_a_limit_ends_and_tells_what_it_did_not_find() {
    let mut shape = Shape::new();
    let long = shape.dir(ROOT, "a-long");
    let first = shape.file(long, "file-00000");
    for file in 1..30_000 {
        shape.file(long, &format!("file-{file:05}"));
    }
    let mut last = 0;
    for folder in 0..2_000 {
        let folder = shape.dir(ROOT, &format!("folder-{folder:04}"));
        last = shape.file(folder, "file");
    }
    // One name where the walk comes at once, the other in the long directory.
    let both = shape.file(ROOT, "both");
    shape.link(long, "z-both", both);
    let tree = shape.build();
    let table = TreeTable::open(&tree.store, tree.root).unwrap();
    let every = all(&tree);
    let wanted = BTreeSet::from([first, last, both]);
    let walk = |directories| {
        let counting = CountingProvider::new(&tree.store);
        let answer = walked_bindings(&counting, &table, &wanted, directories).unwrap();
        (answer, counting.waves().iter().sum::<usize>())
    };
    let ((found, left), objects) = walk(64);
    assert_eq!(found, with_above(&every, &[last].into()));
    assert_eq!(left, [first, both].into());
    assert!(objects < 200, "{objects}");
    // The long directory is the last one that is read, and only to its limit.
    let ((found, left), objects) = walk(2_100);
    assert_eq!(found, with_above(&every, &[first, last].into()));
    assert_eq!(left, [both].into());
    assert!(objects < 2_500, "{objects}");
    let ((found, left), _) = walk(usize::MAX);
    assert_eq!(found, with_above(&every, &wanted));
    assert!(left.is_empty());
}

/// The limit ends a walk in the middle of the folders one demand began: the
/// others are not read then, however many there are and however large.
#[test]
fn a_walk_with_a_limit_reads_as_little_of_many_large_folders_as_of_one() {
    const LIMIT: usize = 256;
    for (folders, files) in [(1, 20_000), (40, 20_000), (120, 5_000)] {
        let mut shape = Shape::new();
        let (mut first, mut last) = (None, ROOT);
        for folder in 0..folders {
            last = shape.dir(ROOT, &format!("folder-{folder:03}"));
            for file in 0..files {
                let file = shape.file(last, &format!("file-{file:05}"));
                first.get_or_insert((last, file));
            }
        }
        let (folder, near) = first.unwrap();
        let below = shape.dir(last, "zz");
        let far = shape.file(below, "far");
        let tree = shape.build();
        let table = TreeTable::open(&tree.store, tree.root).unwrap();
        let counting = CountingProvider::new(&tree.store);
        let (found, left) = walked_bindings(&counting, &table, &[near, far].into(), LIMIT).unwrap();
        let expected: Bindings = [
            (near, vec![(folder, name("file-00000"))]),
            (folder, vec![(ROOT, name("folder-000"))]),
        ]
        .into();
        assert_eq!((found, left), (expected, [far].into()));
        // 64 names for each folder of the limit: about 100 pages of names, at
        // most 330 of inode records, and those of the folders begun.
        let pages: usize = counting.waves().iter().sum();
        eprintln!("{folders} folders of {files} files: {pages} pages");
        assert!(pages < 3 * LIMIT, "{pages} pages, {folders} folders");
    }
}

/// Trees of random shape with random hard links, and records of random parts
/// of them with names of no use between.
#[test]
fn both_answers_are_the_bindings_of_a_whole_listing() {
    let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
    let mut random = move |below: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % below as u64) as usize
    };
    for _ in 0..60 {
        let mut shape = Shape::new();
        let mut folders = vec![ROOT];
        let mut files = Vec::new();
        for entry in 0..random(400) {
            let parent = folders[random(folders.len())];
            match random(10) {
                0..=2 => folders.push(shape.dir(parent, &format!("d{entry}"))),
                3 if !files.is_empty() => {
                    let file = files[random(files.len())];
                    shape.link(parent, &format!("l{entry}"), file);
                }
                _ => files.push(shape.file(parent, &format!("f{entry}"))),
            }
        }
        let tree = shape.build();
        let table = TreeTable::open(&tree.store, tree.root).unwrap();
        let every = all(&tree);
        let serials: Vec<u64> = every.keys().copied().collect();
        if serials.is_empty() {
            continue;
        }
        let wanted: BTreeSet<u64> = (0..random(40) + 1)
            .map(|_| serials[random(serials.len())])
            .collect();
        let (walked, left) = walked_bindings(&tree.store, &table, &wanted, usize::MAX).unwrap();
        assert_eq!(walked, with_above(&every, &wanted));
        assert!(left.is_empty());
        // Whatever the limit, an inode is answered whole or not at all. The
        // directories above a name of one that is not are answered too.
        let limit = random(40) + 1;
        let (walked, left) = walked_bindings(&tree.store, &table, &wanted, limit).unwrap();
        let whole = with_above(&every, &(&wanted - &left));
        assert!((whole.iter()).all(|(serial, names)| walked.get(serial) == Some(names)));
        assert!((walked.iter()).all(|(serial, names)| every[serial] == *names));
        assert!(left.iter().all(|serial| !walked.contains_key(serial)));

        let mut recorded = Bindings::new();
        let mut whole = BTreeSet::new();
        for serial in &wanted {
            let mut names = every[serial].clone();
            if random(4) == 0 {
                names.remove(random(names.len()));
            } else {
                whole.insert(*serial);
            }
            for stale in 0..random(4) {
                let parent = serials[random(serials.len())];
                names.push((parent, name(&format!("stale-{stale}"))));
                let other = serials[random(serials.len())];
                let taken = every[&other][0].clone();
                if other != *serial && !names.contains(&taken) {
                    names.push(taken);
                }
            }
            recorded.insert(*serial, names);
        }
        let (held, left) = checked_bindings(&tree.store, &table, recorded).unwrap();
        assert_eq!(held.keys().copied().collect::<BTreeSet<_>>(), whole);
        assert!(held.iter().all(|(serial, names)| every[serial] == *names));
        assert_eq!(
            left.keys().copied().collect::<BTreeSet<_>>(),
            &wanted - &whole
        );
        assert!((left.iter()).all(|(serial, names)| names.len() + 1 == every[serial].len()));
    }
}
