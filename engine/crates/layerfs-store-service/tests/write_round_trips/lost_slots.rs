//! A file call that loses its PostgreSQL connection before its Commit gives
//! its call slot back. The connection is dropped at each step
//! (`fault_proxy::steps`) of a call that never commits (its last change is
//! refused), each time on a fresh service with one call slot: the next write
//! must find the slot free. NOT_RUN without `LAYERFS_TEST_POSTGRES_URL`.
use crate::adversary::{Service, TestStore};
use crate::fault_proxy::{assert_reached, steps, this_turn, Fault, FaultProxy};
use crate::rt::{self, t};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_store_service::{Owner, OwnerConfig, StoreService};
use std::collections::BTreeMap;

fn apply(service: &Service, branch: &str, changes: Vec<SdkValue>) -> Result<SdkValue, SdkRefusal> {
    let fields = vec![("branch", t(branch)), ("changes", SdkValue::List(changes))];
    service.call("file.apply", fields)
}

fn write(path: &str) -> SdkValue {
    SdkValue::map([
        ("op", t("write")),
        ("path", t(path)),
        ("bytes", SdkValue::Bytes(b"new\n".to_vec())),
    ])
}

/// A write, then an edit of a path that is not there.
fn never_commits(service: &Service) -> SdkRefusal {
    let edit = SdkValue::map([
        ("op", t("edit")),
        ("path", t("/dir/missing")),
        ("oldText", t("a")),
        ("newText", t("b")),
    ]);
    apply(service, "work", vec![write("/dir/new"), edit]).expect_err("the edit is refused")
}

#[test]
fn postgresql_calls_that_lose_their_connection_give_their_slots_back() {
    let _turn = rt::postgresql_turn();
    let seed: &[(&str, &[u8])] = &[("/dir/inner", b"inner\n")];
    let Some(store) = TestStore::postgres("lostslots", seed) else {
        return;
    };
    // `next` takes the next writes, so each armed call meets the same tree
    store.fork("work");
    store.fork("next");
    let (url, _) = store.postgres.clone().unwrap();
    let (proxy, proxied) = FaultProxy::start(&url);
    let one_slot = |n: usize| {
        let Service { service, owner } = Service::open(&store, store.selection_via(&proxied));
        owner.stop().unwrap();
        let owner = Owner::start(
            &store.dir.join(format!("slot-{n}.sqlite")),
            layerfs_overlay::ProfileConfig::default(),
            OwnerConfig { namespaces: 1 },
        )
        .unwrap();
        let service = StoreService::new(service.opened, &owner);
        Service { service, owner }
    };
    let service = one_slot(0);
    proxy.arm(None);
    let clean = never_commits(&service);
    let window = proxy.disarm();
    assert_eq!(clean.code, "NoSuchPath", "{clean:?}");
    service.stop();
    // By the armed call's code, change index and what the next write answers.
    let mut answers = BTreeMap::<(String, Option<i64>, String), Vec<u64>>::new();
    for n in this_turn("lost-slots", steps(&window.log, Fault::Drop)) {
        let service = one_slot(n as usize + 1);
        proxy.arm(Some((n, Fault::Drop)));
        let refusal = never_commits(&service);
        let faulted = proxy.disarm();
        assert!(faulted.fired.is_some(), "n{n}: the fault fired");
        assert_reached(&window.log, &faulted.log, n, &format!("n{n}"));
        assert_ne!(
            refusal.code, "Unknown",
            "n{n}: the call never reached its Commit: {refusal:?}"
        );
        let next = match apply(&service, "next", vec![write(&format!("/dir/next{n}"))]) {
            Ok(answer) => answer.get_text("kind").unwrap_or_default().to_owned(),
            Err(refusal) => format!("{} {:.60}", refusal.code, refusal.message),
        };
        assert!(
            !next.contains("capacity"),
            "n{n}: {refusal:?} kept its slot: the next write is {next}"
        );
        let key = (refusal.code, refusal.detail.get_int("index"), next);
        answers.entry(key).or_default().push(n);
        service.abandon();
    }
    // A write that commits and loses the reply to its publication, the last
    // message beside the mount rows' connection: it may have landed.
    let service = one_slot(window.seen as usize + 1);
    apply(&service, "next", vec![write("/dir/warm")]).unwrap();
    proxy.arm(None);
    apply(&service, "next", vec![write("/dir/clean")]).unwrap();
    let commits = proxy.disarm();
    let mounts = commits.log[0].0;
    let published = commits.log.iter().rposition(|sent| sent.0 != mounts);
    proxy.arm(Some((published.unwrap() as u64, Fault::Drop)));
    let lost = apply(&service, "next", vec![write("/dir/lost")]).unwrap_err();
    assert!(proxy.disarm().fired.is_some(), "the fault fired");
    assert_eq!(lost.code, "Unknown", "{lost:?}");
    service.abandon();
    println!("LOST_SLOTS K={} {answers:?}", window.seen);
}
