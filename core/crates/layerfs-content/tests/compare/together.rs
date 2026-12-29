//! A plan checks its recorded names together, and a planned page reads its
//! next windows of names together (layerfs-project#448). Checked one at a
//! time, every name of a change went down the inode table and a listing from
//! their roots: a first difference of 300 files asked for the same few dozen
//! pages thousands of times. Reading together changes no answer: a recorded
//! name still counts only where a tree binds it and a page lists the same
//! pairs. A page that cannot be read refuses the walk, though the walk may
//! have ended before it.
use crate::support;

use layerfs_content::compare::{below, BindingHints, ChangeWalk, Memo, Pair, Plan};
use layerfs_content::filesystem::name::path::PathName;
use layerfs_content::filesystem::tree::entries::TreeTable;
use layerfs_content::filesystem::FilesystemResources;
use layerfs_content::object::inode_leaf::InodeKind;
use layerfs_content::{AuthenticatedObjects, ContentError, ContentResult, ObjectId};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use support::filesystem::{synthetic, TreeStore};
use support::topology::{update_resident, Rowset, Shape, ROOT};

/// The most names a plan checks together, so the most pages of one demand.
const CHECKED: usize = 1_024;

/// Both trees' objects, counting demands and the most ids one asks for.
struct Counting {
    store: TreeStore,
    demands: Cell<usize>,
    largest: Cell<usize>,
    lost: RefCell<HashSet<ObjectId>>,
}
impl AuthenticatedObjects for Counting {
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        self.demands.set(self.demands.get() + 1);
        self.largest.set(self.largest.get().max(ids.len()));
        if ids.iter().any(|id| self.lost.borrow().contains(id)) {
            return Err(ContentError::MissingObject);
        }
        self.store.read_canonical_batch(ids)
    }
}
impl Counting {
    /// The demands and the largest of them since the last call.
    fn counted(&self) -> (usize, usize) {
        (self.demands.replace(0), self.largest.replace(0))
    }
}

#[test]
fn grouped_tree_lookups_keep_slots_for_missing_and_non_directory_parents() {
    let mut shape = Shape::new();
    let folder = shape.dir(ROOT, "folder");
    let file = shape.file(folder, "key");
    let other = shape.file(ROOT, "key");
    let tree = shape.build();
    let reader = Counting {
        store: tree.store,
        demands: Cell::new(0),
        largest: Cell::new(0),
        lost: RefCell::default(),
    };
    let table = TreeTable::open(&reader, tree.root).unwrap();
    reader.counted();
    let name = |parent| (parent, PathName::new("key").unwrap());
    let mixed = [file, folder, ROOT, 999, folder, other].map(name);
    let expected = [None, Some(file), Some(other), None, Some(file), None];
    assert_eq!(table.lookups(&reader, &mixed).unwrap(), expected);
    assert_eq!(reader.counted(), (2, 2));
    let absent = [file, 999, other].map(name);
    assert_eq!(table.lookups(&reader, &absent).unwrap(), [None; 3]);
    assert_eq!(reader.counted(), (1, 1));
}

#[derive(Clone, Default)]
struct Hints(HashMap<u64, Vec<(u64, PathName)>>);
impl Hints {
    fn record(&mut self, serial: u64, parent: u64, name: &str) {
        let names = self.0.entry(serial).or_default();
        names.push((parent, PathName::new(name).unwrap()));
    }
}
impl BindingHints for Hints {
    fn bindings_of(&self, child: u64) -> ContentResult<Vec<(u64, PathName)>> {
        Ok(self.0.get(&child).cloned().unwrap_or_default())
    }
}

