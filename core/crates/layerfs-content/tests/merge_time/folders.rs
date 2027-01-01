//! The stamp over many changed folders and files: what it asks the Store for
//! follows windows of them, and what it decides does not depend on how they
//! were read.

use std::collections::BTreeMap;

use layerfs_content::filesystem::tree::entries::{list_directory, TreeTable};
use layerfs_content::filesystem::FilesystemRootId;
use layerfs_content::inode_leaf::{InodeKind, InodeValue};
use layerfs_content::merge::{stamp_branch_merge, stamp_publication};
use layerfs_telemetry::timer::Timing;

use crate::model::{take, Body, Model, Node, Records, Sink, Store, NOW, ROOT};
use crate::oracle::time_of;

fn merge(store: &Store, before: FilesystemRootId, after: FilesystemRootId) -> FilesystemRootId {
    let mut records = Records::default();
    Timing::disabled("test.merge", |timing| {
        let sink = &mut Sink(store);
        stamp_branch_merge(store, sink, before, after, NOW, None, &mut records, timing)
    })
    .0
    .expect("merge time")
    .root
}

fn publish(store: &Store, before: FilesystemRootId, after: FilesystemRootId) -> FilesystemRootId {
    let mut records = Records::default();
    Timing::disabled("test.publish", |timing| {
        let sink = &mut Sink(store);
        stamp_publication(store, sink, before, after, NOW, &mut records, timing)
    })
    .0
    .expect("publication time")
}

/// Every path of a tree and the value bound there.
fn listing(store: &Store, root: FilesystemRootId) -> BTreeMap<String, InodeValue> {
    let tree = TreeTable::open(store, root).expect("tree");
    let mut found = BTreeMap::new();
    let mut folders = vec![(String::new(), tree.root_serial())];
    while let Some((path, serial)) = folders.pop() {
        let value = tree.value(store, serial).expect("value").expect("bound");
        if value.kind == InodeKind::Directory {
            list_directory(store, value.content_root, |name, child| {
                let name = name.as_str();
                folders.push((format!("{path}/{name}").trim_matches('/').into(), child));
                Ok(true)
            })
            .expect("listing");
        }
        found.insert(path, value);
    }
    found
}

fn time(store: &Store, tree: &BTreeMap<String, InodeValue>, path: &str) -> (i64, u32) {
    time_of(store, &tree[path]).expect("time")
}

fn file(text: String, mtime: i64) -> Node {
    Node::file(text.as_bytes(), mtime)
}

/// `count` folders, twenty to a parent, with a file in each.
fn wide(count: usize, next: &mut u64) -> Model {
    let mut model = Model::new();
    for index in 0..count {
        let parent = format!("p{}", index / 20);
        if index % 20 == 0 {
            model.add(&parent, take(next), Node::directory());
        }
        let folder = format!("{parent}/d{index}");
        model.add(&folder, take(next), Node::directory());
        let node = file(format!("f {index}\n"), 1_000);
        model.add(&format!("{folder}/f"), take(next), node);
    }
    model
}

/// The same tree with every inode below the root made again, as an install
/// that first removes the old folder does: every third file has new bytes.
fn again(model: &Model, next: &mut u64) -> Model {
    let mut new = Model::new();
    for (path, serial) in &model.paths {
        if path.is_empty() {
            continue;
        }
        let mut node = model.nodes[serial].clone();
        node.mtime.0 += 500;
        let serial = take(next);
        if let Body::File(bytes) = &mut node.body {
            if serial % 3 == 0 {
                bytes.push(b'+');
            }
        }
        new.add(path, serial, node);
    }
    new
}

/// One kind of change in every one of `count` folders; the requests of a
/// merge and of a publication over it.
fn demands(count: usize, change: &str) -> [u64; 2] {
    let store = Store::default();
    store.lengths.set(true);
    let mut next = ROOT;
    let base = wide(count, &mut next);
    let mut after = base.clone();
    let files = base.paths_where(|node| matches!(node.body, Body::File(_)));
    match change {
        "again" => after = again(&base, &mut next),
        _ => {
            for path in files {
                let node = file(format!("{change} {path}\n"), 1_500);
                let folder = path.trim_end_matches("/f");
                match change {
                    "add" => after.add(&format!("{folder}/n"), take(&mut next), node),
                    "remove" => after.unbind(&path),
                    "edit" => {
                        after.nodes.insert(base.paths[&path], node);
                    }
                    "replace" => {
                        after.unbind(&path);
                        after.add(&path, take(&mut next), node);
                    }
                    _ => unreachable!("{change}"),
                }
            }
        }
    }
    let [base, after] = [&base, &after].map(|model| model.build(&store));
    [merge, publish].map(|stamp| {
        store.forget_reads();
        stamp(&store, base, after);
        store.demands()
    })
}

