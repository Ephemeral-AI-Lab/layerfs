//! #1303: the level walk `project.stats` counts with answers exactly the
//! entries the ordered walk ([`Walker`]) answers, below any path, once
//! each; it lists no more names than its limit; with hidden paths the
//! counts are those of the ordered walk less what the markers hide; the
//! size below a path is the summed length of the files the ordered walk
//! reaches; and `project.stats` counts exactly the work budget complete and
//! one more partial, whose size is the recorded total. SQLite only (the
//! installed-Store fixture); the PostgreSQL work of the walk is pinned in
//! `read_round_trips`.
use crate::support;
use layerfs_content::{filesystem::tree::entries::EntryFacts, object::inode_leaf::InodeKind};
use layerfs_protocol::sdk::SdkValue;
use layerfs_store_service::{
    filesystem::{
        cache::Cached,
        root,
        tree::{level::Level, visibility::Visibility, walk::Walker},
    },
    lookup,
};
use std::{collections::BTreeMap, os::unix::fs::symlink};

/// Folders past one chunk of the frontier (256), and past one wide page.
const SIBLINGS: usize = 300;
const WIDE: usize = 600;
const DEPTH: usize = 12;

fn fixture(label: &str) -> support::Fixture {
    support::Fixture::new(label, |source| {
        // Each file holds its own path below the source and a newline.
        let write = |path: &str| {
            std::fs::write(source.join(path), format!("{path}\n")).unwrap();
        };
        let mut count = 0;
        // One folder over 256 names: several pages, each resumed.
        std::fs::create_dir(source.join("wide")).unwrap();
        count += 1;
        for n in 0..WIDE {
            write(&format!("wide/f{n:04}"));
            count += 1;
        }
        // More sibling folders than one chunk lists.
        for n in 0..SIBLINGS {
            std::fs::create_dir_all(source.join(format!("many/m{n:03}"))).unwrap();
            write(&format!("many/m{n:03}/x"));
            count += 2;
        }
        std::fs::create_dir_all(source.join("many/empty")).unwrap();
        count += 2;
        // A deep tree, a file on every level.
        let mut deep = String::new();
        for level in 0..DEPTH {
            deep.push_str(&format!("d{level}/"));
            std::fs::create_dir(source.join(&deep)).unwrap();
            write(&format!("{deep}leaf"));
            count += 2;
        }
        // A file, a hard link to it, a symlink to it and one to a folder
        // (never followed); a folder to hide.
        write("top");
        std::fs::hard_link(source.join("top"), source.join("alias")).unwrap();
        symlink("top", source.join("link")).unwrap();
        symlink("d0", source.join("folder-link")).unwrap();
        std::fs::create_dir_all(source.join("secret/inner")).unwrap();
        write("secret/inner/x");
        count + 7
    })
}

type Entries = BTreeMap<String, EntryFacts>;

/// Every entry once: a path answered twice fails.
fn keyed(entries: Vec<(String, EntryFacts)>) -> Entries {
    let mut keyed = Entries::new();
    for (path, entry) in entries {
        assert!(keyed.insert(path.clone(), entry).is_none(), "{path} twice");
    }
    keyed
}

