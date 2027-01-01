//! The time pass after a merge asks the Store for windows of folders and
//! files, not for one at a time: the round trips of a Branch merge, a
//! publication and a Commit whose Branch moved stay almost the same with ten
//! times the change, and both backends give the same files.
//!
//! The PostgreSQL half needs `LAYERFS_TEST_POSTGRES_URL` and reports NOT_RUN
//! without it.
use crate::adversary::{apply, commit, verdict, Kind, Op, Service, TestStore, Tree, Verdict};
use layerfs_persistence::SqlWork;
use layerfs_protocol::sdk::SdkValue;

fn folder(n: usize) -> String {
    format!("/p{:02}/d{n:03}", n / 20)
}

/// One change in each of `folders` folders.
fn change(kind: &str, folders: usize) -> Vec<Op> {
    let mut ops = Vec::new();
    for n in 0..folders {
        let (at, body) = (folder(n), format!("{kind} {n}\n").into_bytes());
        match kind {
            "add" => ops.push(Op::Write(format!("{at}/new"), body)),
            "edit" => ops.push(Op::Write(format!("{at}/f"), body)),
            _ => {
                ops.push(Op::Write(format!("{at}/t"), body));
                ops.push(Op::Rename(format!("{at}/t"), format!("{at}/f")));
            }
        }
    }
    ops
}

fn save(store: &TestStore, name: &str, ops: &[Op]) {
    let service = store.open();
    let workspace = service.bind(store.branch(name));
    for op in ops {
        apply(&workspace, op).unwrap_or_else(|error| panic!("{op:?}: {error}"));
    }
    let done = commit(&workspace);
    assert!(matches!(verdict(&done), Verdict::Committed(_)), "{name}");
    service.unmount(workspace);
    service.stop();
}

/// The round trips of `step`, on PostgreSQL; the statements, on SQLite.
fn counted(store: &TestStore, service: &Service, step: impl FnOnce()) -> u64 {
    let sessions = service.service.opened.sql_sessions();
    let work = || {
        let (writer, readers, _) = sessions.totals();
        let mut total: SqlWork = writer.unwrap_or_default();
        total.accumulate(&readers.unwrap_or_default());
        total
    };
    let before = work();
    step();
    let work = work().since(&before);
    match store.kind {
        Kind::Postgres => work.round_trips,
        Kind::Sqlite => work.statements,
    }
}

/// The counts of a merge, a publication and a Commit whose Branch moved, each
/// on a service that has read nothing yet, and the files they give.
fn counts(store: &TestStore, kind: &str, folders: usize) -> ([u64; 3], [Tree; 3]) {
    let small = [Op::Mkdir("/theirs".into())];
    for (name, ops) in [("large", change(kind, folders)), ("small", small.to_vec())] {
        store.fork(name);
        save(store, name, &ops);
    }
    let call = |method: &str, fields: &[(&str, &str)]| {
        let service = store.open();
        let fields = fields.iter().map(|(k, v)| (*k, SdkValue::text(*v)));
        let count = counted(store, &service, || {
            service.call(method, fields.collect()).unwrap();
        });
        service.stop();
        count
    };
    let sides = [("branch", "small"), ("with", "large"), ("name", "both")];
    let merge = call("branch.merge", &sides);
    // The large change comes from elsewhere: this service has none of it.
    let service = store.open();
    let mine = service.bind(store.fork("moved"));
    save(store, "moved", &change(kind, folders));
    apply(&mine, &small[0]).unwrap();
    let commit = counted(store, &service, || {
        let done = commit(&mine);
        assert!(matches!(verdict(&done), Verdict::Committed(_)), "{kind}");
    });
    service.unmount(mine);
    service.stop();
    let publish = call("branch.publish", &[("branch", "large")]);
    let trees = ["both", "moved", "large"].map(|name| store.tree(store.branch(name)));
    ([merge, publish, commit], trees)
}

fn stores(folders: usize) -> Vec<TestStore> {
    let seed: Vec<(String, Vec<u8>)> = (0..folders)
        .map(|n| (format!("{}/f", folder(n)), format!("f {n}\n").into_bytes()))
        .collect();
    let seed: Vec<(&str, &[u8])> = (seed.iter())
        .map(|(path, bytes)| (path.as_str(), bytes.as_slice()))
        .collect();
    TestStore::both("merge-stamp", &seed)
}

fn grows_by_windows(kind: &str) {
    let mut trees = Vec::new();
    for (few, many) in stores(30).iter().zip(&stores(300)) {
        let (few, _) = counts(few, kind, 30);
        let (counted, files) = counts(many, kind, 300);
        println!("MERGE_STAMP {:?} {kind}: {few:?} -> {counted:?}", many.kind);
        assert_eq!(files[0], files[1], "{kind}: a merge and a Commit");
        trees.push(files);
        if many.kind == Kind::Postgres {
            for (few, many) in few.into_iter().zip(counted) {
                // One round trip for each folder or file more would be 270 more.
                assert!(many <= few + 27, "{kind}: {few} round trips, then {many}");
            }
        }
    }
    assert!(
        trees.iter().all(|files| *files == trees[0]),
        "{kind}: files"
    );
}

#[test]
fn a_file_added_to_each_folder() {
    grows_by_windows("add");
}

#[test]
fn a_file_edited_in_each_folder() {
    grows_by_windows("edit");
}

#[test]
fn a_file_replaced_in_each_folder() {
    grows_by_windows("replace");
}
