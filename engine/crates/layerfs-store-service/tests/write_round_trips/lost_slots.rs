//! A file call that loses its PostgreSQL connection before its Commit gives
//! its call slot back. The connection is dropped at each step
//! (`fault_proxy::steps`) of a call that never commits (its last change is
//! refused), each time on a fresh service with one call slot: the next write
//! must find the slot free. And a write that loses the reply to its bind or
//! to its publication leaves no hold on its Branch, or keeps it where nothing
//! proves that it can go. NOT_RUN without
//! `LAYERFS_TEST_POSTGRES_URL`.
use crate::adversary::{Service, TestStore};
use crate::fault_proxy::{assert_reached, steps, Fault, FaultProxy, Take};
use crate::rt::{self, t};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_store_service::{Owner, OwnerConfig, StoreService};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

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

/// A service with one call slot, on `store` through `url`.
fn one_slot(store: &TestStore, url: &str) -> Service {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let Service { service, owner } = Service::open(store, store.selection_via(url));
    owner.stop().unwrap();
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let overlay = store.dir.join(format!("slot-{n}"));
    std::fs::create_dir(&overlay).unwrap();
    let owner = Owner::start(
        &overlay.join("overlay.sqlite"),
        layerfs_overlay::ProfileConfig::default(),
        OwnerConfig { namespaces: 1 },
    )
    .unwrap();
    let service = StoreService::new(service.opened, &owner);
    Service { service, owner }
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
    let service = one_slot(&store, &proxied);
    proxy.arm(None);
    let clean = never_commits(&service);
    let window = proxy.disarm();
    assert_eq!(clean.code, "NoSuchPath", "{clean:?}");
    service.stop();
    // By the armed call's code, change index and what the next write answers.
    let mut answers = BTreeMap::<(String, Option<i64>, String), Vec<u64>>::new();
    for n in Take::Whole.of("lost-slots", steps(&window.log, Fault::Drop)) {
        let service = one_slot(&store, &proxied);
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
    let service = one_slot(&store, &proxied);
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

/// `branch.remove` of `branch`: `Ok`, or the refusal's code.
fn remove(service: &Service, branch: &str) -> String {
    match service.call("branch.remove", vec![("branch", t(branch))]) {
        Ok(_) => "Ok".to_owned(),
        Err(refusal) => refusal.code,
    }
}

/// A service that has written before, as a held session has.
fn warm(store: &TestStore, url: &str) -> Service {
    let service = one_slot(store, url);
    apply(&service, "warm", vec![write("/dir/new")]).unwrap();
    service
}

/// A write that loses the reply to its bind or to its publication leaves
/// nothing that counts its Branch as mounted once the call has answered, and
/// gives its slot back: the Branch can be removed on the service that lost
/// the connection, and on another one after that service closed (a host
/// worker closes it after an `Unknown`). The call opens one connection for
/// that, also when all of its connections were lost: a server silent from the
/// second on changes nothing. The hold stays where nothing proves that it can
/// go: that one hears nothing (the answer comes at the connect limit all the
/// same), or a mount lost its bind.
#[test]
fn postgresql_writes_that_lose_their_connection_do_not_hold_their_branch() {
    let _turn = rt::postgresql_turn();
    let seed: &[(&str, &[u8])] = &[("/dir/inner", b"inner\n")];
    let Some(store) = TestStore::postgres("losthold", seed) else {
        return;
    };
    let (url, _) = store.postgres.clone().unwrap();
    let (proxy, proxied) = FaultProxy::start(&url);
    store.fork("warm");
    store.fork("clean");
    warm(&store, &proxied).stop();
    let service = warm(&store, &proxied);
    proxy.arm(None);
    apply(&service, "clean", vec![write("/dir/new")]).unwrap();
    let window = proxy.disarm();
    // The mount intent goes over a connection of its own, first in the log.
    let mounts = window.log[0].0;
    let writer = |(connection, _): &(usize, char)| *connection != mounts;
    let bound = window.log.iter().position(writer).unwrap() - 1;
    let published = window.log.iter().rposition(writer).unwrap();
    let direct = store.open();
    let lose = |service: &Service, proxy: &FaultProxy, n: usize, branch: &str| {
        proxy.arm(Some((n as u64, Fault::Drop)));
        let answer = apply(service, branch, vec![write("/dir/new")]);
        let faulted = proxy.disarm();
        assert_reached(&window.log, &faulted.log, n as u64, branch);
        answer.expect_err("the reply is lost").code
    };
    // The publication's reply is lost, and every connection with it.
    let lose_all = |service: &Service, proxy: &FaultProxy, branch: &str| {
        proxy.arm(Some((published as u64, Fault::Pause)));
        std::thread::scope(|scope| {
            let call = scope.spawn(|| apply(service, branch, vec![write("/dir/new")]));
            assert!(proxy.wait_fired(Duration::from_secs(10)), "{branch}");
            for pid in proxy.pids().into_iter().flatten() {
                proxy.cut(pid);
            }
            proxy.disarm();
            call.join().unwrap().expect_err("the reply is lost").code
        })
    };
    let steps = [(bound, false), (published, false), (published, true)];
    let silent = [0, 1].map(|spared| {
        steps.map(|(n, all)| {
            let (proxy, proxied) = FaultProxy::start(&url);
            let branch = format!("silent{n}{all}{spared}");
            store.fork(&branch);
            let service = warm(&store, &format!("{proxied} connect_timeout=1"));
            proxy.silent(spared);
            (service, proxy, n, all, spared, branch)
        })
    });
    std::thread::scope(|scope| {
        for (service, proxy, n, all, spared, branch) in silent.into_iter().flatten() {
            let (lose, lose_all, direct) = (&lose, &lose_all, &direct);
            scope.spawn(move || {
                let started = Instant::now();
                let answer = match all {
                    true => lose_all(&service, &proxy, &branch),
                    false => lose(&service, &proxy, n, &branch),
                };
                let took = started.elapsed();
                assert_eq!(answer, if n == bound { "Failed" } else { "Unknown" });
                assert!(took < Duration::from_secs(5), "{branch}: {took:?}");
                let held = if spared == 0 { "MountsActive" } else { "Ok" };
                assert_eq!(remove(direct, &branch), held, "{branch}");
                let kept = usize::from(spared == 0 && n == published);
                assert_eq!(service.service.retained(), kept, "{branch}");
                service.abandon();
            });
        }
        for (n, code) in [(bound, "Failed"), (published, "Unknown")] {
            for closes in [false, true] {
                let branch = format!("lost{n}{closes}");
                store.fork(&branch);
                let service = warm(&store, &proxied);
                assert_eq!(lose(&service, &proxy, n, &branch), code);
                if !closes {
                    apply(&service, "clean", vec![write(&format!("/dir/{branch}"))]).unwrap();
                    assert_eq!(remove(&service, &branch), "Ok", "{branch}: on it");
                }
                service.abandon();
                if closes {
                    assert_eq!(remove(&direct, &branch), "Ok", "{branch}: on another");
                }
            }
        }
        // A mount's bind.
        proxy.arm(None);
        let mounted = service.bind(store.branch("clean"));
        let log = proxy.disarm().log;
        let registered = log.iter().rposition(|(c, _)| *c == log[0].0).unwrap();
        service.unmount(mounted);
        let branch = store.fork("mounted");
        proxy.arm(Some((registered as u64, Fault::Drop)));
        assert!(service.try_bind(branch).is_err());
        proxy.disarm();
        assert_eq!(remove(&direct, "mounted"), "MountsActive");
    });
    service.abandon();
    direct.stop();
}

/// A SQLite Store never gives a lost reply's hold up, so `retain` keeps it.
#[test]
fn a_sqlite_store_proves_no_lost_reply() {
    let store = TestStore::sqlite("lostsqlite", &[("/dir/inner", b"inner\n")]);
    let service = store.open();
    let proven = service.service.store.history().gc_release_lost(&[7; 16]);
    assert!(proven.is_err(), "{proven:?}");
    service.stop();
}
