//! A `branch.merge` or a `branch.publish` holds one row that refuses every
//! removal in its project. A file call holds one that refuses its Branch's
//! removal. A Branch removal has only its marker. When PostgreSQL's connection
//! is lost while that row is written or deleted, it goes with the call: the
//! next removal is not refused. The row stays only where the clean-up loses
//! its connection too. (A file call's lost registration is in `lost_slots`.)
//! NOT_RUN without `LAYERFS_TEST_POSTGRES_URL`.
use crate::adversary::{Service, TestStore};
use crate::fault_proxy::{assert_reached, Fault, FaultProxy};
use crate::rt::{self, t};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};

type Answer = Result<SdkValue, SdkRefusal>;

/// Merges the same two Branches into a new one, `name`.
fn merge(service: &Service, name: &str) -> Answer {
    let fields = vec![
        ("branch", t("left")),
        ("with", t("right")),
        ("name", t(name)),
    ];
    service.call("branch.merge", fields)
}

fn publish(service: &Service, name: &str) -> Answer {
    service.call("branch.publish", vec![("branch", t(name))])
}

fn remove(service: &Service, name: &str) -> Answer {
    service.call("branch.remove", vec![("branch", t(name))])
}

/// Count the writer only. The project and Branch names use the control reader.
/// Prime the statement cache on another Branch on this same open.
#[test]
fn removing_a_branch_uses_one_writer_transaction() {
    let _turn = rt::postgresql_turn();
    let mut costs = Vec::new();
    for store in TestStore::both("remove_cost", &[("/one", b"one")]) {
        store.fork("first");
        store.fork("second");
        let service = store.open();
        remove(&service, "first").unwrap();
        let writer = || {
            service
                .service
                .opened
                .session_diagnostics(None)
                .unwrap()
                .unwrap()
        };
        let before = writer();
        remove(&service, "second").unwrap();
        let work = writer().since(&before);
        println!("{:?} removal writer {}", store.kind, rt::work_json(&work));
        costs.push(work);
        service.stop();
    }
    for work in costs {
        assert_eq!(work.transactions, 1);
        assert!(work.round_trips <= 12);
    }
}

/// A new Branch `name` of main that writes `path`.
fn changed(service: &Service, name: &str, path: &str) {
    service
        .call("branch.fork", vec![("name", t(name))])
        .unwrap();
    let fields = vec![("branch", t(name)), ("path", t(path)), ("content", t(name))];
    service.call("file.write", fields).unwrap();
}

/// `branch.remove` of a new Branch nothing uses: `Ok`, or the refusal's code.
fn remove_free(service: &Service, name: &str) -> String {
    service
        .call("branch.fork", vec![("name", t(name))])
        .unwrap();
    code(remove(service, name))
}

/// Two Store opens compete for the same Branch. The winner marks it once,
/// and the other sees an absent Branch, including at the marker recheck.
#[test]
fn competing_removes_have_one_winner_and_one_missing_branch() {
    let _turn = rt::postgresql_turn();
    for store in TestStore::both("remove_race", &[("/one", b"one")]) {
        store.fork("work");
        let left = store.open();
        let right = store.open();
        let start = std::sync::Barrier::new(2);
        let mut answers = std::thread::scope(|scope| {
            let a = scope.spawn(|| {
                start.wait();
                code(remove(&left, "work"))
            });
            start.wait();
            let b = code(remove(&right, "work"));
            [a.join().unwrap(), b]
        });
        answers.sort();
        assert_eq!(answers, ["NoSuchBranch", "Ok"]);
        left.stop();
        right.stop();
    }
}

fn code(answer: Answer) -> String {
    answer.map_or_else(|refusal| refusal.code, |_| "Ok".to_owned())
}