#[test]
fn the_level_walk_reaches_what_the_ordered_walk_reaches() {
    let fixture = fixture("level-walk");
    let store = &fixture.service.store;
    let stack = lookup::project(store, "installed").unwrap();
    let reader = root::reader(store, &stack);
    let snap = root::resolve(store, &stack, &reader, "main").unwrap();
    let ordered = |path: &str| {
        let mut walk = Walker::new(&reader, &snap, path).unwrap();
        let mut entries = Vec::new();
        while let Some(entry) = walk.next().unwrap() {
            entries.push(entry);
        }
        entries
    };
    let level = |path: &str, limit: u64| {
        let cached = Cached::new(&reader).unwrap();
        let mut walk = Level::new(&cached, &snap, path, limit).unwrap();
        let mut entries = Vec::new();
        while let Some(entry) = walk.next().unwrap() {
            entries.push(entry);
        }
        entries
    };
    let all = keyed(ordered("/"));
    assert_eq!(all.len(), WIDE + 1 + 2 * SIBLINGS + 2 + 2 * DEPTH + 7);
    assert_eq!(all["/folder-link"].value.kind, InodeKind::Symlink);
    assert!(!all.keys().any(|path| path.starts_with("/folder-link/")));
    for path in [
        "/",
        "/wide",
        "/many",
        "/many/m007",
        "/many/empty",
        "/d0",
        "/d0/d1/d2/d3",
        "/top",
        "/alias",
        "/link",
        "/folder-link",
        "/wide/f0300",
    ] {
        assert_eq!(
            keyed(level(path, u64::MAX)),
            keyed(ordered(path)),
            "below {path}"
        );
    }
    // A missing path is refused as the ordered walk refuses it.
    let cached = Cached::new(&reader).unwrap();
    let missing = Level::new(&cached, &snap, "/absent", u64::MAX)
        .err()
        .expect("a missing path is refused");
    let ordered_missing = Walker::new(&reader, &snap, "/absent")
        .err()
        .expect("a missing path is refused");
    assert_eq!(missing.code, ordered_missing.code);
    // A file path lists no name: it is answered under any limit.
    for limit in [0, 1] {
        assert_eq!(
            keyed(level("/top", limit)),
            keyed(ordered("/top")),
            "{limit}"
        );
    }

    // The size below a path: each file holds its path below the source and
    // a newline, as many bytes as its path here (a hard link per path).
    for path in ["/wide", "/many", "/d0", "/d0/d1/d2/d3", "/top"] {
        let want: i64 = ordered(path)
            .iter()
            .filter(|(_, entry)| entry.value.kind == InodeKind::RegularFile)
            .map(|(path, _)| path.len() as i64)
            .sum();
        let stats = fixture.call("project.stats", vec![("path", SdkValue::text(path))]);
        assert_eq!(stats.get_int("logical"), Some(want), "{path}: {stats:?}");
    }

    // The limit: never more names than it, all of them when it allows.
    let total = all.len() as u64;
    for limit in [0, 1, 255, 256, 257, 700, total - 1, total, total + 1] {
        let some = keyed(level("/", limit));
        assert_eq!(some.len() as u64, limit.min(total), "limit {limit}");
        for (path, entry) in &some {
            assert_eq!(all.get(path), Some(entry), "limit {limit}: {path}");
        }
    }
}

#[test]
fn hidden_paths_count_as_the_ordered_walk_less_the_markers() {
    let fixture = fixture("level-walk-hidden");
    let before = fixture.call("project.stats", vec![]);
    let hide = ["/secret", "/wide/f0300", "/many/m100"];
    for path in hide {
        fixture.call("project.hide_path", vec![("path", SdkValue::text(path))]);
    }
    let store = &fixture.service.store;
    let stack = lookup::project(store, "installed").unwrap();
    let reader = root::reader(store, &stack);
    let snap = root::resolve(store, &stack, &reader, "main").unwrap();
    let seen = Visibility::for_snap(store, &snap).unwrap();
    for path in ["/", "/wide", "/many", "/d0"] {
        let (mut files, mut directories, mut symlinks) = (0, 0, 0);
        let mut walk = Walker::new(&reader, &snap, path).unwrap();
        while let Some((path, entry)) = walk.next().unwrap() {
            if seen.hidden(&path).is_some() {
                continue;
            }
            match entry.value.kind {
                InodeKind::RegularFile => files += 1,
                InodeKind::Directory => directories += 1,
                InodeKind::Symlink => symlinks += 1,
            }
        }
        let stats = fixture.call("project.stats", vec![("path", SdkValue::text(path))]);
        assert_eq!(stats.get_int("files"), Some(files), "{path}: {stats:?}");
        assert_eq!(
            stats.get_int("directories"),
            Some(directories),
            "{path}: {stats:?}"
        );
        assert_eq!(
            stats.get_int("symlinks"),
            Some(symlinks),
            "{path}: {stats:?}"
        );
        assert_eq!(stats.get("complete"), Some(&SdkValue::Bool(true)));
    }
    // The whole tree's size leaves the hidden files out: each holds its
    // path below the source and a newline.
    let hidden: i64 = ["secret/inner/x", "wide/f0300", "many/m100/x"]
        .iter()
        .map(|path| path.len() as i64 + 1)
        .sum();
    let after = fixture.call("project.stats", vec![]);
    assert_eq!(
        after.get_int("logical"),
        before.get_int("logical").map(|logical| logical - hidden),
        "{before:?} {after:?}"
    );
}