/// Two random trees: the left one, and the right one after edits, new names,
/// removals, moves of files and folders, and names given to another inode.
fn random(random: &mut impl FnMut(usize) -> usize) -> Changed {
    let mut shape = Shape::new();
    let mut hints = Hints::default();
    let (mut folders, mut names) = (vec![ROOT], Vec::new());
    let mut next = ROOT;
    for at in 0..120 {
        let (parent, name) = (folders[random(folders.len())], format!("n{at:03}"));
        let folder = random(3) == 0;
        let serial = match folder {
            true => shape.dir(parent, &name),
            false => shape.file(parent, &name),
        };
        if folder {
            folders.push(serial);
        }
        next = next.max(serial);
        hints.record(serial, parent, &name);
        names.push((parent, name, serial, folder));
    }
    let old = shape.build();
    // Folders with something in them stay where they are or move whole.
    let used: HashSet<u64> = names.iter().map(|(parent, ..)| *parent).collect();
    let mut rows = Rowset::new();
    for (parent, name, serial, folder) in &names {
        let (empty, to) = (!used.contains(serial), format!("{name}x"));
        match random(9) {
            0 | 1 if !folder => {
                let mut value = old.stored(*serial);
                value.content_root = synthetic(&format!("changed {serial}"));
                rows = rows.value(*serial, value);
            }
            2 if empty => rows = rows.unbind(*parent, name),
            3 => {
                rows = rows.unbind(*parent, name).bind(*parent, &to, *serial);
                hints.record(*serial, *parent, &to);
            }
            4 if empty => {
                // The name goes to a new inode of the other kind.
                next += 1;
                rows = match folder {
                    true => (rows.fresh(next, InodeKind::RegularFile)).bind(*parent, name, next),
                    false => rows.mkdir(*parent, name, next),
                };
                hints.record(next, *parent, name);
            }
            5 if *folder => {
                next += 1;
                let file = rows.fresh(next, InodeKind::RegularFile);
                rows = file.bind(*serial, "new", next);
                hints.record(next, *serial, "new");
            }
            _ => {}
        }
    }
    let (answer, emitted) = update_resident(&old, &rows, FilesystemResources::default());
    let mut store = old.store;
    store.absorb(&emitted);
    let reader = Counting {
        store,
        demands: Cell::new(0),
        largest: Cell::new(0),
        lost: RefCell::default(),
    };
    let left = TreeTable::open(&reader, old.root).unwrap();
    let right = TreeTable::open(&reader, answer.unwrap().root).unwrap();
    let files = Vec::new();
    Changed {
        reader,
        left,
        right,
        hints,
        files,
    }
}

/// Two trees of `/pNNN/sNNN/fNNNN`, every file changed on the right, and
/// where each name was recorded.
struct Changed {
    reader: Counting,
    left: TreeTable,
    right: TreeTable,
    hints: Hints,
    /// Each file with its folder.
    files: Vec<(u64, u64)>,
}

fn changed(parents: usize, folders: usize, files: usize) -> Changed {
    let mut shape = Shape::new();
    let mut hints = Hints::default();
    let mut all = Vec::new();
    for p in 0..parents {
        let name = format!("p{p:03}");
        let parent = shape.dir(ROOT, &name);
        hints.record(parent, ROOT, &name);
        for s in 0..folders {
            let name = format!("s{s:03}");
            let folder = shape.dir(parent, &name);
            hints.record(folder, parent, &name);
            for f in 0..files {
                let name = format!("f{f:04}");
                let file = shape.file(folder, &name);
                hints.record(file, folder, &name);
                all.push((file, folder));
            }
        }
    }
    let old = shape.build();
    let mut rows = Rowset::new();
    let before = old.stored(all[0].0);
    for (file, _) in &all {
        let mut value = before;
        value.content_root = synthetic(&format!("changed {file}"));
        rows = rows.value(*file, value);
    }
    let (answer, emitted) = update_resident(&old, &rows, FilesystemResources::default());
    let mut store = old.store;
    store.absorb(&emitted);
    let reader = Counting {
        store,
        demands: Cell::new(0),
        largest: Cell::new(0),
        lost: RefCell::default(),
    };
    let left = TreeTable::open(&reader, old.root).unwrap();
    let right = TreeTable::open(&reader, answer.unwrap().root).unwrap();
    reader.counted();
    Changed {
        reader,
        left,
        right,
        hints,
        files: all,
    }
}

