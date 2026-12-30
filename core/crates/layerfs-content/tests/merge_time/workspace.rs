//! The merge time stamp of a Workspace Commit (#1409) over generated
//! merges. The expected times are rebuilt path by path from full listings
//! of the three trees, without the differences the stamp walks.

use std::cell::Cell;
use std::collections::{BTreeMap, HashMap};

use layerfs_content::compare::bytes::same_content;
use layerfs_content::compare::BindingHints;
use layerfs_content::filesystem::tree::entries::{list_directory, TreeTable};
use layerfs_content::filesystem::FilesystemRootId;
use layerfs_content::inode_leaf::{InodeKind, InodeValue};
use layerfs_content::merge::{stamp_workspace_merge, Rules, WorkspaceMergeTime};
use layerfs_content::{ContentResult, PathName};
use layerfs_telemetry::timer::Timing;

use crate::model::{
    base_model, merged, mutate, take, Model, Node, Records, Rng, Sink, Store, NOW, ROOT,
};
use crate::oracle::{compare, time_of};

const CASES: u64 = 1_000;

/// How often each rule decided a file.
#[derive(Clone, Copy, Debug, Default)]
struct Seen {
    fresh: u64,
    kept: u64,
    saved_over: u64,
    /// A time the Workspace gave that the merge moved back.
    held_time: u64,
    held_by_head: u64,
    derived: u64,
    derived_future: u64,
    /// A file with a derived name and another one is a source.
    partly_derived: u64,
}

/// Every path of a tree and the entry bound there.
type Listing = BTreeMap<String, (u64, InodeValue)>;

fn listing(store: &Store, root: FilesystemRootId) -> Listing {
    let tree = TreeTable::open(store, root).expect("tree");
    let mut found = Listing::new();
    let mut folders = vec![(String::new(), tree.root_serial())];
    while let Some((path, serial)) = folders.pop() {
        let value = tree.value(store, serial).expect("value").expect("bound");
        if value.kind == InodeKind::Directory {
            list_directory(store, value.content_root, |name, child| {
                folders.push((format!("{path}/{}", name.as_str()), child));
                Ok(true)
            })
            .expect("listing");
        }
        found.insert(path, (serial, value));
    }
    found
}

/// The bindings of a tree as a catalogue records them, with a stale one for
/// every file; counts the lookups.
#[derive(Default)]
struct Recorded {
    bindings: HashMap<u64, Vec<(u64, PathName)>>,
    lookups: Cell<usize>,
}

impl Recorded {
    /// These bindings without those of `lost`.
    fn without(mut self, lost: &[u64]) -> Self {
        self.bindings.retain(|serial, _| !lost.contains(serial));
        self
    }

    fn of(tree: &Listing) -> Self {
        let mut bindings: HashMap<u64, Vec<_>> = HashMap::new();
        for (path, (serial, _)) in tree {
            if let Some((parent, name)) = path.rsplit_once('/') {
                let name = PathName::new(name).expect("name");
                let bound = bindings.entry(*serial).or_default();
                bound.push((tree[parent].0, PathName::new("gone").expect("name")));
                bound.push((tree[parent].0, name));
            }
        }
        Self {
            bindings,
            lookups: Cell::new(0),
        }
    }
}

impl BindingHints for Recorded {
    fn bindings_of(&self, child: u64) -> ContentResult<Vec<(u64, PathName)>> {
        panic!("serial {child} asked for on its own")
    }

    fn bindings_of_many(
        &self,
        children: &[u64],
    ) -> ContentResult<HashMap<u64, Vec<(u64, PathName)>>> {
        self.lookups.set(self.lookups.get() + 1);
        let known = |child: &u64| Some((*child, self.bindings.get(child)?.clone()));
        Ok(children.iter().filter_map(known).collect())
    }
}

