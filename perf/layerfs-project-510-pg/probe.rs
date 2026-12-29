//! Linux-only PostgreSQL diagnostic cancellation probe for #501.
use layerfs_history::HistoryCatalogConfig;
use layerfs_persistence::{
    diagnostic::{Options, Outcome},
    PostgresHandles, PostgresSelection,
};
use layerfs_storage::StoragePolicy;
use std::{
    fs,
    sync::atomic::AtomicBool,
    thread,
    time::{Duration, Instant},
};

fn relay() -> (usize, u64) {
    let mut count = 0;
    let mut switches = 0;
    for task in fs::read_dir("/proc/self/task").unwrap().flatten() {
        let status = fs::read_to_string(task.path().join("status")).unwrap_or_default();
        if status
            .lines()
            .next()
            .unwrap_or("")
            .contains("layerfs-pg-diag")
        {
            count += 1;
            switches += status
                .lines()
                .find_map(|s| s.strip_prefix("voluntary_ctxt_switches:"))
                .unwrap()
                .trim()
                .parse::<u64>()
                .unwrap();
        }
    }
    (count, switches)
}

fn usage() -> (i64, i64) {
    let mut stats = std::mem::MaybeUninit::<libc::rusage>::uninit();
    // Linux fills the entire rusage on success, including CPU for the relay.
    let stats = unsafe {
        assert_eq!(libc::getrusage(libc::RUSAGE_SELF, stats.as_mut_ptr()), 0);
        stats.assume_init()
    };
    let us = |t: libc::timeval| t.tv_sec * 1_000_000 + t.tv_usec;
    (us(stats.ru_utime) + us(stats.ru_stime), stats.ru_maxrss)
}

fn main() {
    let delay: u64 = std::env::args().nth(1).unwrap().parse().unwrap();
    let url = "postgresql://tester@127.0.0.1:55439/postgres";
    let name = format!("cancel510_{}", std::process::id());
    let selection = PostgresSelection::new(format!("{url}?application_name={name}"), &name);
    let authority = HistoryCatalogConfig {
        binding_key: b"doctor-pg-cancel".to_vec(),
        cursor_key: [71; 32],
        incarnation: 7,
    };
    let writer =
        PostgresHandles::create(&selection, StoragePolicy::frozen_default(), &authority).unwrap();
    let reader = PostgresHandles::open_diagnostic(
        &selection,
        &authority.binding_key,
        authority.cursor_key,
        None,
        &mut |host, port, _| Ok(vec![std::net::SocketAddr::new(host.parse().unwrap(), port)]),
    )
    .unwrap();
    let mut lock = postgres::Client::connect(url, postgres::NoTls).unwrap();
    lock.batch_execute(&format!(
        "BEGIN; LOCK TABLE {name}.object_location IN ACCESS EXCLUSIVE MODE"
    ))
    .unwrap();
    let mut monitor = postgres::Client::connect(url, postgres::NoTls).unwrap();
    monitor.batch_execute("SET statement_timeout = '1s'").unwrap();
    // A failed monitor must also release the diagnostic waiting on our lock.
    struct SignalOnDrop<'a>(&'a std::sync::atomic::AtomicBool);
    impl Drop for SignalOnDrop<'_> {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }
    let stop = AtomicBool::new(false);
    let before = reader.diagnostics().unwrap();
    let mut release = false;
    let (elapsed, active, switches, cpu, peak) = thread::scope(|scope| {
        let signal = scope.spawn(|| {
            let notify = SignalOnDrop(&stop);
            let end = Instant::now() + Duration::from_secs(4);
            loop {
                let blocked: bool = monitor
                    .query_one(
                        "SELECT EXISTS(SELECT FROM pg_catalog.pg_stat_activity WHERE application_name=$1 AND wait_event_type='Lock')",
                        &[&name],
                    )
                    .unwrap()
                    .get(0);
                if blocked { break; }
                if Instant::now() >= end {
                    panic!("no blocked SQL observed");
                }
                thread::sleep(Duration::from_millis(1));
            }
            thread::sleep(Duration::from_millis(delay));
            let (active, switches) = relay();
            let cpu = usage().0;
            let now = Instant::now();
            drop(notify);
            (now, active, switches, cpu)
        });
        let result = reader.diagnose(
            Options {
                cancelled: Some(&stop),
                ..Options::default()
            },
            &mut |o| {
                if o.id == "store.cancellation.release" {
                    release = o.outcome == Outcome::Pass;
                }
            },
        );
        let end = Instant::now();
        let (cpu, peak) = usage();
        let (begin, active, switches, initial) = signal.join().unwrap();
        assert!(result.is_err() && release);
        (
            end.duration_since(begin).as_micros(),
            active,
            switches,
            cpu - initial,
            peak,
        )
    });
    assert_eq!(relay().0, 0);
    let after = reader.diagnostics().unwrap();
    let busy: i64 = monitor
        .query_one("SELECT count(*) FROM pg_catalog.pg_stat_activity WHERE application_name=$1 AND (state LIKE 'idle in transaction%' OR (state='active' AND wait_event_type='Lock'))", &[&name])
        .unwrap().get(0);
    assert_eq!(busy, 0);
    lock.batch_execute("ROLLBACK").unwrap();
    drop(reader);
    drop(writer);
    monitor
        .batch_execute(&format!("DROP SCHEMA {name} CASCADE"))
        .unwrap();
    println!(
        "{elapsed},{active},{switches},{cpu},{peak},{},{}",
        after.round_trips - before.round_trips,
        after.statements - before.statements
    );
}