/// The differing pairs of `walk` as a caller pages them: at most `count`,
/// after `resume`, in `scope`.
fn listed(
    mut walk: ChangeWalk<'_>,
    resume: Option<&str>,
    scope: Option<&str>,
    count: usize,
) -> ContentResult<Vec<Pair>> {
    let mut pairs = Vec::new();
    while pairs.len() < count {
        let Some(pair) = walk.next_pair()? else {
            break;
        };
        let path = pair.0.as_str();
        if scope.is_some_and(|scope| below(scope, path).is_none()) {
            if scope.is_some_and(|scope| below(path, scope).is_some()) {
                walk.enter(&pair)?;
            }
            continue;
        }
        if let Some(resume) = resume.filter(|r| path.split('/').cmp(r.split('/')).is_le()) {
            if let Some(rest) = below(path, resume) {
                let name = rest.split('/').next().filter(|name| !name.is_empty());
                let name = name.map(|name| PathName::new(name).unwrap());
                walk.enter_from(&pair, name.as_ref())?;
            }
            continue;
        }
        walk.enter(&pair)?;
        if pair.1 != pair.2 {
            pairs.push(pair);
        }
    }
    Ok(pairs)
}

impl Changed {
    fn plan(&self, hints: &Hints) -> Option<Plan> {
        Plan::together(&Memo::new(&self.reader), hints, &self.left, &self.right).unwrap()
    }

    /// Every differing pair, by the walk of both whole trees.
    fn all(&self) -> Vec<Pair> {
        let memo = Memo::new(&self.reader);
        let walk = ChangeWalk::full(&memo, &self.left, &self.right, None).unwrap();
        listed(walk, None, None, usize::MAX).unwrap()
    }

    fn page(
        &self,
        plan: &Plan,
        resume: Option<&str>,
        scope: Option<&str>,
        count: usize,
        ahead: bool,
    ) -> ContentResult<Vec<Pair>> {
        let memo = Memo::new(&self.reader);
        let from = resume
            .and_then(|path| path.split('/').nth(1))
            .map(|name| PathName::new(name).unwrap());
        let (left, right) = (&self.left, &self.right);
        let mut walk = ChangeWalk::planned_page(&memo, left, right, plan, from.as_ref(), count)?;
        if ahead {
            walk = walk.reading_ahead(resume, scope);
        }
        listed(walk, resume, scope, count)
    }
}

#[test]
fn recorded_names_are_checked_together_within_the_bound() {
    // Many small folders, then one wide one.
    for (parents, folders, files, demands) in [(40, 50, 2, 90), (1, 1, 4_000, 90)] {
        let trees = changed(parents, folders, files);
        let plan = trees.plan(&trees.hints).expect("every name is recorded");
        let (asked, largest) = trees.reader.counted();
        println!("TOGETHER plan {parents}x{folders}x{files}: demands={asked} largest={largest}");
        assert!(asked <= demands, "{asked} demands for 4,000 names");
        assert!(largest <= CHECKED, "one demand asked for {largest} pages");
        let all = trees.all();
        assert_eq!(all.len(), 4_000);
        assert_eq!(
            trees.page(&plan, None, None, usize::MAX, true).unwrap(),
            all
        );
    }
}