/// A lost rule unit can leave the incoming root as the whole result. Even
/// matching untouched files should cost no listing, and a source alias wins.
#[test]
fn incoming_branch_times_name_only_stamp_candidates() {
    use crate::model::{stamped as full, stamped_with_hints};

    let rules = Rules::of(&["*.gen".to_owned()]);
    for size in [64, 16_384] {
        let store = Store::default();
        let mut model = Model::new();
        model.add(".lww", 2, Node::file(b"base\n", 1));
        model.add("out.gen", 3, Node::file(b"old", 1));
        model.add("mix.gen", 4, Node::file(b"old", 1));
        model.add("src", 5, Node::directory());
        model.add_link("src/alias", 4);
        for i in 0..size {
            model.add(&format!("f{i}.gen"), i + 6, Node::file(b"same", 1));
        }
        let base = model.build(&store);
        model.nodes.insert(2, Node::file(b"*.gen\n", 2));
        let ours = model.build(&store);
        model.nodes.insert(2, Node::file(b"incoming\n", 3));
        model.nodes.insert(3, Node::file(b"new", 3));
        model.nodes.insert(4, Node::file(b"new", 3));
        let theirs = model.build(&store);
        let roots = [base, ours, theirs, theirs];
        let hints = Recorded::of(&listing(&store, theirs));
        store.forget_reads();
        let actual = stamped_with_hints(&store, roots, Some(&rules), Some(&hints));
        let reads = store.reads();
        eprintln!(
            "untouched={size} stamp reads={reads}, demands={}",
            store.demands()
        );
        assert!(reads < 128, "{reads} reads for three changed files");
        assert_eq!(actual, full(&store, roots, Some(&rules)));
        let tree = listing(&store, actual.0);
        assert_eq!(time_of(&store, &tree["/out.gen"].1).unwrap(), (3, 7));
        assert_eq!(time_of(&store, &tree["/mix.gen"].1).unwrap(), NOW);
        let missing = hints.without(&[5]);
        assert_eq!(
            actual,
            stamped_with_hints(&store, roots, Some(&rules), Some(&missing))
        );
    }
}

/// A local edit survives the merge. Only unchanged output can trigger the
/// second pass here. The full and checked-name routes must agree.
#[test]
fn retained_source_needs_one_proven_unchanged_output() {
    use crate::model::{stamped as full, stamped_with_hints};

    let rules = Rules::of(&["*.gen".to_owned()]);
    for size in [0, 64, 16_384] {
        let store = Store::default();
        let mut model = Model::new();
        model.add(".lww", 2, Node::file(b"# no rules\n", 1));
        model.add("local.src", 3, Node::file(b"old", 1));
        model.add("one.txt", 4, Node::file(b"old", 1));
        model.add("alias.gen", 5, Node::file(b"same", 1));
        model.add_link("source", 5);
        for i in 0..size {
            model.add(&format!("f{i}.gen"), i + 6, Node::file(b"same", 1));
        }
        let base = model.build(&store);
        let mut local = model.clone();
        local.nodes.insert(2, Node::file(b"*.gen\n", 2));
        local.nodes.insert(3, Node::file(b"local", 2));
        let ours = local.build(&store);
        model.nodes.insert(2, Node::file(b"incoming\n", 3));
        model.nodes.insert(4, Node::file(b"new", 3));
        let theirs = model.build(&store);
        model.nodes.insert(3, local.nodes[&3].clone());
        let result = model.build(&store);
        let roots = [base, ours, theirs, result];
        let hints = Recorded::of(&listing(&store, result));
        store.forget_reads();
        let actual = stamped_with_hints(&store, roots, Some(&rules), Some(&hints));
        let reads = store.reads();
        eprintln!("retained source, untouched={size}, stamp reads={reads}");
        assert!(reads < 256, "{reads} reads for a retained source");
        assert_eq!(actual, full(&store, roots, Some(&rules)));
        // The walk already saw /.lww before the first output. Its missing
        // history must not force a second walk to name that source.
        let missing = hints.without(&[2]);
        store.forget_reads();
        assert_eq!(
            actual,
            stamped_with_hints(&store, roots, Some(&rules), Some(&missing))
        );
        assert!(store.reads() < 256, "looked up a proven source again");
        let tree = listing(&store, actual.0);
        let expected = if size == 0 { (2, 7) } else { NOW };
        assert_eq!(time_of(&store, &tree["/local.src"].1).unwrap(), expected);
    }
}

