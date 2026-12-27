//! Real kernel mounts: the names on record in a Store are those of all its
//! projects, and a damaged block of them says nothing. The list of changes is
//! right whatever the record holds, and reads a bounded part of it.
#![cfg(target_os = "linux")]
use crate::changed_names::Mounted;
use layerfs_history::BindingHint;
use std::fs;

/// Folders of one file each: more than a short walk of the base reads.
const FOLDERS: usize = 400;
/// Other projects of the Store.
const PROJECTS: u64 = 2_000;

fn many_folders(source: &std::path::Path) -> usize {
    for folder in 0..FOLDERS {
        let folder = source.join(format!("folder-{folder:03}"));
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("file"), b"text\n").unwrap();
    }
    2 * FOLDERS
}

/// Many other projects of the Store record other names for the same inode
/// numbers, all of them later. That changes neither the list nor, by more than
/// a bounded part of the record, what a call reads: for a few files, at most
/// 584 KiB of each group they are in, and for many files, 2 MiB in each of
/// three parts.
#[test]
fn the_names_of_other_projects_do_not_make_a_call_larger() {
    let mounted = Mounted::new("record-crowded", many_folders);
    let few = ["folder-000", "folder-199", "folder-399"];
    for folder in few {
        fs::write(mounted.path(folder).join("file"), b"changed\n").unwrap();
    }
    let listed = |folders: &[&str]| -> Vec<(String, String, String)> {
        (folders.iter())
            .map(|folder| (format!("/{folder}/file"), "modified".into(), "file".into()))
            .collect()
    };
    // The bytes one listing reads of the Store, its pages known already.
    let read = |expected: &[(String, String, String)]| {
        assert_eq!(mounted.pages(1_000), expected);
        let before = mounted.read_bytes();
        assert_eq!(mounted.pages(1_000), expected);
        mounted.read_bytes() - before
    };
    let alone = read(&listed(&few));
    for project in 0..PROJECTS {
        let names: Vec<_> = (1..=2 * FOLDERS as u64 + 1)
            .map(|child| BindingHint {
                child,
                parent: child % 90 + 1,
                name: format!("{child}-of-{project}").into_bytes(),
            })
            .collect();
        mounted.history().record_bindings(&names).unwrap();
    }
    let crowded = read(&listed(&few));
    println!("few files: {alone} bytes alone, {crowded} among {PROJECTS} projects");
    assert!(crowded < 2_500_000, "{alone} bytes alone, {crowded} now");

    let every: Vec<String> = (0..FOLDERS)
        .map(|folder| format!("folder-{folder:03}"))
        .collect();
    for folder in &every {
        fs::write(mounted.path(folder).join("file"), b"changed\n").unwrap();
    }
    let every: Vec<&str> = every.iter().map(String::as_str).collect();
    let crowded = read(&listed(&every));
    println!("every file: {crowded} bytes among {PROJECTS} projects");
    assert!(crowded < 7_500_000, "{crowded}");
    mounted.commit();
    mounted.end();
}

/// One byte of every block of recorded names is changed, as a bad disk does it.
/// The names are missing then, not the Workspace: they are found in the base,
/// `unmount` tells them, and a Commit saves the changes.
#[test]
fn a_damaged_block_of_recorded_names_counts_as_missing() {
    let mounted = Mounted::new("record-damaged", |source| {
        fs::create_dir_all(source.join("a/b")).unwrap();
        fs::write(source.join("a/b/file"), b"text\n").unwrap();
        fs::write(source.join("a/kept"), b"text\n").unwrap();
        4
    });
    mounted.change_record(
        "UPDATE binding_hint_block SET body = CAST(substr(body, 1, length(body) - 1) \
         || CASE hex(substr(body, -1)) WHEN '00' THEN x'01' ELSE x'00' END AS BLOB)",
    );
    fs::write(mounted.path("a/b/file"), b"changed\n").unwrap();
    let expected = [("/a/b/file".into(), "modified".into(), "file".into())];
    for forgotten in [false, true] {
        if forgotten {
            mounted.forget();
        }
        assert_eq!(mounted.answer(None, None), (expected.to_vec(), false, None));
        assert_eq!(mounted.pages(1), expected);
        assert_eq!(mounted.refused(), ["/a/b/file"]);
    }
    mounted.commit();
    mounted.end();
}