#[test]
fn a_stale_name_marks_nothing_and_a_missing_one_gives_no_plan() {
    let trees = changed(4, 5, 10);
    let mut hints = trees.hints.clone();
    let gone = 1_000_000;
    hints.record(gone, ROOT, "p000");
    for pair in trees.files.windows(2) {
        let ((file, folder), (other, elsewhere)) = (pair[0], pair[1]);
        // In a folder neither tree has, under a name no tree binds, under a
        // name bound to another inode, and below a file.
        hints.record(file, gone, "f0000");
        hints.record(file, folder, "never");
        hints.record(file, elsewhere, hints.0[&other][0].1.clone().as_str());
        hints.record(file, other, "f0000");
    }
    let plan = trees.plan(&hints).expect("every bound name is recorded");
    assert_eq!(
        trees.page(&plan, None, None, usize::MAX, true).unwrap(),
        trees.all()
    );
    // One file, then one folder on the way to files, without its name.
    for lost in [trees.files[57].0, trees.files[57].1] {
        let mut hints = hints.clone();
        hints.0.get_mut(&lost).unwrap().remove(0);
        assert!(trees.plan(&hints).is_none(), "{lost} is not all recorded");
    }
}

#[test]
fn a_page_read_ahead_lists_the_same_pairs_in_fewer_demands() {
    let trees = changed(6, 30, 2);
    let plan = trees.plan(&trees.hints).unwrap();
    let all = trees.all();
    let paths: Vec<&str> = all.iter().map(|pair| pair.0.as_str()).collect();
    // Around the window of 64 names, inside folders and at their ends.
    let resumes = [0, 1, 62, 63, 64, 65, 200, 358, 359].map(|at| Some(paths[at]));
    let resumes = [
        None,
        Some("/p002"),
        Some("/p002/s010"),
        Some("/p002/s010/f0000x"),
    ]
    .into_iter()
    .chain(resumes);
    for resume in resumes {
        for scope in [
            None,
            Some("/"),
            Some("/p002"),
            Some("/p002/s010"),
            Some("/p005/s029/f0001"),
        ] {
            for count in [1, 7, 63, 64, 65, 100, 1_000] {
                let expected: Vec<Pair> = (all.iter())
                    .filter(|pair| {
                        let path = pair.0.as_str();
                        resume.is_none_or(|r| path.split('/').cmp(r.split('/')).is_gt())
                            && scope.is_none_or(|scope| below(scope, path).is_some())
                    })
                    .take(count)
                    .cloned()
                    .collect();
                let page = trees.page(&plan, resume, scope, count, true).unwrap();
                assert_eq!(page, expected, "{resume:?} {scope:?} {count}");
            }
        }
    }
    trees.reader.counted();
    trees.page(&plan, None, None, 100, false).unwrap();
    let (alone, _) = trees.reader.counted();
    trees.page(&plan, None, None, 100, true).unwrap();
    let (together, _) = trees.reader.counted();
    println!("TOGETHER page of 100: demands={together}, without reading ahead {alone}");
    assert!(together * 3 <= alone, "{together} demands, {alone} without");
}

#[test]
fn resumed_read_ahead_respects_scope_when_returning_to_an_ancestor() {
    let trees = changed(2, 3, 6);
    let plan = trees.plan(&trees.hints).unwrap();
    let resume = Some("/p000/s001/f0004");
    let scope = Some("/p000/s001");

    // The current folder has two names from the resume point. A window of
    // three continues through the parent into the next folder if in scope.
    let sibling = trees.files[12].1;
    let value = trees.left.value(&trees.reader, sibling).unwrap().unwrap();
    trees.reader.lost.borrow_mut().insert(value.content_root);
    let page = trees.page(&plan, resume, scope, 1, true).unwrap();
    assert_eq!(page.len(), 1);
    assert_eq!(page[0].0, "/p000/s001/f0005");
    assert!(matches!(
        trees.page(&plan, resume, None, 1, true),
        Err(ContentError::MissingObject)
    ));
}