#[test]
fn whole_tree_size_subtracts_each_hidden_hard_link() {
    let fixture = support::Fixture::new("level-walk-links", |source| {
        std::fs::create_dir(source.join("dir")).unwrap();
        let file = source.join("a");
        std::fs::write(&file, b"abc").unwrap();
        std::fs::hard_link(&file, source.join("dir/b")).unwrap();
        std::fs::hard_link(&file, source.join("dir/c")).unwrap();
        4
    });
    let check = |path: &str, files, bytes| {
        let stats = fixture.call("project.stats", vec![("path", SdkValue::text(path))]);
        assert_eq!(stats.get("complete"), Some(&SdkValue::Bool(true)));
        assert_eq!(stats.get_int("files"), Some(files), "{path}: {stats:?}");
        assert_eq!(stats.get_int("logical"), Some(bytes), "{path}: {stats:?}");
    };
    let hide = |path: &str| {
        fixture.call("project.hide_path", vec![("path", SdkValue::text(path))]);
    };
    check("/", 3, 9);
    check("/dir", 2, 6);
    hide("/a");
    check("/", 2, 6);
    check("/dir", 2, 6);
    hide("/dir");
    check("/", 0, 0);
    fixture.cleanup();
}

#[test]
fn hard_links_to_a_chunked_file_span_two_length_windows() {
    use layerfs_content::{filesystem::construction::statistics::LENGTH_WINDOW, policy};

    let small = LENGTH_WINDOW - 1;
    let large = policy::DEFAULT_SMALL_FILE_THRESHOLD_BYTES as usize + 1;
    let fixture = support::Fixture::new("level-walk-windows", |source| {
        let keep = source.join("keep");
        let hide = source.join("hide");
        std::fs::create_dir(&keep).unwrap();
        std::fs::create_dir(&hide).unwrap();
        for n in 0..small {
            let name = format!("f{n:04}");
            std::fs::write(keep.join(&name), &n.to_le_bytes()[..3]).unwrap();
            std::fs::hard_link(keep.join(&name), hide.join(&name)).unwrap();
        }
        // The last root of the first batch and the only root of the
        // second refer to the same chunked file in each directory.
        let file = keep.join("y");
        std::fs::write(&file, vec![7; large]).unwrap();
        for name in ["keep/z", "hide/y", "hide/z"] {
            std::fs::hard_link(&file, source.join(name)).unwrap();
        }
        2 + 2 * (small + 2)
    });
    let check = |path: &str, files: usize, bytes: usize| {
        let before = fixture.service.store.work();
        let stats = fixture.call("project.stats", vec![("path", SdkValue::text(path))]);
        let after = fixture.service.store.work();
        // Whole-tree counts measure hidden paths. Subtrees measure visible ones.
        let measured = if path == "/" {
            2 * (small + 2) - files
        } else {
            files
        };
        assert_eq!(after.length_ids - before.length_ids, measured as u64);
        assert_eq!(
            after.length_batches - before.length_batches,
            measured.div_ceil(LENGTH_WINDOW) as u64
        );
        assert_eq!(stats.get("complete"), Some(&SdkValue::Bool(true)));
        assert_eq!(stats.get_int("files"), Some(files as i64), "{stats:?}");
        assert_eq!(stats.get_int("logical"), Some(bytes as i64), "{stats:?}");
    };
    fixture.call("project.hide_path", vec![("path", SdkValue::text("/hide"))]);
    let bytes = small * 3 + 2 * large;
    check("/", small + 2, bytes);
    check("/keep", small + 2, bytes);
    fixture.call(
        "project.hide_path",
        vec![("path", SdkValue::text("/keep/z"))],
    );
    check("/", small + 1, bytes - large);
    check("/keep", small + 1, bytes - large);
    fixture.cleanup();
}

/// Folders of `FILES` files each: one chunk of them lists more names than
/// one inode read may take (1,024).
const FOLDERS: usize = 20;
const FILES: usize = 499;

