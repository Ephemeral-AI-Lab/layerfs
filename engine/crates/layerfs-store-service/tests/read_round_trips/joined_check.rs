//! The check of a held PostgreSQL read service brings what the call after
//! it reads first (`StoreService::postgres_session_current`): one round trip
//! for both, and the answer the call gives on its own. A reply that no call
//! took is gone at the next check. NOT_RUN without
//! `LAYERFS_TEST_POSTGRES_URL`.
use crate::rt;

use layerfs_persistence::{PostgresSelection, SqlWork, StoreSelection};
use layerfs_protocol::sdk::{SdkCall, SdkValue};
use layerfs_store_service::{families, StoreService};
use rt::{t, Store};

fn stat(branch: &str) -> SdkCall {
    SdkCall {
        method: "file.stat".into(),
        args: SdkValue::map([
            ("project", t(rt::PROJECT)),
            ("branch", t(branch)),
            ("path", t("/small.txt")),
        ]),
    }
}

/// The session's check, told of `next`, then `call`: its outcome, and the
/// work of both.
fn held(service: &StoreService, next: Option<&SdkCall>, call: &SdkCall) -> (String, SqlWork) {
    // A read service has one session, the control reader's.
    let work = || {
        let session = service.opened.session_diagnostics(Some(0));
        session.unwrap().unwrap()
    };
    let before = work();
    let next = next.map(|call| (call.method.as_str(), &call.args));
    assert_eq!(service.postgres_session_current(next), Some(true));
    let outcome = families::call(service, call);
    (format!("{outcome:?}"), work().since(&before))
}

#[test]
fn a_check_brings_what_the_next_read_asks_first() {
    let _turn = rt::postgresql_turn();
    let Some(mut store) = Store::postgresql("joined_check") else {
        println!("NOT_RUN: no PostgreSQL test server");
        return;
    };
    let source = store.dir.join("source");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(source.join("small.txt"), b"small\n").unwrap();
    store.init(&source, &mut |_, _| {});
    let opened = store.open("joined");
    rt::fork_work(&opened);
    let StoreSelection::Postgres(selection) = store.selection() else {
        panic!("a PostgreSQL Store");
    };
    let service =
        StoreService::open_postgres_read_only(&selection, rt::BINDING, rt::CURSOR, None).unwrap();

    // The first call prepares its statements, so nothing travels with its
    // check.
    let work = stat(rt::BRANCH);
    let (first, _) = held(&service, Some(&work), &work);
    let (alone, apart) = held(&service, None, &work);
    let (joined, once) = held(&service, Some(&work), &work);
    assert_eq!((&alone, &joined), (&first, &first));
    assert_eq!((apart.round_trips, once.round_trips), (2, 1));
    assert_eq!((apart.statements, once.statements), (1, 1));

    // The reply of a check that no call followed is gone at the next one.
    let next = Some((work.method.as_str(), &work.args));
    assert_eq!(service.postgres_session_current(next), Some(true));
    let write = vec![
        ("branch", t(rt::BRANCH)),
        ("path", t("/small.txt")),
        ("content", t("another length\n")),
    ];
    opened.call("file.write", write).unwrap();
    let (changed, _) = held(&service, None, &work);
    assert_ne!(changed, first);
    assert_eq!(held(&service, Some(&work), &work).0, changed);

    // A call that reads something else does not take it, and a refusal is
    // the call's own.
    for other in [stat("main"), stat("ghost")] {
        let alone = held(&service, None, &other).0;
        assert_eq!(held(&service, Some(&work), &other).0, alone);
        assert_eq!(held(&service, Some(&other), &other).0, alone);
    }
    drop(service);

    // A service opened for a call brings what the call reads first in its
    // open's check, and the statements of its reads prepared.
    fn opened_for(selection: &PostgresSelection, next: Option<&SdkCall>) -> StoreService {
        let next = next.map(|call| (call.method.as_str(), &call.args));
        StoreService::open_postgres_read_only(selection, rt::BINDING, rt::CURSOR, next).unwrap()
    }
    let first = |service: &StoreService, call: &SdkCall| {
        let outcome = format!("{:?}", families::call(service, call));
        let work = service.opened.session_diagnostics(Some(0));
        (outcome, work.unwrap().unwrap())
    };
    let (alone, apart) = first(&opened_for(&selection, None), &work);
    let (told, once) = first(&opened_for(&selection, Some(&work)), &work);
    assert_eq!((&alone, &told), (&changed, &changed));
    assert_eq!((apart.round_trips, once.round_trips), (16, 9));
    for other in [stat("main"), stat("ghost")] {
        let alone = first(&opened_for(&selection, None), &other).0;
        assert_eq!(first(&opened_for(&selection, Some(&work)), &other).0, alone);
        assert_eq!(
            first(&opened_for(&selection, Some(&other)), &other).0,
            alone
        );
    }
    opened.stop();
}

