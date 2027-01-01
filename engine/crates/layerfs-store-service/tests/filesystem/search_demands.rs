//! How much one demand of a search asks of a SQLite Store. Every call of a
//! host worker reads it through one reader, one demand at a time, so the calls
//! beside a search wait for the demand in progress (#412): of a walk the pages
//! of one folder, of a grep the texts of the 64 files it gathers. And how
//! many demands the walk of a search on PostgreSQL makes, each a round trip.
use crate::support;

use layerfs_content::{
    compare::memo::Memo, filesystem::tree::directory::decode_directory_page,
    filesystem::tree::entries::EntryFacts, object::inode_leaf::InodeKind, AuthenticatedObjects,
    ContentResult, ObjectId,
};
use layerfs_protocol::sdk::SdkValue;
use layerfs_store_service::{
    filesystem::{cache::Cached, root, tree::walk},
    lookup,
};
use std::{cell::Cell, fs, path::Path};
use support::{Fixture, Work};

/// The work of one search that finds nothing, keeping the measured folder cold
/// (only `/` is warmed so root metadata and the root directory page are cached,
/// matching the pre-DecodedPages baseline) while returning the repeated-call work
/// too so callers can assert `DecodedPages` reuse.
fn search_cold_and_repeat(
    fixture: &Fixture,
    method: &str,
    pattern: &str,
    path: &str,
) -> (Work, Work) {
    let call = || {
        fixture.call(
            method,
            vec![
                ("branch", SdkValue::text("main")),
                ("pattern", SdkValue::text(pattern)),
                ("path", SdkValue::text(path)),
            ],
        )
    };
    fixture.call(
        "file.list",
        vec![
            ("branch", SdkValue::text("main")),
            ("path", SdkValue::text("/")),
        ],
    );
    let cold_before = fixture.work();
    let cold_found = call();
    let cold = fixture.since(cold_before);
    assert!(matches!(cold_found.get("items"), Some(SdkValue::List(items)) if items.is_empty()));
    let repeat_before = fixture.work();
    let repeat_found = call();
    let repeat = fixture.since(repeat_before);
    assert!(matches!(repeat_found.get("items"), Some(SdkValue::List(items)) if items.is_empty()));
    assert_eq!(cold_found, repeat_found);
    (cold, repeat)
}

fn search(fixture: &Fixture, method: &str, pattern: &str, path: &str) -> Work {
    search_cold_and_repeat(fixture, method, pattern, path).0
}

#[test]
fn a_demand_of_a_search_holds_one_folder_or_sixty_four_texts() {
    let fixture = Fixture::new("sdk-search-demands", |source| {
        for (folder, files) in [("few", 16), ("many", 64)] {
            fs::create_dir(source.join(folder)).unwrap();
            for n in 0..files {
                let text = format!("{folder} {n}\n").repeat(200);
                fs::write(source.join(format!("{folder}/f{n:02}")), text).unwrap();
            }
        }
        for n in 0..64 {
            let folder = source.join(format!("tree/d{n:02}"));
            fs::create_dir_all(&folder).unwrap();
            fs::write(folder.join(format!("leaf{n}")), format!("{n}\n")).unwrap();
        }
        3 + 16 + 64 + 2 * 64
    });
    let few = search(&fixture, "file.grep", "NEVER_PRESENT", "/few");
    let many = search(&fixture, "file.grep", "NEVER_PRESENT", "/many");
    let (tree, tree_repeat) = search_cold_and_repeat(&fixture, "file.glob", "never", "/tree");
    println!("SDK_SEARCH_DEMANDS few={few:?} many={many:?} tree={tree:?} repeat={tree_repeat:?}");
    // The 48 files more take one inode page more and no demand for texts.
    assert_eq!(many.object_ids - few.object_ids, 48 + 1);
    assert_eq!(many.object_batches - few.object_batches, 1);
    // Each of the 65 folders on its own when cold (with `/` warmed by file.list);
    // repeated search hits DecodedPages (1 root batch, 0 directory page reads).
    assert_eq!((tree.object_ids, tree.object_batches), (68, 68));
    assert_eq!((tree_repeat.object_ids, tree_repeat.object_batches), (1, 1));
    assert!(tree_repeat.statements <= 10, "{tree_repeat:?}");
    fixture.cleanup();
}

