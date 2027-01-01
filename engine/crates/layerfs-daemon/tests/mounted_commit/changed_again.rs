//! Real kernel mounts: old names that are taken again. A path that exists is
//! never listed as removed, and no path is listed twice, on one page or many.
#![cfg(target_os = "linux")]
use crate::changed_names::Mounted;
use std::fs;
use std::path::Path;

fn write(path: &Path) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, b"text\n").unwrap();
}

/// `docs` with a few files in three levels, and `other` with some of them.
fn docs(source: &Path) -> usize {
    for file in [
        "docs/README",
        "docs/a/one",
        "docs/a/deep/two",
        "docs/b/three",
    ] {
        write(&source.join(file));
    }
    for file in ["other/README", "other/a/one", "other/new"] {
        write(&source.join(file));
    }
    13
}

const FILE: &str = "file";
const FOLDER: &str = "dir";

/// A folder is removed and made again under its name with some of its files.
#[test]
fn a_folder_that_was_made_again_lists_what_is_missing_in_it() {
    let mounted = Mounted::new("again-made", docs);
    fs::remove_dir_all(mounted.path("docs")).unwrap();
    write(&mounted.path("docs/README"));
    write(&mounted.path("docs/a/deep/two"));
    write(&mounted.path("docs/b"));
    mounted.lists(&[
        ("/docs", "modified", FOLDER),
        ("/docs/README", "added", FILE),
        ("/docs/a", "added", FOLDER),
        ("/docs/a/deep", "added", FOLDER),
        ("/docs/a/deep/two", "added", FILE),
        ("/docs/a/one", "removed", FILE),
        // A file has the name of the folder now.
        ("/docs/b", "added", FILE),
        ("/docs/b/three", "removed", FILE),
    ]);
    mounted.commit();
    mounted.end();
}

/// Another folder of the base is moved to where the removed one was. Which names
/// of the old one it has as well only the base knows, as none has a changed row:
/// no such name is called removed, and the list says that it lacks some.
#[test]
fn a_folder_that_was_moved_there_lists_what_it_has_not() {
    let mounted = Mounted::new("again-moved", docs);
    fs::remove_dir_all(mounted.path("docs")).unwrap();
    fs::rename(mounted.path("other"), mounted.path("docs")).unwrap();
    let entry = |path: &str, change: &str, kind: &str| {
        (path.to_owned(), change.to_owned(), kind.to_owned())
    };
    let docs = entry("/docs", "modified", FOLDER);
    let other = entry("/other", "removed", FOLDER);
    let moved = (vec![docs.clone(), other.clone()], true);
    // One of its own names goes as well.
    let gone = entry("/docs/README", "removed", FILE);
    let without = (vec![docs, gone, other], true);
    for (expected, remove) in [(moved, false), (without, true)] {
        if remove {
            fs::remove_file(mounted.path("docs/README")).unwrap();
        }
        for forgotten in [false, true] {
            if forgotten {
                mounted.forget();
            }
            let (entries, partial, _) = mounted.answer(None, None);
            assert_eq!((entries, partial), expected);
            for limit in [1, 2, 5] {
                assert_eq!(mounted.paged(limit), expected, "in pages of {limit}");
            }
        }
    }
    mounted.commit();
    mounted.end();
}

/// Two folders that are both gone had one path in the end: `one/sub` when it
/// went, and `two/sub`, whose folder `one` took the place of. What both held
/// is listed once, by whichever row, and what one held as well.
#[test]
fn two_removed_folders_of_one_path_list_each_name_once() {
    let mounted = Mounted::new("again-both", |source| {
        for file in ["one/sub/both", "one/sub/in/both", "one/sub/in/first"] {
            write(&source.join(file));
        }
        for file in ["two/sub/both", "two/sub/in/both", "two/sub/in/second"] {
            write(&source.join(file));
        }
        write(&source.join("two/sub/second"));
        13
    });
    fs::remove_dir_all(mounted.path("two")).unwrap();
    fs::rename(mounted.path("one"), mounted.path("two")).unwrap();
    fs::remove_dir_all(mounted.path("two/sub")).unwrap();
    let both = [
        ("/one", "removed", FOLDER),
        ("/two", "modified", FOLDER),
        ("/two/sub", "removed", FOLDER),
        ("/two/sub/both", "removed", FILE),
        ("/two/sub/in", "removed", FOLDER),
        ("/two/sub/in/both", "removed", FILE),
        ("/two/sub/in/first", "removed", FILE),
        ("/two/sub/in/second", "removed", FILE),
        ("/two/sub/second", "removed", FILE),
    ];
    mounted.lists(&both);
    // A new file at a place that both had.
    write(&mounted.path("two/sub/in/both"));
    mounted.lists(&[
        both[0],
        both[1],
        ("/two/sub", "modified", FOLDER),
        both[3],
        ("/two/sub/in", "added", FOLDER),
        ("/two/sub/in/both", "added", FILE),
        both[6],
        both[7],
        both[8],
    ]);
    mounted.commit();
    mounted.end();
}

/// Folders that change places keep their files, and none of them is removed.
#[test]
fn folders_that_change_places_are_two_changes() {
    let mounted = Mounted::new("again-swapped", docs);
    fs::rename(mounted.path("docs"), mounted.path("between")).unwrap();
    fs::rename(mounted.path("other"), mounted.path("docs")).unwrap();
    fs::rename(mounted.path("between"), mounted.path("other")).unwrap();
    fs::remove_file(mounted.path("other/a/one")).unwrap();
    mounted.lists(&[
        ("/docs", "modified", FOLDER),
        ("/other", "modified", FOLDER),
        ("/other/a/one", "removed", FILE),
    ]);
    mounted.commit();
    mounted.end();
}