/// The time every file the stamp must set gets.
fn expected(
    store: &Store,
    [base, shown, result]: [&Listing; 3],
    head: Option<&Listing>,
    rules: Option<&Rules>,
    seen: &mut Seen,
) -> HashMap<u64, (i64, u32)> {
    let same = |left: &InodeValue, right: &InodeValue| {
        Timing::disabled("test.bytes", |timing| {
            same_content(store, left, right, u64::MAX, timing.child("bytes"))
        })
        .0
        .expect("bytes")
    };
    let by_serial = |tree: &Listing| -> HashMap<u64, InodeValue> {
        tree.values()
            .map(|(serial, value)| (*serial, *value))
            .collect()
    };
    let (before, held) = (by_serial(shown), head.map(by_serial));
    let bound = by_serial(base);
    let mut names: BTreeMap<u64, Vec<&String>> = BTreeMap::new();
    for (path, (serial, value)) in result {
        if value.kind != InodeKind::Directory {
            names.entry(*serial).or_default().push(path);
        }
    }
    let mut times = HashMap::new();
    for (serial, paths) in names {
        let value = &result[paths[0]].1;
        // What another inode held at each of its names.
        let replaced: Vec<bool> = paths
            .iter()
            .filter_map(|path| shown.get(*path))
            .filter(|(old, _)| *old != serial)
            .map(|(_, old)| same(old, value))
            .collect();
        let by_head = held
            .as_ref()
            .and_then(|held| held.get(&serial))
            .is_some_and(|head| same(head, value));
        let own = time_of(store, value).expect("time");
        // The latest time the Workspace itself gave these bytes, at this
        // inode or at one of its names.
        let floor = paths
            .iter()
            .filter_map(|path| shown.get(*path))
            .chain(before.get(&serial).map(|old| (serial, *old)).as_ref())
            .filter(|(_, old)| same(old, value))
            .map(|(was, old)| (*was, time_of(store, old).expect("time")))
            .filter(|(was, time)| {
                let bound = bound.get(was).map(|old| time_of(store, old));
                bound.map(|bound| bound.expect("time")) != Some(*time)
            })
            .map(|(_, time)| time)
            .max();
        let saved_over = paths.len() == 1 && replaced == [true];
        let own_changed = !before.get(&serial).is_some_and(|old| same(old, value));
        if saved_over || !(own_changed || replaced.contains(&false)) {
            seen.saved_over += u64::from(saved_over);
            seen.kept += 1;
            if !by_head && floor > Some(own) {
                seen.held_time += 1;
                times.insert(serial, floor.expect("floor"));
            }
            continue;
        }
        if by_head {
            seen.held_by_head += 1;
            continue;
        }
        let matched = rules.map_or(0, |rules| {
            let governs = |path: &&&String| rules.matching(path).is_some();
            paths.iter().filter(governs).count()
        });
        seen.partly_derived += u64::from(matched > 0 && matched < paths.len());
        if matched == paths.len() {
            seen.derived += 1;
            if own >= NOW {
                seen.derived_future += 1;
                times.insert(serial, (NOW.0 - 1, 0));
            }
            continue;
        }
        seen.fresh += 1;
        let time = if own >= NOW { (own.0 + 1, 0) } else { NOW };
        times.insert(serial, time);
    }
    times
}

