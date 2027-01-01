//! `file.cp` of a folder on a Store that pays a round trip per demand reads
//! the files of a page together: thirty cost no trip each. The copy
//! holds what the folder holds, whatever the object cache's size, on SQLite
//! and on PostgreSQL (NOT_RUN without `LAYERFS_TEST_POSTGRES_URL`).
use crate::rt;

use layerfs_protocol::sdk::SdkValue;
use layerfs_store_service::SDK_CACHE_BYTES;
use rt::{branch_arg as branch, path_arg as path, t, Opened, Store};
use std::path::Path;

fn build(source: &Path) {
    let folder = source.join("all/deeper");
    std::fs::create_dir_all(&folder).unwrap();
    for n in 0..60 {
        let text = format!("file {n}\n").repeat(1 + 40 * (n % 7));
        std::fs::write(folder.join(format!("f{n:02}.txt")), text).unwrap();
    }
    std::fs::write(folder.join("empty.txt"), "").unwrap();
    std::fs::write(source.join("all/large.txt"), "a line\n".repeat(50_000)).unwrap();
    std::fs::write(source.join("all/twice.txt"), "two names\n").unwrap();
    std::fs::hard_link(source.join("all/twice.txt"), folder.join("other.txt")).unwrap();
    std::os::unix::fs::symlink("large.txt", source.join("all/link")).unwrap();
    for (name, files) in [("few", 3), ("many", 30)] {
        std::fs::create_dir_all(source.join(name)).unwrap();
        for n in 0..files {
            let text = format!("{name} {n}\n").repeat(100);
            std::fs::write(source.join(format!("{name}/{n}.txt")), text).unwrap();
        }
    }
}

fn copy(opened: &Opened, from: &str, to: &str) {
    let sides = vec![branch(), ("from", t(from)), ("to", t(to))];
    opened.call("file.cp", sides).unwrap();
}

/// Every entry below `at`: its path from there, kind, length and text.
fn entries(opened: &Opened, at: &str) -> Vec<String> {
    let mut all = Vec::new();
    let every = vec![
        branch(),
        path(at),
        ("pattern", t("*")),
        ("pageSize", SdkValue::Int(1000)),
    ];
    let listed = opened.call("file.glob", every);
    let Some(SdkValue::List(items)) = listed.unwrap().get("items").cloned() else {
        panic!("{at}: no items");
    };
    for item in items {
        let name = item.get_text("path").unwrap().to_owned();
        let kind = item.get_text("type").unwrap().to_owned();
        let facts = opened
            .call("file.stat", vec![branch(), path(&name)])
            .unwrap();
        let text = (kind == "file").then(|| {
            let read = opened.call("file.read", vec![branch(), path(&name)]);
            format!("{:?}", read.unwrap().get("text"))
        });
        let (size, below) = (facts.get_int("size"), name.strip_prefix(at));
        all.push(format!("{below:?} {kind} {size:?} {text:?}"));
    }
    all
}

fn check(mut store: Store) {
    let source = store.dir.join("source");
    build(&source);
    store.init(&source, &mut |_, _| {});
    // The small cache takes the files in several batches.
    for (name, bytes) in [("small", rt::CACHE_BYTES), ("sdk", SDK_CACHE_BYTES)] {
        let opened = store.open_sized(name, bytes);
        if name == "small" {
            rt::fork_work(&opened);
        }
        let to = format!("/{name}");
        copy(&opened, "/all", &to);
        let (all, copied) = (entries(&opened, "/all"), entries(&opened, &to));
        assert!(all.len() >= 66, "{all:?}");
        assert_eq!(copied, all, "{name} cache");
        opened.stop();
    }
}

#[test]
fn sqlite_a_copied_folder_holds_what_the_folder_holds() {
    check(Store::sqlite("copied-folder-sqlite"));
}

#[test]
fn postgresql_a_copied_folder_holds_what_the_folder_holds() {
    let _turn = rt::postgresql_turn();
    if let Some(store) = Store::postgresql("copied_folder") {
        check(store);
    }
}

#[test]
fn postgresql_thirty_files_are_copied_without_a_trip_each() {
    let _turn = rt::postgresql_turn();
    let Some(mut store) = Store::postgresql("copied_trips") else {
        return;
    };
    let source = store.dir.join("source");
    build(&source);
    store.init(&source, &mut |_, _| {});
    let setup = store.open("setup");
    rt::fork_work(&setup);
    let mut trips = Vec::new();
    for name in ["few", "many"] {
        let opened = store.open_sized(name, SDK_CACHE_BYTES);
        let before = opened.work();
        copy(&opened, &format!("/{name}"), &format!("/copy-{name}"));
        let work = rt::since(&opened.work(), &before);
        trips.push([work[2].round_trips, work[2].connects]);
        opened.stop();
    }
    // Read the original folder from main after the work Branch has moved.
    // Include all three session groups, even the control reader used by at.
    let opened = store.open_sized("at", SDK_CACHE_BYTES);
    let before = opened.work();
    opened
        .call(
            "file.cp",
            vec![
                branch(),
                ("from", t("/many")),
                ("to", t("/historical")),
                ("at", t("main")),
            ],
        )
        .unwrap();
    let work = rt::since(&opened.work(), &before);
    // layerfs-project#469: the reader 12 before, when a stat of a directory
    // read the kinds of its children. #549 Phase 1 (H062): pre-prepared
    // statements in the open flight save 3 control-reader round trips.
    assert_eq!(
        work.map(|w| w.round_trips),
        [22, 76, 9],
        "file.cp --at main"
    );
    let read = opened
        .call("file.read", vec![branch(), path("/historical/29.txt")])
        .unwrap();
    assert_eq!(
        read.get_text("text"),
        Some("many 29\n".repeat(100).as_str())
    );
    opened.stop();
    setup.stop();
    println!("COPIED_FOLDER_TRIPS [trips, connects] (3 files, 30 files) {trips:?}");
    // The larger demand may open more of the pool's readers, which costs a
    // few trips once; a trip for each file would be 27 more.
    assert!(trips[1][0] <= trips[0][0] + 9, "{trips:?}");
}