/// The first page of a search for names may end soon, and the folders read ahead
/// for it would be for nothing. So on SQLite it reads folders together only once
/// it has come to 256 of them with its page nearly empty.
#[test]
fn a_search_reads_folders_together_once_its_page_will_not_fill_soon() {
    const FOLDERS: usize = 400;
    let fixture = Fixture::new("sdk-search-together", |source| {
        for n in 0..FOLDERS {
            let folder = source.join(format!("tree/d{n:03}"));
            fs::create_dir_all(&folder).unwrap();
            fs::write(folder.join(format!("leaf{n}")), format!("{n}\n")).unwrap();
        }
        1 + 2 * FOLDERS
    });
    let (none, none_repeat) = search_cold_and_repeat(&fixture, "file.glob", "never", "/tree");
    // Second cold fixture so `all` is measured without `none`'s DecodedPages hits.
    let all_fixture = Fixture::new("sdk-search-together-all", |source| {
        for n in 0..FOLDERS {
            let folder = source.join(format!("tree/d{n:03}"));
            fs::create_dir_all(&folder).unwrap();
            fs::write(folder.join(format!("leaf{n}")), format!("{n}\n")).unwrap();
        }
        1 + 2 * FOLDERS
    });
    all_fixture.call(
        "file.list",
        vec![
            ("branch", SdkValue::text("main")),
            ("path", SdkValue::text("/")),
        ],
    );
    let before = all_fixture.work();
    let fields = vec![
        ("branch", SdkValue::text("main")),
        ("pattern", SdkValue::text("leaf*")),
        ("path", SdkValue::text("/tree")),
        ("pageSize", SdkValue::Int(1_000)),
    ];
    let every = support::items(&all_fixture.call("file.glob", fields)).len();
    let all = all_fixture.since(before);
    println!("SDK_SEARCH_TOGETHER none={none:?} repeat={none_repeat:?} all={all:?}");
    assert_eq!(every, FOLDERS);
    // 255 folders alone and then up to 64 at once, or each of them alone (with `/` warmed).
    // Fixture's 64 KiB cache evicts decoded pages past budget while KeptReads serves repeat
    // calls from RAM with 0 directory SQLite reads.
    assert_eq!((none.object_batches, all.object_batches), (273, 417));
    assert!(none_repeat.statements <= 10, "{none_repeat:?}");
    assert!(none_repeat.rows <= 5, "{none_repeat:?}");
    assert!(none.object_ids.abs_diff(all.object_ids) <= 4);
    all_fixture.cleanup();
    fixture.cleanup();
}

/// Counts the demands that go through it.
struct Counted<'a>(&'a Cached<'a>, Cell<usize>);
impl AuthenticatedObjects for Counted<'_> {
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        self.1.set(self.1.get() + 1);
        self.0.read_canonical_batch(ids)
    }
    fn read_canonical_each(&self, ids: &[ObjectId]) -> ContentResult<Vec<ContentResult<Vec<u8>>>> {
        self.1.set(self.1.get() + 1);
        self.0.read_canonical_each(ids)
    }
}

