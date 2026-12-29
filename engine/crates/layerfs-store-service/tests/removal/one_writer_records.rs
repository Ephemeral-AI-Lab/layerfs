//! What one writer stores for Commits whose own unsent pages are named as
//! delta bases (#1439): one that takes hidden names out of its candidate, and
//! merges that do. A page still in the Save's open group is no base, so
//! nothing is sealed or sent for it. The counts are pinned: one more pack
//! means a page was sent early.
use crate::support;
use layerfs_protocol::sdk::SdkValue;
use std::{collections::BTreeMap, fs};
use support::{write, Change, Fixture};

fn text(value: &str) -> SdkValue {
    SdkValue::text(value)
}

/// Stored objects by role, and packs.
fn stored(fixture: &Fixture) -> (BTreeMap<i64, i64>, i64) {
    let db = rusqlite::Connection::open(&fixture.host.config.path).unwrap();
    let mut roles = db
        .prepare("SELECT role, count(*) FROM object_location GROUP BY role")
        .unwrap();
    let roles = roles
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let packs = db
        .query_row("SELECT count(*) FROM pack", [], |row| row.get(0))
        .unwrap();
    (roles, packs)
}

/// The objects by role and the packs `step` adds.
fn adds(fixture: &Fixture, what: &str, step: impl FnOnce()) -> (Vec<(i64, i64)>, i64) {
    let (before, packs) = stored(fixture);
    step();
    let (after, packs_after) = stored(fixture);
    let added = after
        .iter()
        .map(|(role, count)| (*role, count - before.get(role).unwrap_or(&0)))
        .filter(|(_, added)| *added != 0)
        .collect();
    println!("ONE_WRITER {what}: {added:?} packs {}", packs_after - packs);
    (added, packs_after - packs)
}

#[test]
fn a_page_of_the_same_commit_named_as_a_base_adds_no_pack() {
    let fixture = Fixture::new("one-writer-records", |source| {
        for folder in 0..3 {
            fs::create_dir(source.join(format!("d{folder}"))).unwrap();
            for file in 0..300 {
                let path = source.join(format!("d{folder}/a-file-of-this-folder-{file:03}"));
                fs::write(path, format!("{folder} {file}\n")).unwrap();
            }
        }
        903
    });
    fixture.fork("a");
    fixture.fork("b");
    let hide = |folder: u32, file: u32| {
        let path = format!("/d{folder}/a-file-of-this-folder-{file:03}");
        fixture.call("project.hide_path", vec![("path", text(&path))]);
    };
    let mut found = Vec::new();
    (0..20).for_each(|file| hide(0, 3 + file * 14));
    found.push(adds(&fixture, "Workspace Commit over hidden names", || {
        let changes = [
            Change::Create("/d0/new-1", b"new 1\n"),
            Change::Write("/d0/a-file-of-this-folder-150", b"changed\n"),
            Change::Create("/d1/new-2", b"new 2\n"),
        ];
        fixture.workspace_commit("a", &changes, 41, || {});
    }));
    (0..20).for_each(|file| hide(1, 5 + file * 14));
    found.push(adds(&fixture, "one-call Commit over hidden names", || {
        fixture.apply("b", vec![write("/d1/new-3", "new 3\n")]);
    }));
    (0..20).for_each(|file| hide(2, 7 + file * 14));
    found.push(adds(&fixture, "merge over hidden names", || {
        fixture.call(
            "branch.merge",
            vec![("branch", text("a")), ("with", text("b"))],
        );
    }));
    // Objects by role, and packs.
    let expected = [
        (vec![(1, 3), (6, 6), (7, 3), (8, 2), (9, 1), (10, 1)], 2),
        (vec![(1, 1), (6, 10), (7, 3), (8, 2), (9, 1), (10, 1)], 2),
        (vec![(6, 15), (7, 5), (8, 4), (9, 5), (10, 5)], 1),
    ];
    assert_eq!(found, expected);
    fixture.cleanup();
}