#[test]
fn requests_follow_windows_and_not_folders_or_files() {
    let (small, large) = (200, 2_000);
    for change in ["add", "remove", "edit", "replace", "again"] {
        let (few, many) = (demands(small, change), demands(large, change));
        eprintln!("DEMANDS {change}: {small} folders {few:?}, {large} folders {many:?}");
        for (few, many) in few.into_iter().zip(many) {
            // One request for each folder more would be 1,800 more.
            assert!(
                many <= few + (large - small) as u64 / 6,
                "{change}: {few} requests for {small} folders, {many} for {large}"
            );
        }
    }
}

/// Folders with many replaced names each: a round stops at some of them, and
/// the listings it read for the others are not read again and again.
#[test]
fn folders_of_many_replaced_names_are_not_read_over_and_over() {
    let store = Store::default();
    store.lengths.set(true);
    let mut next = ROOT;
    let (folders, names) = (150, 300);
    let mut base = Model::new();
    for folder in 0..folders {
        base.add(&format!("d{folder}"), take(&mut next), Node::directory());
        for name in 0..names {
            let node = file(format!("{folder} {name}\n"), 1_000);
            base.add(&format!("d{folder}/{name}"), take(&mut next), node);
        }
    }
    let after = again(&base, &mut next);
    let [base, after] = [&base, &after].map(|model| model.build(&store));
    for stamp in [merge, publish] {
        store.forget_reads();
        stamp(&store, base, after);
        let (reads, demands) = (store.reads(), store.demands());
        eprintln!("MANY NAMES: {reads} objects read in {demands} requests");
        // 13,686 when every round asked for as many folders as it may.
        assert!(reads <= 10_000, "{reads} objects read");
    }
}

/// `count` packages, each a chain of `depth` folders with `files` files each.
fn deep(count: usize, depth: usize, files: usize, next: &mut u64) -> Model {
    let mut model = Model::new();
    for package in 0..count {
        let mut folder = format!("p{package}");
        for level in 0..depth {
            model.add(&folder, take(next), Node::directory());
            for name in 0..files {
                let node = file(format!("{package} {level} {name}\n"), 1_000);
                model.add(&format!("{folder}/{name}"), take(next), node);
            }
            folder.push_str("/d");
        }
    }
    model
}

/// Many deep folders made again hold more than is kept read ahead. What was
/// read is used and not dropped to be read again: the pass asks for less than
/// one folder at a time would, and reads no object much more than once.
#[test]
fn a_deep_tree_made_again_is_read_once() {
    let (depth, files) = (6, 10);
    for (count, objects, requests) in [(30, 1_500, 200), (300, 13_000, 1_800)] {
        let store = Store::default();
        store.lengths.set(true);
        let mut next = ROOT;
        let base = deep(count, depth, files, &mut next);
        let after = again(&base, &mut next);
        let [base, after] = [&base, &after].map(|model| model.build(&store));
        for stamp in [merge, publish] {
            store.forget_reads();
            stamp(&store, base, after);
            let (reads, demands) = (store.reads(), store.demands());
            eprintln!("DEEP {count}: {reads} objects read in {demands} requests");
            assert!(reads <= objects, "{count}: {reads} objects read");
            assert!(demands <= requests, "{count}: {demands} requests");
        }
    }
}