/// The demands of a wide walk below `path` that ends with its `names`th name:
/// of each name it meets, those made since the name before, and whether it is
/// a folder.
fn walk(fixture: &Fixture, path: &str, names: usize) -> Vec<(usize, bool)> {
    let store = &fixture.service.store;
    let stack = lookup::project(store, "installed").unwrap();
    let (reader, snap) = root::open(store, &stack, "main").unwrap();
    let cached = Cached::new(&reader).unwrap();
    let counted = Counted(&cached, Cell::new(0));
    let memo = Memo::new(&counted);
    let entry = root::existing(&memo, &snap, path).unwrap();
    counted.1.set(0);
    let mut met = Vec::new();
    let visit = |_: &str, entry: EntryFacts| {
        met.push((counted.1.take(), entry.value.kind == InodeKind::Directory));
        Ok(met.len() < names)
    };
    walk::walk_excluding(memo, &snap, path, entry, None, true, |_| false, visit).unwrap();
    assert_eq!(met.len(), names, "{path}");
    met
}

#[test]
fn exclusions_leave_later_siblings_after_an_inclusive_resume() {
    let fixture = Fixture::new("walk-excluded-resume", |source| {
        folder(source, "a", 2, 1) + folder(source, "b", 1, 1) + folder(source, "c", 1, 1)
    });
    let store = &fixture.service.store;
    let stack = lookup::project(store, "installed").unwrap();
    let (reader, snap) = root::open(store, &stack, "main").unwrap();
    for wide in [false, true] {
        let memo = Memo::new(&*reader);
        let entry = root::existing(&memo, &snap, "/").unwrap();
        let mut paths = Vec::new();
        walk::walk_excluding_after(
            memo,
            &snap,
            "/",
            entry,
            None,
            wide,
            Some("/a/0"),
            true,
            |path| matches!(path, "/a/0" | "/b"),
            |path, _| {
                paths.push(path.to_owned());
                Ok(true)
            },
        )
        .unwrap();
        assert_eq!(paths, ["/a/1", "/c", "/c/0"]);
    }
    drop(reader);
    fixture.cleanup();
}

/// A fresh search skips an excluded subtree. A cursor inside it still has to
/// resolve its components before the walk continues at the next sibling.
#[test]
fn nested_resume_preserves_lookup_failures_under_an_exclusion() {
    use layerfs_content::ContentError;

    struct Missing<'a>(&'a dyn AuthenticatedObjects, ObjectId);
    impl AuthenticatedObjects for Missing<'_> {
        fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
            if ids.contains(&self.1) {
                return Err(ContentError::MissingObject);
            }
            self.0.read_canonical_batch(ids)
        }
    }

    let fixture = Fixture::new("walk-nested-resume", |source| {
        1 + folder(source, "a/nested", 2, 1) + folder(source, "b", 1, 1)
    });
    let store = &fixture.service.store;
    let stack = lookup::project(store, "installed").unwrap();
    let (reader, snap) = root::open(store, &stack, "main").unwrap();
    let nested = root::existing(&*reader, &snap, "/a/nested").unwrap();
    let missing = Missing(&*reader, nested.value.content_root);
    for wide in [false, true] {
        let search = |pages: &dyn AuthenticatedObjects, after: Option<&str>, inclusive| {
            let memo = Memo::new(pages);
            let entry = root::existing(&memo, &snap, "/").unwrap();
            let mut paths = Vec::new();
            walk::walk_excluding_after(
                memo,
                &snap,
                "/",
                entry,
                None,
                wide,
                after,
                inclusive,
                |path| path == "/a" || path.starts_with("/a/"),
                |path, _| {
                    paths.push(path.to_owned());
                    Ok(true)
                },
            )?;
            Ok::<_, layerfs_protocol::sdk::SdkRefusal>(paths)
        };
        assert_eq!(search(&missing, None, false).unwrap(), ["/b", "/b/0"]);
        for inclusive in [false, true] {
            let after = Some("/a/nested/0");
            assert_eq!(search(&*reader, after, inclusive).unwrap(), ["/b", "/b/0"]);
            assert_eq!(
                search(&missing, after, inclusive).unwrap_err(),
                lookup::content(ContentError::MissingObject)
            );
        }
    }
    drop(reader);
    fixture.cleanup();
}

