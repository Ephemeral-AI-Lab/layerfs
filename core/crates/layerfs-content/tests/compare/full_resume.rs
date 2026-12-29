//! A resumed full walk starts each listing at its cursor (#364 item 4).
//!
//! A difference too large to plan takes the full walk of both trees, one page
//! at a time, each page resuming after the last path the previous one listed.
//! Every directory on that path was listed again from its first name, so a
//! page deep into a large directory read every window before its cursor: the
//! relink-over-relink verify of range 16 paid 1.3 ms an entry. A resumed walk
//! lists the same pairs as the uninterrupted one, and the reads a page makes
//! before its first listed pair do not follow how far the cursor is.
use crate::support;

use layerfs_content::compare::{BindingHints, ChangeWalk, Memo, Pair, Plan};
use layerfs_content::filesystem::name::path::PathName;
use layerfs_content::filesystem::tree::entries::TreeTable;
use layerfs_content::filesystem::FilesystemResources;
use layerfs_content::{AuthenticatedObjects, ContentResult, ObjectId};
use std::cell::Cell;
use std::collections::BTreeMap;
use support::filesystem::{synthetic, TreeStore};
use support::topology::{update_resident, Rowset, Shape, ROOT};

const FILES: usize = 600;

/// Both trees' objects, counting the ids asked for.
struct Counting {
    store: TreeStore,
    reads: Cell<usize>,
}
impl AuthenticatedObjects for Counting {
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        self.reads.set(self.reads.get() + ids.len());
        self.store.read_canonical_batch(ids)
    }
}

/// `d` holds `FILES` files on both sides; the right side allocates one
/// directory first, so every file there has another serial.
fn trees() -> (Counting, TreeTable, TreeTable) {
    let build = |shift: bool| {
        let mut shape = Shape::new();
        if shift {
            shape.dir(ROOT, "a");
        }
        let d = shape.dir(ROOT, "d");
        for file in 0..FILES {
            shape.file(d, &format!("f{file:04}"));
        }
        shape.file(ROOT, "z");
        shape.build()
    };
    let (left, right) = (build(false), build(true));
    let mut store = TreeStore::new();
    store.absorb(&left.store);
    store.absorb(&right.store);
    let reader = Counting {
        store,
        reads: Cell::new(0),
    };
    let left = TreeTable::open(&reader, left.root).unwrap();
    let right = TreeTable::open(&reader, right.root).unwrap();
    (reader, left, right)
}

/// The component of `cursor` right below directory `path`.
fn component(cursor: &str, path: &str) -> Option<PathName> {
    let rest = if path == "/" {
        cursor.strip_prefix('/')
    } else {
        cursor.strip_prefix(path)?.strip_prefix('/')
    }?;
    rest.split('/')
        .next()
        .filter(|name| !name.is_empty())
        .map(|name| PathName::new(name).unwrap())
}

/// Up to `count` pairs after `cursor`, entering every pair as the SDK's
/// difference does, and the reads made before the first of them.
fn page(
    reader: &Counting,
    left: &TreeTable,
    right: &TreeTable,
    cursor: Option<&str>,
    count: usize,
) -> (Vec<String>, usize) {
    reader.reads.set(0);
    let from = cursor.and_then(|cursor| component(cursor, "/"));
    let mut walk = ChangeWalk::full(reader, left, right, from.as_ref()).unwrap();
    let (mut listed, mut before) = (Vec::new(), None);
    while listed.len() < count {
        let Some(pair) = walk.next_pair().unwrap() else {
            break;
        };
        let path: &String = &pair.0;
        if let Some(cursor) = cursor {
            if path.split('/').cmp(cursor.split('/')) != std::cmp::Ordering::Greater {
                let on_path = cursor == path
                    || cursor
                        .strip_prefix(path.as_str())
                        .is_some_and(|rest| rest.starts_with('/'));
                if on_path {
                    let next = component(cursor, path);
                    walk.enter_from(&pair, next.as_ref()).unwrap();
                }
                continue;
            }
        }
        before.get_or_insert(reader.reads.get());
        listed.push(path.clone());
        let pair: Pair = pair;
        walk.enter(&pair).unwrap();
    }
    (listed, before.unwrap_or(reader.reads.get()))
}

#[test]
fn a_resumed_full_walk_lists_the_same_pairs_and_reads_from_its_cursor() {
    let (reader, left, right) = trees();
    let (all, _) = page(&reader, &left, &right, None, usize::MAX);
    // a, d, its files, z.
    assert_eq!(all.len(), FILES + 3);
    let mut costs = Vec::new();
    for at in [2, 100, 300, FILES - 10] {
        let cursor = all[at].as_str();
        let (listed, before) = page(&reader, &left, &right, Some(cursor), 50);
        let expected: Vec<String> = all[at + 1..].iter().take(50).cloned().collect();
        assert_eq!(listed, expected, "resumed after {cursor}");
        costs.push((cursor.to_owned(), before));
    }
    // The reads before a page's first pair do not grow with the cursor's
    // position in the directory.
    let first = costs[0].1;
    for (cursor, before) in &costs {
        assert!(
            *before <= first + 4,
            "resuming after {cursor} read {before} objects first, after {} read {first}",
            costs[0].0
        );
    }
}

#[derive(Default)]
struct Hints(BTreeMap<u64, Vec<(u64, PathName)>>);

impl Hints {
    fn record(&mut self, serial: u64, parent: u64, name: &str) {
        self.0
            .entry(serial)
            .or_default()
            .push((parent, PathName::new(name).unwrap()));
    }
}