fn stamped(
    store: &Store,
    [base, shown, merged]: [FilesystemRootId; 3],
    head: Option<FilesystemRootId>,
    hints: Option<&Recorded>,
    lane: bool,
) -> FilesystemRootId {
    let mut records = Records::default();
    Timing::disabled("test.stamp", |timing| {
        stamp_workspace_merge(
            store,
            &mut Sink(store),
            &WorkspaceMergeTime {
                base,
                shown,
                merged,
                time: NOW,
                head,
                rules: None,
                hints: hints.map(|hints| hints as _),
                lane: lane.then_some(usize::MAX),
            },
            (!lane).then_some(&mut records as _),
            timing,
        )
    })
    .0
    .expect("stamped")
}

/// Small random merges, both orientations, as a Workspace takes them and as
/// a `file` call does; the working state spilled and in memory. A second
/// Workspace on the same head then finds nothing to stamp.
#[test]
fn generated_merges_stamp_each_file_whose_content_is_new() {
    let mut seen = Seen::default();
    let (mut compared, mut refused) = (0, 0);
    for seed in 0..CASES {
        let store = Store::default();
        store.lengths.set(seed % 4 < 2);
        let (mut rng, mut next) = (Rng(seed), ROOT);
        let mut base = base_model(&mut rng, &mut next);
        // Half the cases have rules.
        let rules = rng.chance(50).then(|| {
            let node = Node::file(b"node_modules\n*.o\n", 1_000);
            base.add(".lww", take(&mut next), node);
            Rules::of(&["node_modules".to_owned(), "*.o".to_owned()])
        });
        let (mut ours, mut theirs) = (base.clone(), base.clone());
        for _ in 0..(2 + rng.below(12)) {
            let side = if rng.chance(50) {
                &mut ours
            } else {
                &mut theirs
            };
            mutate(side, &mut rng, &mut next);
        }
        let ruled = |model: &Model| {
            model
                .paths
                .get(".lww")
                .and_then(|serial| model.nodes.get(serial))
                == base
                    .paths
                    .get(".lww")
                    .and_then(|serial| base.nodes.get(serial))
        };
        if rules.is_some() && !(ruled(&ours) && ruled(&theirs)) {
            continue;
        }
        let [base, ours, theirs] = [&base, &ours, &theirs].map(|model| model.build(&store));
        for (left, right) in [(ours, theirs), (theirs, ours)] {
            let Ok(result) = merged(&store, base, left, right, &mut next) else {
                refused += 1;
                continue;
            };
            let [bound, shown, after, other] =
                [base, left, result, right].map(|root| listing(&store, root));
            let recorded = Recorded::of(&after);
            for head in [None, Some(right)] {
                let case = format!("seed {seed}, head {}", head.is_some());
                let times = expected(
                    &store,
                    [&bound, &shown, &after],
                    head.map(|_| &other),
                    rules.as_ref(),
                    &mut seen,
                );
                let root = stamped(&store, [base, left, result], head, Some(&recorded), false);
                compare(&store, result, root, &times, &case);
                // In the lane, and with no recorded name to go by.
                let lost: Vec<u64> = after.values().map(|(serial, _)| *serial).collect();
                let lost: Vec<u64> = lost.into_iter().filter(|_| rng.chance(20)).collect();
                let partly = Recorded::of(&after).without(&lost);
                for (hints, lane) in [
                    (Some(&recorded), true),
                    (Some(&partly), false),
                    (None, false),
                ] {
                    let again = stamped(&store, [base, left, result], head, hints, lane);
                    assert_eq!(root, again, "{case}, lane {lane}");
                }
                // Whoever shows this content already has nothing to stamp.
                let again = stamped(&store, [right, result, root], None, Some(&recorded), false);
                assert_eq!(root, again, "{case}, taken again");
                compared += 1;
            }
        }
    }
    eprintln!("WORKSPACE compared={compared} refused={refused} {seen:?}");
    assert!(compared > CASES, "{compared} compared, {refused} refused");
    assert!(
        [
            seen.fresh,
            seen.kept,
            seen.saved_over,
            seen.held_time,
            seen.held_by_head,
            seen.derived,
            seen.derived_future,
            seen.partly_derived
        ]
        .iter()
        .all(|count| *count > 0),
        "a rule was never reached: {seen:?}"
    );
}