/// Counts the deletes of the row and ends the connection that sends one,
/// before it commits, the first `$TIMES` times.
const LOSE_DELETES: &str = "
    DROP TRIGGER IF EXISTS lose ON gc_intent;
    DROP SEQUENCE IF EXISTS deletes;
    CREATE SEQUENCE deletes;
    CREATE OR REPLACE FUNCTION lose() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
        IF nextval(TG_ARGV[0]) <= TG_ARGV[1]::int THEN
            PERFORM pg_terminate_backend(pg_backend_pid());
        END IF;
        RETURN OLD;
    END $$;
    CREATE TRIGGER lose BEFORE DELETE ON gc_intent
        FOR EACH ROW WHEN (OLD.kind = '$KIND')
        EXECUTE FUNCTION lose('$SCHEMA.deletes', $TIMES);";

/// Arms [`LOSE_DELETES`] for the rows of `kind`.
fn lose_deletes(store: &TestStore, kind: &str, times: i32) {
    let (_, schema) = store.postgres.clone().unwrap();
    let lose = LOSE_DELETES
        .replace("$KIND", kind)
        .replace("$SCHEMA", &schema)
        .replace("$TIMES", &times.to_string());
    store.admin().batch_execute(&lose).unwrap();
}

/// How many deletes were sent since [`lose_deletes`].
fn deletes(store: &TestStore) -> i64 {
    let sent = "SELECT CASE WHEN is_called THEN last_value ELSE 0 END FROM deletes";
    store.admin().query_one(sent, &[]).unwrap().get(0)
}

/// A file call's own answer stands, a landed change or a refusal, whatever
/// becomes of its row. Two deletes are sent at most.
#[test]
fn postgresql_a_file_call_that_loses_its_last_connection_does_not_hold_its_branch() {
    let _turn = rt::postgresql_turn();
    let Some(store) = TestStore::postgres("lostend", &[("/dir/inner", b"inner\n")]) else {
        return;
    };
    let direct = store.open();
    for (name, path, answer, times, removed) in [
        ("landed", "/dir/new", "Ok", 1, "Ok"),
        ("refused", "/dir/inner/new", "NotDirectory", 1, "Ok"),
        // Neither delete landed. The surviving live label still blocks removal.
        ("twice", "/dir/new", "Ok", 2, "MountsActive"),
    ] {
        let branch = store.fork(name);
        lose_deletes(&store, "mount", times);
        let service = store.open();
        let fields = vec![
            ("branch", t(name)),
            ("path", t(path)),
            ("content", t("new")),
        ];
        assert_eq!(code(service.call("file.write", fields)), answer, "{name}");
        service.abandon();
        let ended = (deletes(&store), code(remove(&direct, name)));
        assert_eq!(ended, (2, removed.to_owned()), "{name}");
        if times == 2 {
            // A private file call has no Sandbox. With keys gone and
            // abandonment confirmed, the operator can release that one ID.
            let history = direct.service.store.history();
            let rows = history
                .gc_intents(layerfs_history::GcScopeKind::Branch, branch.as_slice())
                .unwrap();
            assert_eq!(rows.len(), 1);
            assert!(!layerfs_history::MountHolderView::of(&rows[0]).legacy());
            assert!(history.gc_drop_holder(&rows[0], true).unwrap());
            remove(&direct, name).unwrap();
        }
    }
    direct.stop();
}

