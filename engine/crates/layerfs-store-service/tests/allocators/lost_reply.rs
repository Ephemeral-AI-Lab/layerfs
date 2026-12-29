//! #768 independent verification on PostgreSQL: the Store's allocators
//! after a Commit whose reply is lost. Full samples race and backend-kill
//! boundaries. Load keeps their sweeps. Drop still takes every step
//! (`fault_proxy::steps`, a run's turn of them; every message with
//! `LAYERFS_SWEEP_ALL=1`).
//!
//! Each run Commits a change that takes many inode ordinals (a new directory
//! of 150 small files, past a handle's kept block of 128; 40 on the raced
//! flight) and new pack ids (a 140 KiB file) through a proxy that faults
//! message `N`: the connection dropped (`Drop`) or the backend killed while
//! its replies are held (`HoldKill`). Flights: a warm Commit (the handle's
//! kept id block), the first Commit of a newly opened service (a fresh
//! reservation and the ordinal tail released in the same message), and a
//! raced one (the fallback path). The service is abandoned after the
//! follow-up Commit, so its kept block is leaked, never released.
//!
//! After every run, besides the Branch being old or exactly one Commit on
//! (`adversary::check_attempt`), the allocator never stands behind a stored
//! row: no pack id or inode ordinal at or past `store_policy`'s counters, no
//! two value blocks overlapping, no locator into a missing pack, no object
//! located twice. Every fifth run a direct service Commits another 150-file
//! change, so ids reserved after a rewind are used. At the end the audit
//! and amcheck pass. Needs `LAYERFS_TEST_POSTGRES_URL`; NOT_RUN without it.
use crate::adversary::{
    apply, check_attempt, commit, random_bytes, tree_of, verdict, write, Node, Op, Service,
    TestStore, Verdict,
};
use crate::fault_proxy::{
    assert_reached, flight as text, steps, this_turn, Fault, FaultProxy, Raced,
};
use crate::verify768;

const SEED: &[(&str, &[u8])] = &[("/seed", b"seed\n")];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Flight {
    Warm,
    Cold,
    Raced,
    RaceBoundaries,
}

/// A new directory of `files` small files and one 140 KiB file.
fn change(tag: &str, files: usize) -> Vec<Op> {
    // Each run's own bytes: a file an earlier run saved takes no pack id, and
    // the flight is then another one.
    let seed = tag.bytes().fold(7, |seed: u64, byte| {
        seed.wrapping_mul(0x0100_0000_01b3) ^ u64::from(byte)
    });
    let mut ops = vec![Op::Mkdir(format!("/{tag}"))];
    for n in 0..files {
        ops.push(Op::Write(
            format!("/{tag}/f{n}"),
            format!("{tag} {n}\n").into_bytes(),
        ));
    }
    ops.push(Op::Write(
        format!("/{tag}/big"),
        random_bytes(seed, 140 * 1024),
    ));
    ops
}

/// One run on Branch `name`; returns the messages the window saw and a
/// state label.
fn run(
    store: &TestStore,
    proxy: &FaultProxy,
    proxied: &str,
    name: &str,
    flight: Flight,
    fault: Option<(u64, Fault)>,
) -> (Vec<(usize, char)>, String) {
    let branch = store.fork(name);
    let service = Service::open(
        store,
        store.with_lock_timeout(&store.selection_via(proxied), 5_000),
    );
    let workspace = service.bind(branch);
    let mut old = None;
    if flight != Flight::Cold {
        write(&workspace, "/warm", b"warm\n");
        match verdict(&commit(&workspace)) {
            Verdict::Committed(id) => old = Some(id),
            other => panic!("{name}: warm-up {other:?}"),
        }
    }
    let raced = matches!(flight, Flight::Raced | Flight::RaceBoundaries);
    if raced {
        let mover = store.open();
        let other = mover.bind(branch);
        write(&other, "/mover", b"mover\n");
        match verdict(&commit(&other)) {
            Verdict::Committed(id) => old = Some(id),
            v => panic!("{name}: mover {v:?}"),
        }
        mover.unmount(other);
        mover.stop();
    }
    // The raced flight's merge makes its message long: fewer files keep
    // the sweep and the final audit inside their bounds.
    let files = if raced { 40 } else { 150 };
    for op in change(name, files) {
        apply(&workspace, &op).unwrap();
    }
    // The only change outside this Workspace is the mover's file. Build
    // the oracle from that known input instead of opening another service
    // before each fault. check_attempt still reopens for the read-back.
    let mut expected = tree_of(&workspace);
    if raced {
        expected.insert("/mover".into(), Node::File(b"mover\n".to_vec()));
    }
    proxy.arm(fault);
    let first = verdict(&commit(&workspace));
    let window = proxy.disarm();
    if let Some((at, _)) = fault {
        assert_eq!(window.fired.as_ref().map(|f| f.at), Some(at), "{name}");
    }
    let follow = verdict(&commit(&workspace));
    let _ = service.try_unmount(workspace);
    service.abandon();
    let state = check_attempt(store, branch, old, &expected, &first, &follow, name);
    let failures = verify768::duplicate_allocations(store);
    assert!(
        failures.is_empty(),
        "{name}: first {first:?}, follow {follow:?}: allocation {failures:#?}"
    );
    let class = match first {
        Verdict::Committed(_) => "committed",
        Verdict::Refused(_) => "refused",
        Verdict::Unknown(_) => "unknown",
        _ => "other",
    };
    (window.log, format!("{class}/{state}"))
}