/// More changed files than one window decides, every third one derived: the
/// times are the same whichever window a file falls in.
#[test]
fn a_merge_past_one_window_stamps_every_changed_file() {
    let store = Store::default();
    let mut next = ROOT;
    let mut base = Model::new();
    base.add(
        ".lww",
        take(&mut next),
        Node::file(b"node_modules\n*.o\n", 1_000),
    );
    base.add("src", take(&mut next), Node::directory());
    let files: Vec<(u64, bool)> = (0..1_700)
        .map(|index| {
            let (serial, derived) = (take(&mut next), index % 3 == 0);
            let name = if derived { "o" } else { "rs" };
            let node = Node::file(format!("base {index}\n").as_bytes(), 1_000);
            base.add(&format!("src/f{index}.{name}"), serial, node);
            (serial, derived)
        })
        .collect();
    let (mut ours, mut theirs) = (base.clone(), base.clone());
    ours.add("own", take(&mut next), Node::file(b"own\n", 1_500));
    for (index, (serial, _)) in files.iter().enumerate() {
        let node = Node::file(format!("theirs {index}\n").as_bytes(), 1_600);
        theirs.nodes.insert(*serial, node);
    }
    let [base, ours, theirs] = [&base, &ours, &theirs].map(|model| model.build(&store));
    let result = merged(&store, base, ours, theirs, &mut next).expect("merged");
    let times = files
        .iter()
        .filter(|(_, derived)| !derived)
        .map(|(serial, _)| (*serial, NOW))
        .collect();
    let recorded = Recorded::of(&listing(&store, result));
    for (hints, lane) in [
        (Some(&recorded), false),
        (Some(&recorded), true),
        (None, false),
    ] {
        let root = stamped(&store, [base, ours, result], None, hints, lane);
        compare(&store, result, root, &times, "past one window");
    }
    // Four windows and one folder level, asked for once, in each of the two.
    assert_eq!(recorded.lookups.get(), 2 * (4 + 1));
}

/// In the lane, a file whose name is not recorded is taken as a source and
/// leaves the others as they are; before it, the tree is listed for it.
#[test]
fn a_file_without_a_recorded_name_does_not_change_how_others_are_taken() {
    let store = Store::default();
    let mut next = ROOT;
    let mut base = Model::new();
    base.add("out", take(&mut next), Node::directory());
    let rules = Node::file(b"*.o\n", 1_000);
    base.add(".lww", take(&mut next), rules);
    let names = ["a.rs", "a.o", "lost.o", "out/b.o", "out/b.rs"];
    let files = names.map(|name| {
        let serial = take(&mut next);
        base.add(name, serial, Node::file(b"base\n", 1_500));
        serial
    });
    let ours = base.clone();
    let mut theirs = base.clone();
    for serial in files {
        theirs.nodes.insert(serial, Node::file(b"theirs\n", 1_600));
    }
    let [base, ours, theirs] = [&base, &ours, &theirs].map(|model| model.build(&store));
    let result = merged(&store, base, ours, theirs, &mut next).expect("merged");
    let tree = listing(&store, result);
    let [source, output, lost, below, beside] = files;
    let folder = tree["/out"].0;
    for (missing, lane, stamped_too) in [
        (vec![lost], true, vec![lost]),
        (vec![folder], true, vec![below]),
        (vec![lost, folder], true, vec![lost, below]),
        (vec![lost, folder], false, vec![]),
    ] {
        let recorded = Recorded::of(&tree).without(&missing);
        let root = stamped(&store, [base, ours, result], None, Some(&recorded), lane);
        let stamped = [vec![source, beside], stamped_too].concat();
        let times = stamped.into_iter().map(|serial| (serial, NOW)).collect();
        let case = format!("without {missing:?}, lane {lane}");
        compare(&store, result, root, &times, &case);
        let after = listing(&store, root);
        assert_eq!(after["/a.o"], tree["/a.o"], "{case}: {output} is derived");
    }
}
