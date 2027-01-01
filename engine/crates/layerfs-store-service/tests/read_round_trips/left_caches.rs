//! What one SDK read leaves to the next on the same open Store (#412): the
//! control reader hands a finished call's caches to the call after it, which
//! then runs fewer statements and answers the same. A call that met a
//! failure leaves nothing, and its refusal repeats. On SQLite, and on
//! PostgreSQL (NOT_RUN without `LAYERFS_TEST_POSTGRES_URL`).
use crate::level_refusals::{content_root, remove_location};
use crate::rt;

use layerfs_protocol::sdk::SdkValue;
use rt::{path_arg as path, t, Opened, Store};

/// `file.list` of the folder `at`, and the statements it ran.
fn list(opened: &Opened, at: &str) -> (Result<SdkValue, String>, u64) {
    let before = opened.work();
    let reply = opened.call("file.list", vec![("branch", t("main")), path(at)]);
    let work = rt::since(&opened.work(), &before);
    (reply, rt::total(&work).statements)
}

fn check(mut store: Store) {
    let source = store.dir.join("source");
    for n in 0..20 {
        let folder = source.join(format!("dirs/d{n:02}"));
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join(format!("f{n:02}")), b"x").unwrap();
    }
    store.init(&source, &mut |_, _| {});
    remove_location(&store, content_root(&store, "/dirs/d07"));

    let opened = store.open("left");
    let (first, cold) = list(&opened, "/dirs/d06");
    let first = first.unwrap();
    let (second, left) = list(&opened, "/dirs/d06");
    assert_eq!(second.unwrap(), first);
    assert!(left < cold, "{cold} statements, then {left}");
    let (third, again) = list(&opened, "/dirs/d06");
    assert_eq!((third.unwrap(), again), (first.clone(), left));

    // The folder's page is gone: the call refuses, and leaves nothing.
    let refused = list(&opened, "/dirs/d07").0.expect_err("a damaged folder");
    let (after, alone) = list(&opened, "/dirs/d06");
    assert_eq!(after.unwrap(), first);
    assert!(
        alone > left,
        "{alone} statements after a failure, not {left}"
    );
    assert_eq!(list(&opened, "/dirs/d06").1, left);
    assert_eq!(list(&opened, "/dirs/d07").0, Err(refused));
    opened.stop();
}

#[test]
fn sqlite_a_call_leaves_its_caches_to_the_next() {
    check(Store::sqlite("left-caches-sqlite"));
}

#[test]
fn postgresql_a_call_leaves_its_caches_to_the_next() {
    let _turn = rt::postgresql_turn();
    if let Some(store) = Store::postgresql("left_caches") {
        check(store);
    }
}