/// A speculative failure can be suppressed until a folder is reached. Check
/// the requests themselves, including a visible sibling in the same lookahead.
#[test]
fn a_wide_walk_skips_hidden_pages_across_the_marker_index_threshold() {
    use layerfs_history::PathRemovalRecord;
    use layerfs_store_service::filesystem::tree::visibility::Visibility;

    struct Watch<'a> {
        reader: &'a dyn AuthenticatedObjects,
        hidden: ObjectId,
        visible: ObjectId,
        saw_ahead: Cell<bool>,
    }
    impl AuthenticatedObjects for Watch<'_> {
        fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
            assert!(!ids.contains(&self.hidden));
            self.reader.read_canonical_batch(ids)
        }

        fn read_canonical_each(
            &self,
            ids: &[ObjectId],
        ) -> ContentResult<Vec<ContentResult<Vec<u8>>>> {
            assert!(!ids.contains(&self.hidden));
            if ids.contains(&self.visible) {
                self.saw_ahead.set(true);
            }
            self.reader.read_canonical_each(ids)
        }
    }

    let fixture = Fixture::new("walk-hidden-ahead", |source| {
        folder(source, "a", 6, 1)
            + folder(source, "b", 1, 1)
            + folder(source, "c", 1, 1)
            + folder(source, "d", 1, 1)
    });
    let store = &fixture.service.store;
    let stack = lookup::project(store, "installed").unwrap();
    let (reader, snap) = root::open(store, &stack, "main").unwrap();
    let page = |path| {
        root::existing(&*reader, &snap, path)
            .unwrap()
            .value
            .content_root
    };
    let watch = Watch {
        reader: &*reader,
        hidden: page("/c"),
        visible: page("/d"),
        saw_ahead: Cell::new(false),
    };
    // While entering /b, the walker considers /c on question 7, 8 or 9.
    let visible = [
        "/a", "/a/0", "/a/1", "/a/2", "/a/3", "/a/4", "/a/5", "/b", "/d", "/d/0",
    ];
    for (after, start, question) in [(Some("/a/1"), 3, 7), (Some("/a/0"), 2, 8), (None, 0, 9)] {
        let markers = ["c", "b/0"].map(|path| PathRemovalRecord {
            path: path.as_bytes().to_vec(),
            frontier_serial: 1,
            removed_ms: 0,
        });
        let visibility = Visibility::from_markers(1, markers.into());
        let memo = Memo::new(&watch);
        let entry = root::existing(&memo, &snap, "/").unwrap();
        let questions = Cell::new(0);
        let first_hidden = Cell::new(None);
        let mut paths = Vec::new();
        walk::walk_excluding_after(
            memo,
            &snap,
            "/",
            entry,
            None,
            true,
            after,
            false,
            |path| {
                if path != "/" {
                    questions.set(questions.get() + 1);
                }
                if path == "/c" && first_hidden.get().is_none() {
                    first_hidden.set(Some(questions.get()));
                }
                visibility.hidden(path).is_some()
            },
            |path, _| {
                paths.push(path.to_owned());
                Ok(true)
            },
        )
        .unwrap();
        assert!(watch.saw_ahead.take());
        assert_eq!(first_hidden.get(), Some(question));
        assert_eq!(paths, visible[start..]);
    }
    drop(reader);
    fixture.cleanup();
}

/// The levels of pages below the root page of the folder at `path`.
fn levels(fixture: &Fixture, path: &str) -> u8 {
    let store = &fixture.service.store;
    let stack = lookup::project(store, "installed").unwrap();
    let (reader, snap) = root::open(store, &stack, "main").unwrap();
    let cached = Cached::new(&reader).unwrap();
    let entry = root::existing(&cached, &snap, path).unwrap();
    let page = cached.read_canonical(entry.value.content_root).unwrap();
    decode_directory_page(&page).unwrap().level()
}

