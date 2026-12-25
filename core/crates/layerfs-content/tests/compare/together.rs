//! A plan checks its recorded names together, and a planned page reads its
//! next windows of names together (layerfs-project#448). Checked one at a
//! time, every name of a change went down the inode table and a listing from
//! their roots: a first difference of 300 files asked for the same few dozen
//! pages thousands of times. Reading together changes no answer: a recorded
//! name still counts only where a tree binds it, a page lists the same pairs,
//! and an object that cannot be read refuses only where the walk reaches it.
use crate::support;

use layerfs_content::compare::{below, BindingHints, ChangeWalk, Memo, Pair, Plan, TreeTable};
use layerfs_content::filesystem::name::path::PathName;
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
    /// One demand. A lost object fails all it names, as a damaged pack may.
    fn read_canonical_each(&self, ids: &[ObjectId]) -> ContentResult<Vec<ContentResult<Vec<u8>>>> {
        Ok(match self.read_canonical_batch(ids) {
            Ok(read) => read.into_iter().map(Ok).collect(),
            Err(error) => ids.iter().map(|_| Err(error.clone())).collect(),
        })
    }
    fn reads_each_at_once(&self) -> bool {
        true
    }
}
impl Counting {
    /// The demands and the largest of them since the last call.
    fn counted(&self) -> (usize, usize) {
        (self.demands.replace(0), self.largest.replace(0))
    }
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
        Plan::make(&Memo::new(&self.reader), hints, &self.left, &self.right).unwrap()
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
fn a_lost_page_refuses_only_where_the_walk_reaches_it() {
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
    // The 41st file is in the folder whose listing is lost.
    assert_eq!(trees.page(&plan, None, None, 40, true).unwrap().len(), 40);
    for count in [41, 100] {
        let refused = trees.page(&plan, None, None, count, true);
        assert!(
            matches!(refused, Err(ContentError::MissingObject)),
            "{count}"
        );
    }
    let after = trees.page(&plan, Some("/s040"), Some("/s041"), 100, true);
    assert_eq!(after.unwrap().len(), 1);
    // A new plan checks every recorded name, that one too.
    let memo = Memo::new(&trees.reader);
    let made = Plan::make(&memo, &trees.hints, &trees.left, &trees.right);
    assert!(matches!(made, Err(ContentError::MissingObject)));
}
