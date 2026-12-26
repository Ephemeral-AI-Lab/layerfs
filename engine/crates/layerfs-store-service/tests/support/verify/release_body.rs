use adversary::{commit, verdict, write, Service, TestStore, Verdict};
use fault_proxy::{Fault, FaultProxy, Window};
use std::net::SocketAddr;
use verify768_tap::{annotate, Reply, Tap};
use verify768x::{alloc, Alloc};
use verify768y::Lost;

const SEED: &[(&str, &[u8])] = &[("/seed", b"seed\n")];

struct Rig {
    store: TestStore,
    proxy: FaultProxy,
    tap: Tap,
    url: String,
}

fn rig(tag: &str) -> Option<Rig> {
    let store = TestStore::postgres(tag, SEED)?;
    let (url, _) = store.postgres.clone().unwrap();
    let (proxy, _) = FaultProxy::start(&url);
    let upstream: SocketAddr = format!("127.0.0.1:{}", proxy.port).parse().unwrap();
    let tap = Tap::start(upstream);
    let url = fault_proxy::proxied_url(&url, tap.port).0;
    Some(Rig {
        store,
        proxy,
        tap,
        url,
    })
}

struct Run {
    window: Window,
    taps: Vec<Vec<Reply>>,
    unmount: Result<(), String>,
    before: Alloc,
    after_unmount: Alloc,
    same_service: String,
}

fn committed(workspace: &layerfs_store_service::store::BoundWorkspace, what: &str) {
    let answer = verdict(&commit(workspace));
    assert!(
        matches!(answer, Verdict::Committed(_)),
        "{what}: {answer:?}"
    );
}

/// One faulted (or clean) run on Branches `{name}-0` and `{name}-1`.
fn run(rig: &Rig, lost: &mut Lost, name: &str, reverse: bool, target: Option<(u64, Fault)>) -> Run {
    let store = &rig.store;
    let label = format!("{name} reverse={reverse} target={target:?}");
    let b0 = store.fork(&format!("{name}-0"));
    let b1 = store.fork(&format!("{name}-1"));
    let selection = store.with_lock_timeout(&store.selection_via(&rig.url), 5_000);
    let service = Service::open(store, selection);
    let w0 = service.bind(b0);
    let w1 = service.bind(b1);
    write(&w0, "/zero", format!("{name} zero\n").as_bytes());
    committed(&w0, &label);
    write(&w1, "/one", format!("{name} one\n").as_bytes());
    committed(&w1, &label);
    let (first, second) = if reverse { (w1, w0) } else { (w0, w1) };
    service.unmount(first);
    let before = alloc(store);
    rig.tap.arm();
    rig.proxy.arm(target);
    let unmount = service.try_unmount(second);
    let window = rig.proxy.disarm();
    let taps = rig.tap.disarm();
    let after_unmount = alloc(store);
    // The released handle kept the last ordinals below the counter: a
    // rewind moves it back to the last stored value, never further.
    assert!(
        after_unmount.next_ordinal == before.next_ordinal
            || after_unmount.next_ordinal == before.last_ordinal + 1,
        "{label}: counter {before:?} -> {after_unmount:?}"
    );
    lost.check(store, &format!("{label}: after the unmount"));
    // The same service: a new Workspace's Commit.
    let b2 = store.fork(&format!("{name}-2"));
    let same_service = match service.try_bind(b2) {
        Err(error) => format!(
            "bind refused: {}",
            error.chars().take(120).collect::<String>()
        ),
        Ok(w2) => {
            write(&w2, "/two", format!("{name} two\n").as_bytes());
            let answer = verdict(&commit(&w2));
            lost.check(store, &format!("{label}: after the same service's Commit"));
            let _ = service.try_unmount(w2);
            match answer {
                Verdict::Committed(_) => "committed".to_owned(),
                other => format!("{other:?}").chars().take(160).collect(),
            }
        }
    };
    let counter_before_close = alloc(store).next_ordinal;
    let Service { service, owner } = service;
    let closed = service.close();
    let _ = owner.stop();
    let after_close = alloc(store);
    if target.is_some() && !same_service.starts_with("committed") {
        assert_eq!(
            after_close.next_ordinal, counter_before_close,
            "{label}: the faulted service released again at its close ({closed:?})"
        );
    }
    let (lost_ord, _) = lost.closed_point(store, &format!("{label}: faulted service gone"));
    // A fresh service lands Commits on all three Branches; no lost id used.
    let fresh = store.open();
    for (branch, path) in [
        (b0, "/fresh0"),
        (b1, "/fresh1"),
        (store.fork(&format!("{name}-3")), "/fresh3"),
    ] {
        let workspace = fresh.bind(branch);
        write(&workspace, path, format!("{name} {path}\n").as_bytes());
        committed(&workspace, &format!("{label}: fresh {path}"));
        fresh.unmount(workspace);
    }
    fresh.service.close().unwrap();
    fresh.owner.stop().unwrap();
    lost.closed_point(store, &format!("{label}: after the fresh Commits"));
    let tree0 = store.tree(b0);
    let tree1 = store.tree(b1);
    for (tree, own) in [(&tree0, "/zero"), (&tree1, "/one")] {
        assert!(
            tree.contains_key(own) && tree.contains_key("/seed"),
            "{label}: {tree:?}"
        );
    }
    assert!(tree0.contains_key("/fresh0") && tree1.contains_key("/fresh1"));
    println!(
        "Y_RELEASE_RUN {{\"label\":\"{label}\",\"fired\":\"{:?}\",\"unmount\":\"{}\",\"rewound\":{},\"same_service\":\"{}\",\"close\":\"{}\",\"lost_ordinals_total\":{lost_ord}}}",
        window.fired.as_ref().map(|f| (f.at, f.kind, f.killed)),
        format!("{unmount:?}").chars().take(100).collect::<String>().replace('"', "'"),
        after_unmount.next_ordinal != before.next_ordinal,
        same_service.replace('"', "'"),
        format!("{closed:?}").chars().take(80).collect::<String>().replace('"', "'"),
    );
    Run {
        window,
        taps,
        unmount,
        before,
        after_unmount,
        same_service,
    }
}