/// Reading ahead asks for names and inodes one side may not have; on trees
/// with nothing lost that is never a failure, and never another answer.
#[test]
fn reading_ahead_of_any_healthy_change_answers_as_a_full_walk() {
    let mut state = 0x4480_0460_u64;
    let mut below = |limit: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state % limit as u64) as usize
    };
    let mut pairs = 0;
    for _ in 0..200 {
        let trees = random(&mut below);
        let plan = trees.plan(&trees.hints).expect("every name is recorded");
        let all = trees.all();
        pairs += all.len();
        for count in [1, 5, 64, 1_000] {
            let (mut listed, mut after): (Vec<Pair>, Option<String>) = (Vec::new(), None);
            loop {
                let page = trees.page(&plan, after.as_deref(), None, count, true);
                let page = page.unwrap();
                let more = page.len() == count;
                after = page.last().map(|pair| pair.0.clone());
                listed.extend(page);
                if !more {
                    break;
                }
            }
            assert_eq!(listed, all, "pages of {count}");
        }
    }
    println!("TOGETHER healthy pairs={pairs}");
    assert!(pairs > 5_000);
}

#[test]
fn a_lost_page_refuses_the_walk_that_reads_ahead_to_it() {
    // A folder's names of its own, so that each listing is an object of its own.
    let mut shape = Shape::new();
    let mut hints = Hints::default();
    let mut files = Vec::new();
    for s in 0..100 {
        let name = format!("s{s:03}");
        let folder = shape.dir(ROOT, &name);
        hints.record(folder, ROOT, &name);
        let name = format!("f-{s:03}");
        let file = shape.file(folder, &name);
        hints.record(file, folder, &name);
        files.push((file, folder));
    }
    let old = shape.build();
    let mut rows = Rowset::new();
    for (file, _) in &files {
        let mut value = old.stored(*file);
        value.content_root = synthetic("changed");
        rows = rows.value(*file, value);
    }
    let (answer, emitted) = update_resident(&old, &rows, FilesystemResources::default());
    let folder = old.stored(files[40].1);
    assert_eq!(folder.kind, InodeKind::Directory);
    let mut store = old.store;
    store.absorb(&emitted);
    let reader = Counting {
        store,
        demands: Cell::new(0),
        largest: Cell::new(0),
        lost: RefCell::default(),
    };
    let left = TreeTable::open(&reader, old.root).unwrap();
    let right = TreeTable::open(&reader, answer.unwrap().root).unwrap();
    let trees = Changed {
        reader,
        left,
        right,
        hints,
        files,
    };
    let plan = trees.plan(&trees.hints).unwrap();
    trees.reader.lost.borrow_mut().insert(folder.content_root);
    // The 41st file is in the folder whose listing is lost. A page of n rows
    // reads n + 2 names ahead, so one of 38 is the last not to come near.
    assert_eq!(trees.page(&plan, None, None, 38, true).unwrap().len(), 38);
    for count in [39, 40, 41, 100] {
        let refused = trees.page(&plan, None, None, count, true);
        assert!(
            matches!(refused, Err(ContentError::MissingObject)),
            "{count}"
        );
    }
    let after = trees.page(&plan, Some("/s040"), Some("/s041"), 100, true);
    assert_eq!(after.unwrap().len(), 1);
    // Merge stops at the first missing hint. A later lost listing may only
    // refuse the merge plan when all the earlier files had their hints.
    let merge = |hints| Plan::make(&Memo::new(&trees.reader), hints, &trees.left, &trees.right);
    let mut missing = trees.hints.clone();
    missing.0.remove(&trees.files[39].0).unwrap();
    assert!(matches!(merge(&missing), Ok(None)));
    assert!(matches!(
        merge(&trees.hints),
        Err(ContentError::MissingObject)
    ));

    // Diff checks a level together, including the lost listing even
    // when the previous file had no hint.
    let memo = Memo::new(&trees.reader);
    let made = Plan::together(&memo, &missing, &trees.left, &trees.right);
    assert!(matches!(made, Err(ContentError::MissingObject)));
    let memo = Memo::new(&trees.reader);
    let made = Plan::together(&memo, &trees.hints, &trees.left, &trees.right);
    assert!(matches!(made, Err(ContentError::MissingObject)));
}