/// A call that reads Branches or Commits finds its project read by the check,
/// and one that reads files its context: each asks for that first, so it takes
/// one round trip less than after a check that brought nothing. Those of the
/// first kind are pinned.
#[test]
fn a_call_on_branches_or_commits_finds_its_project_read() {
    let _turn = rt::postgresql_turn();
    let Some(mut store) = Store::postgresql("joined_project") else {
        println!("NOT_RUN: no PostgreSQL test server");
        return;
    };
    let source = store.dir.join("source");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(source.join("small.txt"), b"small\n").unwrap();
    store.init(&source, &mut |_, _| {});
    let opened = store.open("joined");
    rt::fork_work(&opened);
    let write = vec![
        ("branch", t(rt::BRANCH)),
        ("path", t("/small.txt")),
        ("content", t("another length\n")),
    ];
    opened.call("file.write", write).unwrap();
    let listed = opened.call("branch.list", vec![("name", t(rt::BRANCH))]);
    let listed = listed.unwrap();
    let Some(SdkValue::List(rows)) = listed.get("items") else {
        panic!("a list: {listed:?}");
    };
    let commit = rows[0].get_text("commit").unwrap().to_owned();
    let StoreSelection::Postgres(selection) = store.selection() else {
        panic!("a PostgreSQL Store");
    };
    let branch = || ("branch", t(rt::BRANCH));
    let path = || ("path", t("/small.txt"));
    opened.call("branch.publish", vec![branch()]).unwrap();
    let service =
        StoreService::open_postgres_read_only(&selection, rt::BINDING, rt::CURSOR, None).unwrap();
    // (method, arguments, round trips): the project and the Branch in one, a
    // page and its roots, the Branch and its window, main's window, the prefix,
    // the Commit and its Branch's name
    let calls = [
        ("branch.list", vec![("name", t(rt::BRANCH))], Some(1)),
        ("branch.list", vec![("name", t("ghost"))], Some(1)),
        ("branch.list", vec![("name", t("main"))], Some(3)),
        ("branch.list", vec![], Some(3)),
        ("commit.list", vec![branch()], Some(3)),
        ("commit.list", vec![("branch", t("main"))], Some(2)),
        ("commit.get", vec![("commit", t(&commit[..12]))], Some(4)),
        ("commit.get", vec![("commit", t(&commit))], Some(3)),
        ("commit.diff", vec![("ref", t(rt::BRANCH))], None),
        ("file.history", vec![branch(), path()], None),
        ("file.read", vec![branch(), path()], None),
        ("file.list", vec![branch()], None),
        ("file.glob", vec![branch(), ("pattern", t("*.txt"))], None),
        ("file.grep", vec![branch(), ("pattern", t("length"))], None),
        ("file.blame", vec![branch(), path()], None),
    ];
    for (method, mut args, trips) in calls {
        args.push(("project", t(rt::PROJECT)));
        let method = method.to_owned();
        let args = args
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value));
        let args = SdkValue::Map(args.collect());
        let call = SdkCall { method, args };
        // The first one prepares its statements and fills the caches.
        let (first, _) = held(&service, Some(&call), &call);
        assert!(first.starts_with("Ok"), "{call:?}: {first}");
        let (alone, apart) = held(&service, None, &call);
        let (joined, once) = held(&service, Some(&call), &call);
        assert_eq!((&alone, &joined), (&first, &first), "{call:?}");
        assert_eq!(apart.round_trips, once.round_trips + 1, "{call:?}");
        if let Some(trips) = trips {
            assert_eq!(once.round_trips, trips, "{call:?}");
        }
    }
    drop(service);
    opened.stop();
}
