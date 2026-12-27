//! A `branch.merge` or a `branch.publish` holds one row that refuses every
//! removal in its project. When PostgreSQL's connection is lost while that
//! row is written or deleted, it goes with the call: a Branch the call never
//! touched can be removed as soon as it has answered. NOT_RUN without
//! `LAYERFS_TEST_POSTGRES_URL`.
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
    code(service.call("branch.remove", vec![("branch", t(name))]))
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
        FOR EACH ROW WHEN (OLD.kind = 'merge')
        EXECUTE FUNCTION lose('$SCHEMA.deletes', $TIMES);";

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
    let (url, schema) = store.postgres.clone().unwrap();
    let (proxy, proxied) = FaultProxy::start(&url);
    let direct = store.open();
    changed(&direct, "left", "/left");
    changed(&direct, "right", "/right");
    let run = |label: &str, fault, times: &str| {
        let lose = LOSE_DELETES
            .replace("$SCHEMA", &schema)
            .replace("$TIMES", times);
        store.admin().batch_execute(&lose).unwrap();
        let name = format!("{kind}-{label}");
        if kind == "publish" {
            changed(&direct, &name, "/published");
        }
        let service = Service::open(&store, store.selection_via(&proxied));
        proxy.arm(fault);
        let answer = code(call(&service, &name));
        let window = proxy.disarm();
        service.abandon();
        let deletes = "SELECT CASE WHEN is_called THEN last_value ELSE 0 END FROM deletes";
        let deletes: i64 = store.admin().query_one(deletes, &[]).unwrap().get(0);
        let removed = remove_free(&direct, &format!("free-{name}"));
        ((answer, deletes, removed), window.log)
    };
    let ended =
        |answer: &str, deletes, removed: &str| (answer.to_owned(), deletes, removed.to_owned());
    let (clean, log) = run("clean", None, "0");
    assert_eq!(clean, ended("Ok", 1, "Ok"));
    let kinds: String = log.iter().map(|(_, kind)| *kind).collect();
    let registered = kinds.find("DCCZ").unwrap() as u64 + 3;
    let (lost, faulted) = run("registered", Some((registered, Fault::Drop)), "0");
    assert_reached(&log, &faulted, registered, kind);
    assert_eq!(lost, ended("Unknown", 1, "Ok"), "registered, then deleted");
    let (lost, _) = run("once", None, "1");
    assert_eq!(lost, ended("Unknown", 2, "Ok"), "the second delete stands");
    let (lost, _) = run("twice", None, "2");
    assert_eq!(lost, ended("Unknown", 2, "Busy"), "nothing is tried again");
    direct.stop();
}
