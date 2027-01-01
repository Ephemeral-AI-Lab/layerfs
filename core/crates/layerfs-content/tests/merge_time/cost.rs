//! Whole-stamp reads of a merge where one side adds K files under
//! `node_modules` (matched by the rules) and the other edits a tracked file,
//! at K = 2,000 and 13,000 (one inode-table level more), with the K files on `ours` and on `theirs`.
//! Every read reaches the counting store: no decoded-page cache, so the
//! counts are cold-equivalent.

use layerfs_content::compare::{inode_differences, DifferenceWork};
use layerfs_content::filesystem::tree::entries::TreeTable;
use layerfs_content::filesystem::FilesystemRootId;
use layerfs_content::merge::Rules;

use crate::model::{stamped, take, Model, Node, Stamped, Store, ROOT};
use crate::oracle::check;

/// One side adds `count` files under `node_modules`; the other edits a
/// tracked file. Built directly, as the merge builds them. Returns base,
/// ours, theirs, result, and how many files pass 2 stamps.
fn wide(store: &Store, count: usize, big_on_ours: bool) -> ([FilesystemRootId; 4], u64) {
    let mut next = ROOT;
    let mut base = Model::new();
    base.add("README.md", take(&mut next), Node::file(b"readme\n", 1_000));
    base.add("src", take(&mut next), Node::directory());
    base.add("node_modules", take(&mut next), Node::directory());
    for index in 0..50 {
        let bytes = format!("source {index}\n");
        base.add(
            &format!("src/f{index}.rs"),
            take(&mut next),
            Node::file(bytes.as_bytes(), 1_000),
        );
    }
    let mut big = base.clone();
    for index in 0..count {
        let package = format!("node_modules/p{}", index / 100);
        if !big.paths.contains_key(&package) {
            big.add(&package, take(&mut next), Node::directory());
        }
        big.add(
            &format!("{package}/f{index}.js"),
            take(&mut next),
            Node::file(b"module.exports = 1;\n", 1_100),
        );
    }
    let mut small = base.clone();
    let source = base.paths["src/f0.rs"];
    small.nodes.insert(source, Node::file(b"edited\n", 1_200));
    let readme = base.paths["README.md"];
    let added = take(&mut next);
    if big_on_ours {
        // ours: the packages and an edit; theirs: the README.
        big.nodes.insert(source, small.nodes[&source].clone());
        small = base.clone();
        small.nodes.insert(readme, Node::file(b"readme 2\n", 1_300));
    } else {
        // ours: an edit and a new file; theirs: the packages and the README.
        small.add("src/new.rs", added, Node::file(b"new\n", 1_200));
        big.nodes.insert(readme, Node::file(b"readme 2\n", 1_300));
    }
    let (ours, theirs) = if big_on_ours {
        (&big, &small)
    } else {
        (&small, &big)
    };
    let mut result = big.clone();
    for (path, serial) in &small.paths {
        result.paths.entry(path.clone()).or_insert(*serial);
    }
    for (serial, node) in &small.nodes {
        if base.nodes.get(serial) != Some(node) {
            result.nodes.insert(*serial, node.clone());
        }
    }
    let stamped = if big_on_ours { count as u64 + 1 } else { 2 };
    (
        [&base, ours, theirs, &result].map(|model| model.build(store)),
        stamped,
    )
}

/// What one stamp read.
struct Cost {
    stamped: Stamped,
    /// Every object the stamp read.
    total: u64,
    /// Reads of `theirs`' inode table root: a lookup reads it once per file.
    theirs_root: u64,
    /// Reads of the result's inode table root.
    result_root: u64,
}

fn cost(store: &Store, roots: [FilesystemRootId; 4], rules: &Rules) -> Cost {
    let [_, _, theirs, result] = roots;
    let table = |root| TreeTable::open(store, root).expect("tree").table.root;
    let (theirs_table, result_table) = (table(theirs), table(result));
    store.forget_reads();
    let stamped = stamped(store, roots, Some(rules));
    Cost {
        stamped,
        total: store.reads(),
        theirs_root: store.reads_of(theirs_table),
        result_root: store.reads_of(result_table),
    }
}