/// The budget edge, through the method table: exactly the work budget
/// (10,000 entries) below `/a` counts complete; one more below `/b` stops
/// with the budget counted and `complete: false`. Below `/a` a chunk lists
/// 20 windows of 256 names, more than one inode read takes, and the walk
/// still answers what the ordered walk answers. Only the answers are
/// checked: how many inode reads the chunk takes is not counted here (the
/// split is bounded by `VALUES`, checked at compile time against the
/// storage reader's limits).
#[test]
fn the_budget_edge_and_a_chunk_of_more_names_than_one_inode_read() {
    let fixture = support::Fixture::new("level-walk-edge", |source| {
        for top in ["a", "b"] {
            for folder in 0..FOLDERS {
                let folder = source.join(format!("{top}/c{folder:02}"));
                std::fs::create_dir_all(&folder).unwrap();
                for file in 0..FILES {
                    std::fs::write(folder.join(format!("f{file:03}")), b"x").unwrap();
                }
            }
        }
        std::fs::write(source.join("b/z"), b"x").unwrap();
        2 + 2 * FOLDERS * (FILES + 1) + 1
    });
    let below = |path: &str| fixture.call("project.stats", vec![("path", SdkValue::text(path))]);
    let budget = (FOLDERS * (FILES + 1)) as i64;
    assert_eq!(budget, 10_000, "the work budget");
    let exact = below("/a");
    assert_eq!(
        exact.get("complete"),
        Some(&SdkValue::Bool(true)),
        "{exact:?}"
    );
    assert_eq!(exact.get_int("directories"), Some(FOLDERS as i64));
    assert_eq!(exact.get_int("files"), Some((FOLDERS * FILES) as i64));
    assert_eq!(exact.get_int("logical"), Some((FOLDERS * FILES) as i64));
    let over = below("/b");
    assert_eq!(
        over.get("complete"),
        Some(&SdkValue::Bool(false)),
        "{over:?}"
    );
    assert!(over.get_text("reason").is_some(), "{over:?}");
    let counted = over.get_int("directories").unwrap() + over.get_int("files").unwrap();
    assert_eq!(counted, budget, "{over:?}");
    // The folders and `z` are listed before the folders' files.
    assert_eq!(
        over.get_int("directories"),
        Some(FOLDERS as i64),
        "{over:?}"
    );
    assert_eq!(over.get_int("logical"), Some(budget - FOLDERS as i64));
    // A partial count of the whole tree keeps the recorded size: every file
    // holds one byte.
    let whole = fixture.call("project.stats", vec![]);
    assert_eq!(
        whole.get("complete"),
        Some(&SdkValue::Bool(false)),
        "{whole:?}"
    );
    assert_eq!(
        whole.get_int("logical"),
        Some((2 * FOLDERS * FILES + 1) as i64),
        "{whole:?}"
    );

    let store = &fixture.service.store;
    let stack = lookup::project(store, "installed").unwrap();
    let reader = root::reader(store, &stack);
    let snap = root::resolve(store, &stack, &reader, "main").unwrap();
    let mut ordered = Walker::new(&reader, &snap, "/a").unwrap();
    let mut want = Vec::new();
    while let Some(entry) = ordered.next().unwrap() {
        want.push(entry);
    }
    let cached = Cached::new(&reader).unwrap();
    let mut level = Level::new(&cached, &snap, "/a", u64::MAX).unwrap();
    let mut got = Vec::new();
    while let Some(entry) = level.next().unwrap() {
        got.push(entry);
    }
    assert_eq!(keyed(got), keyed(want));

    // All files are hidden. Only files reached within the budget are
    // subtracted, including the final incomplete batch.
    for path in ["/a", "/b"] {
        fixture.call("project.hide_path", vec![("path", SdkValue::text(path))]);
    }
    let hidden = fixture.call("project.stats", vec![]);
    assert_eq!(hidden.get("complete"), Some(&SdkValue::Bool(false)));
    assert_eq!(hidden.get_int("files"), Some(0));
    let reached = budget - 2 - (2 * FOLDERS) as i64;
    assert_eq!(
        hidden.get_int("logical"),
        Some((2 * FOLDERS * FILES + 1) as i64 - reached)
    );
}