#[test]
fn postgresql_a_removal_that_loses_its_connection_does_not_hold_its_branch() {
    let _turn = rt::postgresql_turn();
    let Some(store) = TestStore::postgres("lostremove", &[("/one", b"one")]) else {
        return;
    };
    let (url, _) = store.postgres.as_ref().unwrap();
    let (proxy, proxied) = FaultProxy::start(url);
    let direct = store.open();
    let run = |name: &str, fault| {
        store.fork(name);
        let service = Service::open(&store, store.selection_via(&proxied));
        proxy.arm(fault);
        let answer = remove(&service, name);
        let window = proxy.disarm();
        service.abandon();
        (answer, window.log)
    };
    let (clean, log) = run("clean", None);
    clean.unwrap();
    let mut replies = log.iter().enumerate().rev().filter(|(_, (_, c))| *c == 'Z');
    let commit = replies.next().unwrap().0 as u64;
    let marker = replies.next().unwrap().0 as u64;
    for (name, step) in [("before", marker), ("after", commit)] {
        let (answer, faulted) = run(name, Some((step, Fault::Drop)));
        assert_reached(&log, &faulted, step, name);
        let refusal = answer.unwrap_err();
        let rows: i64 = store
            .admin()
            .query_one("SELECT count(*) FROM gc_intent WHERE kind='removal'", &[])
            .unwrap()
            .get(0);
        assert_eq!(rows, 0);
        if step == commit {
            assert_eq!(refusal.code, "Unknown", "{refusal:?}");
            let detail = refusal.detail;
            assert_eq!(detail.get("entity").unwrap().get_text("name"), Some(name));
            assert!(matches!(detail.get("op"), Some(SdkValue::Null)));
            assert!(matches!(detail.get("phase"), Some(SdkValue::Null)));
            assert_eq!(code(remove(&direct, name)), "NoSuchBranch");
        } else {
            remove(&direct, name).expect("the uncommitted marker rolled back");
        }
    }
    direct
        .call("project.hide_path", vec![("path", t("/none"))])
        .unwrap();
    direct.stop();
}

#[test]
fn postgresql_a_merge_that_loses_its_connection_does_not_hold_the_project() {
    does_not_hold_the_project("merge", merge);
}

#[test]
fn postgresql_a_publish_that_loses_its_connection_does_not_hold_the_project() {
    does_not_hold_the_project("publish", publish);
}

/// The reply to the row's registration is lost, or the connection that
/// deletes it. Only where the second try is lost too does the row stay, live.
fn does_not_hold_the_project(kind: &str, call: fn(&Service, &str) -> Answer) {
    let _turn = rt::postgresql_turn();
    let Some(store) = TestStore::postgres("lostmerge", &[("/dir/inner", b"inner\n")]) else {
        return;
    };
    let (url, _) = store.postgres.clone().unwrap();
    let (proxy, proxied) = FaultProxy::start(&url);
    let direct = store.open();
    changed(&direct, "left", "/left");
    changed(&direct, "right", "/right");
    let run = |label: &str, fault, times| {
        lose_deletes(&store, "merge", times);
        let name = format!("{kind}-{label}");
        if kind != "merge" {
            changed(&direct, &name, "/changed");
        }
        let service = Service::open(&store, store.selection_via(&proxied));
        proxy.arm(fault);
        let answer = code(call(&service, &name));
        let window = proxy.disarm();
        service.abandon();
        let deletes = deletes(&store);
        let removed = remove_free(&direct, &format!("free-{name}"));
        ((answer, deletes, removed), window.log)
    };
    let ended =
        |answer: &str, deletes, removed: &str| (answer.to_owned(), deletes, removed.to_owned());
    let (free, held) = ("Ok", "Busy");
    let (clean, log) = run("clean", None, 0);
    assert_eq!(clean, ended("Ok", 1, free));
    let kinds: String = log.iter().map(|(_, kind)| *kind).collect();
    // Drop ReadyForQuery after registration's DataRow and two CommandComplete
    // replies. PostgreSQL 18 reports the restored search_path (ParameterStatus)
    // before ReadyForQuery. Keep the original wire index, including that reply.
    let registered = ["DCCZ", "DCCSZ"]
        .into_iter()
        .filter_map(|tail| kinds.find(tail).map(|i| i + tail.len() - 1))
        .min()
        .unwrap_or_else(|| panic!("{kind}: missing registration reply in {kinds}"))
        as u64;
    let (lost, faulted) = run("registered", Some((registered, Fault::Drop)), 0);
    assert_reached(&log, &faulted, registered, kind);
    assert_eq!(lost, ended("Unknown", 1, "Ok"), "registered, then deleted");
    let (lost, _) = run("once", None, 1);
    assert_eq!(lost, ended("Unknown", 2, free), "the second delete stands");
    let (lost, _) = run("twice", None, 2);
    assert_eq!(lost, ended("Unknown", 2, held), "nothing is tried again");
    direct.stop();
}