/// Pages a full difference walk of two roots' inode tables reads.
fn pages(store: &Store, left: FilesystemRootId, right: FilesystemRootId) -> u64 {
    let (left, right) = (
        TreeTable::open(store, left).expect("tree"),
        TreeTable::open(store, right).expect("tree"),
    );
    let mut work = DifferenceWork::default();
    inode_differences(store, Some(&left), &right, &mut work, |_, _, _| Ok(())).expect("walk");
    work.pages_read
}

fn wide_case(count: usize, big_on_ours: bool) {
    let store = Store::default();
    let (roots, expected) = wide(&store, count, big_on_ours);
    let side = if big_on_ours { "ours" } else { "theirs" };
    let rules = Rules::of(&["node_modules".to_owned()]);
    // The same stamp as the oracle's, pass 2 stamping every file it must.
    let seen = check(&store, roots, Some(&rules), &format!("{count} on {side}"));
    assert_eq!(seen.stamped, expected);
    // The same stamp without pass 2, everything else read as before. Pass 2
    // runs only when the rules match a changed file and `ours` is not the
    // base. With the K files on `ours`, rules that match nothing skip it
    // (no file pass 1 stamps is derived either way). With them on `theirs`,
    // pass 1 stamps them unless the rules match them, so the control keeps
    // the rules and takes `ours` as the base. The difference also holds the
    // rewrite of the files pass 2 adds.
    let [base, ours, theirs, result] = roots;
    let with = cost(&store, roots, &rules);
    let without = if big_on_ours {
        cost(&store, roots, &Rules::of(&["no_such_folder".to_owned()]))
    } else {
        cost(&store, [ours, ours, theirs, result], &rules)
    };
    let pass_two = with
        .total
        .checked_sub(without.total)
        .expect("pass 2 adds reads");
    let walked =
        pages(&store, base, ours) + pages(&store, ours, result) + pages(&store, base, theirs);
    eprintln!(
        "WIDE files={count} big_on={side} stamped={expected} whole_stamp_reads={} without_pass_two={} pass_two_reads={pass_two} theirs_root={} result_root={} (without: {}) diff_pages={walked}",
        with.total, without.total, with.theirs_root, with.result_root, without.result_root,
    );
    assert_ne!(with.stamped, without.stamped);
    // `theirs`' table is opened once, not once per stamped file, and the
    // result's table once more than without pass 2.
    assert_eq!(with.theirs_root, 1);
    assert_eq!(without.theirs_root, 0);
    assert_eq!(with.result_root, without.result_root + 1);
    // Pass 2 reads no page outside the three differences, the bytes of the
    // one edited file (two roots) and the inode page rewritten for it aside.
    assert!(
        pass_two <= walked + 3,
        "pass 2 read {pass_two} objects, the differences hold {walked} pages"
    );
    if big_on_ours {
        // The whole stamp reads fewer objects than the files pass 2 stamps;
        // the lookups read at least two per file.
        assert!(
            with.total < expected,
            "the stamp read {} objects for {expected} stamped files",
            with.total
        );
    } else {
        // The probes seek past the K rows of `base`→`theirs` and
        // `ours`→`result` to the two files `ours` changed: a bound that does
        // not grow with K.
        assert!(pass_two <= 32, "pass 2 read {pass_two} objects");
    }
}

#[test]
fn stamp_reads_follow_the_differences_with_the_change_on_ours_2k() {
    wide_case(2_000, true);
}

#[test]
fn stamp_reads_follow_the_differences_with_the_change_on_ours_13k() {
    wide_case(13_000, true);
}

#[test]
fn stamp_reads_follow_the_differences_with_the_change_on_theirs_2k() {
    wide_case(2_000, false);
}

#[test]
fn stamp_reads_follow_the_differences_with_the_change_on_theirs_13k() {
    wide_case(13_000, false);
}