/// A chain of folders that ends in a large tree, beside packages that the
/// chain is met before: what is kept fills with the packages. The large tree
/// is then still read in rounds and not a folder at a time.
#[test]
fn a_large_tree_met_when_the_limit_is_reached_is_read_in_rounds() {
    let requests = [10, 40].map(|wide| {
        let store = Store::default();
        store.lengths.set(true);
        let mut next = ROOT;
        let mut base = deep(250, 6, 10, &mut next);
        // The folder deferred last is walked first.
        let mut folder = "z".to_owned();
        for _ in 0..8 {
            base.add(&folder, take(&mut next), Node::directory());
            folder.push_str("/c");
        }
        base.add(&folder, take(&mut next), Node::directory());
        for index in 0..wide * wide {
            let parent = format!("{folder}/{}", index / wide);
            if index % wide == 0 {
                base.add(&parent, take(&mut next), Node::directory());
            }
            let below = format!("{parent}/{index}");
            base.add(&below, take(&mut next), Node::directory());
            let node = file(format!("large {index}\n"), 1_000);
            base.add(&format!("{below}/f"), take(&mut next), node);
        }
        let after = again(&base, &mut next);
        let [base, after] = [&base, &after].map(|model| model.build(&store));
        store.forget_reads();
        publish(&store, base, after);
        store.demands()
    });
    eprintln!("CHAIN: {requests:?} requests");
    // 1,530 folders more; read one at a time they were 11,281 requests more.
    assert!(requests[1] <= requests[0] + 800, "{requests:?} requests");
}

/// Folders that hold a link to one same file have the same listings: they
/// are read once for all of them.
#[test]
fn folders_with_the_same_links_are_read_once() {
    let requests = [200, 2_000].map(|count| {
        let store = Store::default();
        store.lengths.set(true);
        let mut next = ROOT;
        let (mut base, mut after) = (Model::new(), Model::new());
        let (old, new) = (take(&mut next), take(&mut next));
        for folder in 0..count {
            let (folder, serial) = (format!("d{folder}"), take(&mut next));
            for (model, file, text) in [(&mut base, old, "old\n"), (&mut after, new, "new\n")] {
                model.add(&folder, serial, Node::directory());
                model.add(
                    &format!("{folder}/f"),
                    file,
                    Node::file(text.as_bytes(), 1_000),
                );
            }
        }
        let [base, after] = [&base, &after].map(|model| model.build(&store));
        store.forget_reads();
        merge(&store, base, after);
        store.demands()
    });
    eprintln!("SAME LINKS: {requests:?} requests");
    assert!(requests[1] <= requests[0] + 300, "{requests:?} requests");
}

/// A tree made again, deeper and larger than what is kept read ahead, with a
/// folder of more than one page: every file with main's bytes at its path
/// keeps main's time, every other one gets the clock.
#[test]
fn a_tree_made_again_past_every_window_keeps_the_times_of_the_same_bytes() {
    let mut next = ROOT;
    let mut base = Model::new();
    for top in 0..40 {
        base.add(&format!("t{top}"), take(&mut next), Node::directory());
        for below in 0..45 {
            let folder = format!("t{top}/b{below}");
            base.add(&folder, take(&mut next), Node::directory());
            for name in 0..3 {
                let node = file(format!("{top} {below} {name}\n"), 1_000 + name);
                base.add(&format!("{folder}/{name}"), take(&mut next), node);
            }
        }
    }
    base.add("t7/large", take(&mut next), Node::directory());
    for name in 0..2_500 {
        let node = file(format!("large {name}\n"), 1_100);
        base.add(&format!("t7/large/{name}"), take(&mut next), node);
    }
    let after = again(&base, &mut next);
    for lengths in [true, false] {
        let store = Store::default();
        store.lengths.set(lengths);
        let [before, after] = [&base, &after].map(|model| model.build(&store));
        let main = listing(&store, before);
        let published = listing(&store, publish(&store, before, after));
        let (mut kept, mut stamped) = (0, 0);
        for (path, value) in &published {
            if value.kind != InodeKind::RegularFile {
                continue;
            }
            let same = value.content_root == main[path].content_root;
            let expected = if same { time(&store, &main, path) } else { NOW };
            assert_eq!(time(&store, &published, path), expected, "{path}");
            *if same { &mut kept } else { &mut stamped } += 1;
        }
        assert!(kept > 4_000 && stamped > 2_000, "{kept} kept, {stamped}");
    }
}