/// The release transaction's window positions in a clean flight: the
/// writer transaction whose requests run the publication statement, or the
/// one message that returns the ordinals alone, with the prepare of its
/// statement. That message ends in a `COMMIT` that reads its attempt token.
fn release_positions(run: &Run) -> Vec<u64> {
    let annotated = annotate(&run.window, &run.taps);
    let mut dump = String::new();
    let mut found: Vec<u64> = Vec::new();
    let mut current: Vec<(u64, usize)> = Vec::new();
    let mut publishes = false;
    let mut connection = None;
    for (n, (conn, reply)) in annotated.iter().enumerate() {
        dump.push_str(&format!("{n} c{conn} {} {}\n", reply.kind, reply.sql));
        let upper = reply.sql.to_ascii_uppercase();
        let gives_back = reply.sql.contains("store_policy SET next_ordinal");
        if (upper.starts_with("BEGIN") || gives_back)
            && current.iter().all(|(_, c)| c != conn)
            && connection.is_none()
        {
            connection = Some(*conn);
            current.clear();
            publishes = false;
        }
        if connection != Some(*conn) {
            continue;
        }
        current.push((n as u64, *conn));
        let rows = ["inode_value_block", "WITH RECURSIVE src"];
        if gives_back || rows.iter().any(|text| reply.sql.contains(text)) {
            publishes = true;
        }
        let ends = reply.kind == 'Z'
            && (upper.trim_end().ends_with("COMMIT")
                || upper.trim_end().ends_with("ROLLBACK")
                || upper.starts_with("SELECT CURRENT_SETTING('LAYERFS.ATTEMPT'"));
        if ends {
            if publishes && found.is_empty() {
                found = current.iter().map(|(n, _)| *n).collect();
            }
            connection = None;
            current.clear();
        }
    }
    println!("RELEASE_FLIGHT\n{dump}");
    assert!(
        !found.is_empty(),
        "no release transaction in the clean flight"
    );
    found
}

fn sweep(tag: &str, reverse: bool, fault: Fault) {
    let Some(rig) = rig(tag) else { return };
    let _slot = verify768::sweep_slot();
    let mut lost = Lost::default();
    lost.closed_point(&rig.store, "init");
    let clean = run(&rig, &mut lost, "clean", reverse, None);
    assert!(clean.unmount.is_ok(), "{:?}", clean.unmount);
    assert_eq!(
        clean.after_unmount.next_ordinal,
        clean.before.last_ordinal + 1,
        "the clean release rewinds to the last stored value"
    );
    assert_eq!(clean.same_service, "committed");
    let positions = release_positions(&clean);
    println!("RELEASE_TX {positions:?}");
    let mut classes = std::collections::BTreeMap::<String, u64>::new();
    for n in &positions {
        let outcome = run(
            &rig,
            &mut lost,
            &format!("n{n}"),
            reverse,
            Some((*n, fault)),
        );
        assert!(outcome.window.fired.is_some(), "n{n}: the fault fired");
        let class = format!(
            "rewound={} unmount_ok={} same={}",
            outcome.after_unmount.next_ordinal != outcome.before.next_ordinal,
            outcome.unmount.is_ok(),
            outcome.same_service.split(['(', ':']).next().unwrap_or("")
        );
        *classes.entry(class).or_default() += 1;
    }
    println!(
        "RELEASE_SUMMARY {{\"tag\":\"{tag}\",\"positions\":{},\"classes\":\"{classes:?}\"}}",
        positions.len()
    );
    let store = &rig.store;
    assert!(
        store.no_open_transaction(),
        "a backend left in a transaction"
    );
    let amcheck = verify768::amcheck(store);
    assert!(amcheck.is_empty(), "amcheck: {amcheck:#?}");
    let duplicates = verify768::duplicate_allocations(store);
    assert!(duplicates.is_empty(), "allocations: {duplicates:#?}");
}