impl BindingHints for Hints {
    fn bindings_of(&self, child: u64) -> ContentResult<Vec<(u64, PathName)>> {
        Ok(self.0.get(&child).cloned().unwrap_or_default())
    }
}

struct Demands<'a> {
    memo: Memo<'a>,
    ids: Cell<usize>,
}

impl AuthenticatedObjects for Demands<'_> {
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        self.ids.set(self.ids.get() + ids.len());
        self.memo.read_canonical_batch(ids)
    }
}

fn file_name(prefix: char, index: usize) -> String {
    // Make both the narrow and wide fixtures span directory pages.
    format!("{prefix}-{index:04}-{}", "x".repeat(120))
}

fn changed_trees(count: usize, rename: bool) -> (Counting, TreeTable, TreeTable, Plan) {
    let mut shape = Shape::new();
    let wide = shape.dir(ROOT, "wide");
    let mut hints = Hints::default();
    hints.record(wide, ROOT, "wide");
    let mut files = Vec::new();
    for index in 0..count {
        let name = file_name('a', index);
        let serial = shape.file(wide, &name);
        hints.record(serial, wide, &name);
        files.push((serial, name));
    }
    let old = shape.build();
    let mut rows = Rowset::new();
    for (index, (serial, name)) in files.iter().enumerate() {
        if rename {
            // The serial and all inode fields stay unchanged. The difference
            // must discover both names from the directory binding delta.
            let moved = file_name('z', index);
            hints.record(*serial, wide, &moved);
            rows = rows.unbind(wide, name).bind(wide, &moved, *serial);
        } else {
            let mut value = old.stored(*serial);
            value.content_root = synthetic("changed-content");
            rows = rows.value(*serial, value);
        }
    }
    let (answer, emitted) = update_resident(&old, &rows, FilesystemResources::default());
    let mut store = old.store;
    store.absorb(&emitted);
    let reader = Counting {
        store,
        reads: Cell::new(0),
    };
    let left = TreeTable::open(&reader, old.root).unwrap();
    let right = TreeTable::open(&reader, answer.unwrap().root).unwrap();
    let left_directory = left.value(&reader, wide).unwrap().unwrap();
    let right_directory = right.value(&reader, wide).unwrap().unwrap();
    assert_eq!(
        left_directory.content_root != right_directory.content_root,
        rename
    );
    let plan = Plan::make(&Memo::new(&reader), &hints, &left, &right)
        .unwrap()
        .unwrap();
    (reader, left, right, plan)
}

#[test]
fn long_renames_keep_the_first_name_beyond_each_byte_window() {
    let (reader, left, right, plan) = changed_trees(257, true);
    let memo = Memo::new(&reader);
    let mut walk = ChangeWalk::planned_page(&memo, &left, &right, &plan, None, 256).unwrap();
    let folder = walk.next_pair().unwrap().unwrap();
    walk.enter(&folder).unwrap();
    for prefix in ['a', 'z'] {
        for index in 0..257 {
            let (path, before, after) = walk.next_pair().unwrap().unwrap();
            assert_eq!(path, format!("/wide/{}", file_name(prefix, index)));
            assert_eq!(before.is_some(), prefix == 'a');
            assert_eq!(after.is_some(), prefix == 'z');
        }
    }
    assert!(walk.next_pair().unwrap().is_none());
}

#[test]
fn one_item_planned_pages_seek_and_only_prepare_their_window() {
    for rename in [false, true] {
        for width in [64, 512] {
            let (reader, left, right, plan) = changed_trees(width, rename);
            let middle = file_name('a', width / 2);
            let last = file_name('a', width - 1);
            let first_new = rename.then(|| file_name('z', 0));
            let selections = [
                (None, Some(file_name('a', 0))),
                (Some(middle), Some(file_name('a', width / 2 + 1))),
                (Some(last), first_new),
            ];
            for (from, expected) in selections {
                let provider_start = reader.reads.get();
                let demand = Demands {
                    memo: Memo::new(&reader),
                    ids: Cell::new(0),
                };
                let from = from.map(|name| PathName::new(&name).unwrap());
                let root_name = PathName::new("wide").unwrap();
                let mut walk =
                    ChangeWalk::planned_page(&demand, &left, &right, &plan, Some(&root_name), 1)
                        .unwrap();
                let directory = walk.next_pair().unwrap().unwrap();
                assert_eq!(directory.0, "/wide");
                walk.enter_from(&directory, from.as_ref()).unwrap();
                if let Some(from) = from.as_ref() {
                    // Seeking is inclusive even when the name is absent on
                    // the right. A caller can enter a cursor directory.
                    let cursor = walk.next_pair().unwrap().unwrap();
                    assert_eq!(cursor.0, format!("/wide/{}", from.as_str()));
                }
                let first = walk.next_pair().unwrap();
                assert_eq!(
                    first.as_ref().map(|pair| pair.0.as_str()),
                    expected
                        .as_ref()
                        .map(|name| format!("/wide/{name}"))
                        .as_deref(),
                );
                if let Some((path, before, after)) = first {
                    if rename {
                        assert_eq!(before.is_none(), path.starts_with("/wide/z-"));
                        assert_eq!(after.is_none(), path.starts_with("/wide/a-"));
                    } else {
                        let before = before.unwrap();
                        let after = after.unwrap();
                        assert_eq!(before.serial, after.serial);
                        assert_ne!(before.value.content_root, after.value.content_root);
                    }
                }
                let ids = demand.ids.get();
                let provider_ids = reader.reads.get() - provider_start;
                assert!(
                    ids <= 48,
                    "width={width} renamed={rename} from={from:?} logical_ids={ids} provider_ids={provider_ids}"
                );
            }
        }
    }
}