/// A folder that existed on main and was changed is moved over another one:
/// its file is compared with the one it replaced in its own folder and with
/// the one that was at its new path. The folder deferred last is decided
/// first, so the later answer is that of the folder with the lower serial.
#[test]
fn a_changed_folder_moved_over_another_is_decided_in_the_order_of_the_walk() {
    for (parent_first, expected) in [(true, (1_002, 7)), (false, NOW)] {
        for others in [0, 300] {
            let store = Store::default();
            store.lengths.set(true);
            let mut next = ROOT;
            let mut base = Model::new();
            let (first, second) = (take(&mut next), take(&mut next));
            let (parent, moved) = match parent_first {
                true => (first, second),
                false => (second, first),
            };
            base.add("parent", parent, Node::directory());
            base.add("moved", moved, Node::directory());
            base.add("parent/at", take(&mut next), Node::directory());
            base.add("moved/x", take(&mut next), file("own\n".into(), 1_001));
            base.add("parent/at/x", take(&mut next), file("same\n".into(), 1_002));
            let mut after = base.clone();
            // Folders changed beside them, so that they are read together.
            for index in 0..others {
                let folder = format!("o{index}");
                let serial = take(&mut next);
                base.add(&folder, serial, Node::directory());
                after.add(&folder, serial, Node::directory());
                let node = file("other\n".into(), 1_500);
                after.add(&format!("{folder}/n"), take(&mut next), node);
            }
            after.unbind("parent/at/x");
            after.unbind("parent/at");
            after.unbind("moved/x");
            after.unbind("moved");
            after.add("parent/at", moved, Node::directory());
            let node = file("same\n".into(), 1_500);
            after.add("parent/at/x", take(&mut next), node);
            let [before, after] = [&base, &after].map(|model| model.build(&store));
            let published = listing(&store, publish(&store, before, after));
            assert_eq!(
                time(&store, &published, "parent/at/x"),
                expected,
                "parent first: {parent_first}, {others} others"
            );
        }
    }
}

/// Files kept in chunks are compared by their bytes, whichever way their
/// lengths are known.
#[test]
fn a_large_file_with_the_same_bytes_under_another_root_keeps_its_time() {
    let large = |seed: usize, length: usize| -> Vec<u8> {
        (0..length)
            .map(|at| ((at * at + seed * 31 + at / 251) % 253) as u8)
            .collect()
    };
    let bytes = large(1, 200_000);
    let edited = Node {
        edited: true,
        ..Node::file(&bytes, 1_500)
    };
    let mut other = bytes.clone();
    other[150_000] ^= 1;
    let cases = [
        ("same", Node::file(&bytes, 1_000), edited.clone(), true),
        ("back", edited, Node::file(&bytes, 1_600), true),
        (
            "other",
            Node::file(&bytes, 1_000),
            Node::file(&other, 1_500),
            false,
        ),
        (
            "longer",
            Node::file(&bytes, 1_000),
            Node::file(&large(1, 210_000), 1_500),
            false,
        ),
        (
            "grown",
            Node::file(b"small\n", 1_000),
            Node::file(&bytes, 1_500),
            false,
        ),
        (
            "cut",
            Node::file(&bytes, 1_000),
            Node::file(b"small\n", 1_500),
            false,
        ),
        (
            "emptied",
            Node::file(&bytes, 1_000),
            Node::file(b"", 1_500),
            false,
        ),
        (
            "small",
            Node::file(b"small\n", 1_000),
            Node::file(b"other\n", 1_500),
            false,
        ),
    ];
    // In place, and by another inode at the same name.
    for in_place in [true, false] {
        for lengths in [true, false] {
            let store = Store::default();
            store.lengths.set(lengths);
            let mut next = ROOT;
            let (mut base, mut after) = (Model::new(), Model::new());
            for (name, old, new, _) in &cases {
                let serial = take(&mut next);
                base.add(name, serial, old.clone());
                let serial = if in_place { serial } else { take(&mut next) };
                after.add(name, serial, new.clone());
            }
            let [before, after] = [&base, &after].map(|model| model.build(&store));
            let published = listing(&store, publish(&store, before, after));
            for (name, old, _, same) in &cases {
                let expected = if *same { old.mtime } else { NOW };
                assert_eq!(
                    time(&store, &published, name),
                    expected,
                    "{name}, in place: {in_place}, lengths known: {lengths}"
                );
            }
        }
    }
}