/// Makes the folder `path` of `files` files, each name of `length` bytes, and
/// answers how many entries that are.
fn folder(source: &Path, path: &str, files: usize, length: usize) -> usize {
    let folder = source.join(path);
    fs::create_dir_all(&folder).unwrap();
    for n in 0..files {
        fs::write(folder.join(format!("{n:0length$}")), "x").unwrap();
    }
    1 + files
}

/// Folders of several directory pages. A walk that ends in the first asks as
/// often as if there were no other, one that ends in a folder of one page as
/// often as if all were such, and one that goes on asks for the pages of
/// several with one demand, not only for the first of each.
#[test]
fn a_wide_walk_makes_no_demand_for_the_folders_ahead_alone() {
    const FOLDERS: usize = 12;
    const FILES: usize = 400;
    let fixture = Fixture::new("sdk-walk-demands", |source| {
        let mut made = 4 + folder(source, "one/a0", FILES, 25);
        for n in 0..FOLDERS {
            made += folder(source, &format!("many/a{n:02}"), FILES, 25);
        }
        for (path, files) in [("small", 1), ("mixed", FILES)] {
            for (name, files) in [("a0", 1), ("a1", 1), ("b0", files), ("b1", files)] {
                made += folder(source, &format!("{path}/{name}"), files, 25);
            }
        }
        made
    });
    let demands = |path: &str, names| -> usize {
        let met = walk(&fixture, path, names);
        met.iter().map(|(demands, _)| demands).sum()
    };
    let (first, alone) = (demands("/many", 2), demands("/one", 2));
    let (mixed, small) = (demands("/mixed", 4), demands("/small", 4));
    let all = demands("/many", FOLDERS * (1 + FILES));
    let each = demands("/one", 1 + FILES);
    println!("SDK_WALK_DEMANDS first={first} alone={alone} mixed={mixed} small={small} all={all} each={each}");
    assert_eq!(first, alone);
    assert_eq!(mixed, small);
    assert!(2 * all < FOLDERS * each, "{all} for all, {each} for each");
    fixture.cleanup();
}

/// A folder of three levels of pages is read alone: a walk that ends in it
/// asks as often as if no folder came after it.
#[test]
fn a_wide_walk_in_a_folder_of_three_levels_makes_no_demand_for_others() {
    let fixture = Fixture::new("sdk-walk-levels", |source| {
        let mut made = 2;
        for (path, behind) in [("last", 0), ("deep", 4)] {
            made += folder(source, &format!("{path}/a0"), 1, 25);
            made += folder(source, &format!("{path}/a1"), 1_200, 250);
            for n in 0..behind {
                made += folder(source, &format!("{path}/b{n}"), 150, 25);
            }
        }
        made
    });
    // Those made for its first file, which is the fourth name.
    let demands = |path| walk(&fixture, path, 4)[3].0;
    let (deep, last) = (demands("/deep"), demands("/last"));
    println!("SDK_WALK_LEVELS deep={deep} last={last}");
    assert_eq!(levels(&fixture, "/deep/a1"), 2);
    assert_eq!(deep, last);
    fixture.cleanup();
}

/// Between two demands a walk meets the files that one read ahead listed: the
/// 1,000 of ten folders, as with an eleventh they would be more than 1,024.
#[test]
fn a_wide_walk_reads_no_more_than_1024_names_ahead_at_once() {
    const FOLDERS: usize = 24;
    let fixture = Fixture::new("sdk-walk-ahead", |source| {
        let folders = (0..FOLDERS).map(|n| folder(source, &format!("many/a{n:02}"), 100, 25));
        1 + folders.sum::<usize>()
    });
    let (mut files, mut most) = (0, 0);
    for (demands, folder) in walk(&fixture, "/many", FOLDERS * (1 + 100)) {
        files = if demands > 0 { 0 } else { files } + usize::from(!folder);
        most = most.max(files);
    }
    println!("SDK_WALK_AHEAD files={most}");
    assert_eq!(most, 1_000);
    fixture.cleanup();
}