/// The final audit's deadline, proportional to the work it is given: it
/// reads every located object, and a writer that reopens lets the sweep's
/// follow-up Commits land, so a warm half locates about 2.8x the objects it
/// did before reopen (8,412 against 3,052; its audit took 15.6 s against
/// 6.8 s at host load 7-10). Measured per located object at load 4-6: warm
/// 1.9 ms (8,412 in 15.6 s), raced 2.9 ms (4,886 in 14.1 s, more Commits per
/// object). 9 ms per object leaves about 3x the dearer rate for a host
/// loaded past its cores; never under the former 30 s.
fn audit_limit(located: i64) -> std::time::Duration {
    let scaled = std::time::Duration::from_millis(9 * located.max(0) as u64);
    scaled.max(std::time::Duration::from_secs(30))
}

fn sweep(tag: &str, flight: Flight, fault: Fault, edges: bool) {
    let _slot = verify768::sweep_slot();
    let Some(store) = TestStore::postgres(tag, SEED) else {
        return;
    };
    let (url, _) = store.postgres.clone().unwrap();
    let (proxy, proxied) = FaultProxy::start(&url);
    // The merge reads the packs its change lands in: 61 or 62 rows.
    proxy.rows_as_one();
    run(&store, &proxy, &proxied, "prime", flight, None);
    let (log, _) = run(&store, &proxy, &proxied, "clean", flight, None);
    let k = log.len();
    let selected = if flight == Flight::RaceBoundaries {
        Raced::from_log(&log).boundaries()
    } else if edges {
        crate::fault_proxy::reply_edges(&log)
    } else {
        this_turn(tag, steps(&log, fault))
    };
    println!(
        "VERIFY_UNKNOWN_FLIGHT {{\"tag\":\"{tag}\",\"flight\":\"{}\"}}",
        text(&log)
    );
    let mut states = std::collections::BTreeMap::<String, u64>::new();
    let mut direct = 0;
    // A direct Commit after every fifth run.
    for (index, n) in selected.into_iter().enumerate() {
        let (reached, state) = run(
            &store,
            &proxy,
            &proxied,
            &format!("n{n}"),
            flight,
            Some((n, fault)),
        );
        assert_reached(&log, &reached, n, &format!("{tag} n{n}"));
        println!("VERIFY_UNKNOWN_RUN {{\"n\":{n},\"state\":\"{state}\"}}");
        *states.entry(state).or_default() += 1;
        if index % 5 == 0 {
            direct += 1;
            let service = store.open();
            let branch = store.fork(&format!("direct{direct}"));
            let workspace = service.bind(branch);
            for op in change(&format!("direct{direct}"), 150) {
                apply(&workspace, &op).unwrap();
            }
            let answer = verdict(&commit(&workspace));
            assert!(
                matches!(answer, Verdict::Committed(_)),
                "direct after n{n}: {answer:?}"
            );
            service.unmount(workspace);
            service.stop();
            let failures = verify768::duplicate_allocations(&store);
            assert!(failures.is_empty(), "direct after n{n}: {failures:#?}");
        }
    }
    let located: i64 = store
        .admin()
        .query_one("SELECT count(*) FROM object_location", &[])
        .unwrap()
        .get(0);
    let limit = audit_limit(located);
    let audit = std::time::Instant::now();
    let failures = store.integrity_failures_within(limit);
    println!(
        "VERIFY_UNKNOWN {{\"tag\":\"{tag}\",\"flight\":\"{flight:?}\",\"fault\":\"{fault:?}\",\"K\":{k},\"states\":{states:?},\"direct\":{direct},\"located\":{located},\"audit_limit_ms\":{},\"audit_ms\":{}}}",
        limit.as_millis(),
        audit.elapsed().as_millis()
    );
    assert!(failures.is_empty(), "audit: {failures:#?}");
    let failures = verify768::amcheck(&store);
    assert!(failures.is_empty(), "amcheck: {failures:#?}");
}

#[test]
fn drop_warm() {
    sweep("v768u_dw", Flight::Warm, Fault::Drop, false);
}

#[test]
fn holdkill_warm_boundaries() {
    sweep("v768u_kw", Flight::Warm, Fault::HoldKill, true);
}

#[test]
#[ignore = "load: tools/run_tests.py load"]
fn holdkill_warm() {
    sweep("v768u_kw", Flight::Warm, Fault::HoldKill, false);
}

#[test]
fn drop_cold() {
    sweep("v768u_dc", Flight::Cold, Fault::Drop, false);
}

#[test]
fn holdkill_cold_boundaries() {
    sweep("v768u_kc", Flight::Cold, Fault::HoldKill, true);
}

#[test]
#[ignore = "load: tools/run_tests.py load"]
fn holdkill_cold() {
    sweep("v768u_kc", Flight::Cold, Fault::HoldKill, false);
}

#[test]
fn drop_at_race_boundaries() {
    sweep("v768u_dr_edges", Flight::RaceBoundaries, Fault::Drop, false);
}

#[test]
#[ignore = "load: tools/run_tests.py load"]
fn drop_raced() {
    sweep("v768u_dr", Flight::Raced, Fault::Drop, false);
}
