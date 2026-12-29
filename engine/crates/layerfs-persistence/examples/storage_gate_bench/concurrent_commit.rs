//! #389 concurrent fused-Commit benchmark:
//! N writer sessions across M daemons (independent PostgresHandles / Sessions),
//! B branches (1, 16, 256), and payload sizes `1file`, `100rows`, `16mib`.
use crate::monitor::Monitor;
use layerfs_content::{construct_bytes, ObjectId};
use layerfs_history::records::{
    CommitMeta, CommitOutcome, CommitRequest, CommitVia, ForkRequest, ForkSource,
    StackInitialization,
};
use layerfs_history::{
    BranchId, CommitAttempt, HistoryCatalog, HistoryCatalogConfig, HistoryError, HistoryName,
    LayerStackId,
};
use layerfs_persistence::{Fused, PostgresHandles, PostgresSelection};
use layerfs_storage::{Storage, StoragePolicy};
use layerfs_telemetry::timer::Timing;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc, Barrier, Mutex,
};
use std::time::{Duration, Instant};

const BINDING: &[u8] = b"bench-389-concurrent-commit";
const CURSOR: [u8; 32] = [89; 32];

#[derive(Clone, Copy)]
enum PayloadKind {
    OneFile,
    HundredRows,
    SixteenMib,
}

impl PayloadKind {
    fn parse(s: &str) -> Self {
        match s {
            "1file" => Self::OneFile,
            "100rows" => Self::HundredRows,
            "16mib" => Self::SixteenMib,
            other => panic!("unknown --size {other}; expected 1file | 100rows | 16mib"),
        }
    }
    fn label(self) -> &'static str {
        match self {
            Self::OneFile => "1file",
            Self::HundredRows => "100rows",
            Self::SixteenMib => "16mib",
        }
    }
}

fn gen_bytes(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed.wrapping_mul(6364136223846793005).wrapping_add(1) | 1;
    let mut out = vec![0u8; len];
    for chunk in out.chunks_mut(8) {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let b = state.to_le_bytes();
        chunk.copy_from_slice(&b[..chunk.len()]);
    }
    out
}

fn branch_id(n: u32) -> BranchId {
    let mut raw = [0u8; 17];
    raw[0] = 17;
    raw[13..17].copy_from_slice(&n.to_be_bytes());
    BranchId::from_bytes(raw).unwrap()
}

fn stack_id() -> LayerStackId {
    let mut raw = [0u8; 17];
    raw[0] = 49;
    raw[16] = 1;
    LayerStackId::from_bytes(raw).unwrap()
}

fn root_id(tag: u8) -> ObjectId {
    ObjectId::from_bytes(&[tag; 32]).unwrap()
}

fn attempt_from(worker: usize, seq: u64) -> CommitAttempt {
    let mut bytes = [0u8; 16];
    bytes[..8].copy_from_slice(&(worker as u64).to_be_bytes());
    bytes[8..].copy_from_slice(&seq.to_be_bytes());
    CommitAttempt::from_bytes(bytes)
}

fn pg_wal_snapshot(mon: &mut Monitor) -> (i64, i64, f64) {
    let row = mon
        .client
        .query_one(
            "/*gate-monitor*/ SELECT wal_bytes::bigint, wal_sync::bigint, wal_sync_time::double precision FROM pg_stat_wal",
            &[],
        )
        .unwrap();
    (row.get(0), row.get(1), row.get(2))
}

fn try_stat_statements_reset(mon: &mut Monitor) -> bool {
    mon.client
        .batch_execute("/*gate-monitor*/ SELECT pg_stat_statements_reset()")
        .is_ok()
}

fn try_stat_statements_ms(mon: &mut Monitor) -> Option<(f64, f64, f64)> {
    let classes = mon
        .client
        .query(
            "/*gate-monitor*/ WITH s AS (SELECT query, total_exec_time FROM pg_stat_statements WHERE query NOT LIKE '%gate-monitor%') \
             SELECT \
               coalesce(sum(total_exec_time) FILTER (WHERE query ~* 'store_lane|advisory'), 0)::double precision, \
               coalesce(sum(total_exec_time) FILTER (WHERE query ~* 'object_location|store_totals|commit|branch|pack'), 0)::double precision, \
               coalesce(sum(total_exec_time), 0)::double precision \
             FROM s",
            &[],
        )
        .ok()?;
    let r = classes.first()?;
    Some((r.get(0), r.get(1), r.get(2)))
}

fn arg_val<'a>(args: &'a [String], flag: &str, default: &'a str) -> &'a str {
    args.windows(2)
        .find(|w| w[0] == flag)
        .map(|w| w[1].as_str())
        .unwrap_or(default)
}

pub fn run(args: &[String]) {
    let url = args.get(2).expect("conninfo").clone();
    let schema = args.get(3).expect("schema").clone();
    let writers: usize = arg_val(args, "--writers", "16").parse().unwrap();
    let daemons: usize = arg_val(args, "--daemons", "4").parse().unwrap();
    let branches: usize = arg_val(args, "--branches", "16").parse().unwrap();
    let size = PayloadKind::parse(arg_val(args, "--size", "1file"));
    let duration_secs: u64 = arg_val(args, "--duration-secs", "6").parse().unwrap();
    let label = arg_val(args, "--label", "run").to_owned();

    let mut mon = Monitor::connect(&url);
    mon.batch(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE"));
    let sel = PostgresSelection::new(&url, &schema);
    let cfg = HistoryCatalogConfig {
        binding_key: BINDING.to_vec(),
        cursor_key: CURSOR,
        incarnation: 1,
    };
    let setup =
        PostgresHandles::create(&sel, StoragePolicy::default(), &cfg).expect("create store");
    let setup_storage = Storage::new(setup.storage.clone()).unwrap();
    let save = setup_storage.begin_save().unwrap();
    let genesis = Timing::disabled("genesis", |scope| {
        construct_bytes(
            setup_storage.policy().construction(),
            &setup_storage.policy().construction().capacities(),
            b"genesis-389",
            &mut save.sink(),
            scope.child("content"),
        )
    })
    .0
    .unwrap()
    .root;
    save.finish().unwrap();
    let st = stack_id();
    let stack_rec = setup
        .history
        .initialize_layerstack(&StackInitialization {
            logical: 0,
            stack: st,
            name: HistoryName::new("main").unwrap(),
            scope: root_id(200),
            profile: root_id(201),
            genesis_root: genesis,
        })
        .unwrap();

    let mut branch_ids = Vec::with_capacity(branches);
    for b in 0..branches {
        let bid = branch_id(b as u32 + 1);
        setup
            .history
            .fork(&ForkRequest {
                stack: st,
                branch: bid,
                name: HistoryName::new(&format!("b{b}")).unwrap(),
                source: ForkSource::Layer(stack_rec.head_layer),
            })
            .unwrap();
        branch_ids.push(bid);
    }
    drop(setup_storage);
    drop(setup);

    // Open M independent daemon handles (each has its own writer Session & admission turn).
    let mut daemon_handles = Vec::with_capacity(daemons);
    for _ in 0..daemons {
        let h = PostgresHandles::open_writable(&sel, BINDING, CURSOR).expect("open daemon handle");
        daemon_handles.push(Arc::new(h));
    }

    let stop = Arc::new(AtomicBool::new(false));
    let barrier = Arc::new(Barrier::new(writers + 1));
    let commits_total = Arc::new(AtomicU64::new(0));
    let busy_total = Arc::new(AtomicU64::new(0));
    let races_total = Arc::new(AtomicU64::new(0));
    let retries_total = Arc::new(AtomicU64::new(0));
    let latencies_us = Arc::new(Mutex::new(Vec::<u64>::with_capacity(32768)));

    let mut threads = Vec::with_capacity(writers);
    for w in 0..writers {
        let handle = Arc::clone(&daemon_handles[w % daemons]);
        let bid = branch_ids[w % branches];
        let stop = Arc::clone(&stop);
        let barrier = Arc::clone(&barrier);
        let commits_total = Arc::clone(&commits_total);
        let busy_total = Arc::clone(&busy_total);
        let races_total = Arc::clone(&races_total);
        let retries_total = Arc::clone(&retries_total);
        let latencies_us = Arc::clone(&latencies_us);

        threads.push(std::thread::spawn(move || {
            let storage = Storage::new(handle.storage.clone())
                .unwrap()
                .keeping_ordinals();
            let committer = handle.history.committer();
            let mut local_lats = Vec::with_capacity(4096);
            let mut seq: u64 = 1;
            let mut snap = handle.history.branch_snapshot(bid).unwrap().unwrap();

            barrier.wait();
            while !stop.load(Ordering::Relaxed) {
                let save = match storage.begin_save() {
                    Ok(s) => s,
                    Err(layerfs_storage::StorageError::Busy) => {
                        busy_total.fetch_add(1, Ordering::Relaxed);
                        retries_total.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    Err(e) => panic!("worker {w} begin_save: {e:?}"),
                };

                let seed_base = ((w as u64) << 32) | seq;
                let candidate = match size {
                    PayloadKind::OneFile => {
                        let buf = gen_bytes(seed_base, 4096);
                        Timing::disabled("c", |scope| {
                            construct_bytes(
                                storage.policy().construction(),
                                &storage.policy().construction().capacities(),
                                &buf,
                                &mut save.sink(),
                                scope.child("content"),
                            )
                        })
                        .0
                        .unwrap()
                        .root
                    }
                    PayloadKind::HundredRows => {
                        let mut last = genesis;
                        for r in 0..100u64 {
                            let buf = gen_bytes(seed_base.wrapping_mul(131).wrapping_add(r), 2048);
                            last = Timing::disabled("c", |scope| {
                                construct_bytes(
                                    storage.policy().construction(),
                                    &storage.policy().construction().capacities(),
                                    &buf,
                                    &mut save.sink(),
                                    scope.child("content"),
                                )
                            })
                            .0
                            .unwrap()
                            .root;
                        }
                        last
                    }
                    PayloadKind::SixteenMib => {
                        let buf = gen_bytes(seed_base, 12 * 1024 * 1024);
                        Timing::disabled("c", |scope| {
                            construct_bytes(
                                storage.policy().construction(),
                                &storage.policy().construction().capacities(),
                                &buf,
                                &mut save.sink(),
                                scope.child("content"),
                            )
                        })
                        .0
                        .unwrap()
                        .root
                    }
                };

                let t0 = Instant::now();
                let tail = match save.finish_prepared() {
                    Ok(t) => t,
                    Err(layerfs_storage::StorageError::Busy) => {
                        busy_total.fetch_add(1, Ordering::Relaxed);
                        retries_total.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    Err(e) => panic!("worker {w} finish_prepared: {e:?}"),
                };

                let mut meta = CommitMeta::new(CommitVia::Workspace);
                meta.attempt = Some(attempt_from(w, seq));
                let req = CommitRequest {
                    branch: bid,
                    expected_head: snap.branch.head_commit,
                    expected_base: snap.branch.base_layer,
                    expected_root: snap.effective_root,
                    candidate_root: candidate,
                    profile: root_id(201),
                    scope: root_id(200),
                    second_parent: None,
                    meta,
                    force: false,
                    required_head: None,
                };
                seq += 1;

                let res = committer.commit(tail.publication(), st, &req, &[]);
                let dt_us = t0.elapsed().as_micros() as u64;
                match res {
                    Ok(CommitOutcome::Committed { record, .. }) => {
                        tail.acknowledged().unwrap();
                        snap.branch.head_commit = Some(record.id);
                        snap.effective_root = candidate;
                        commits_total.fetch_add(1, Ordering::Relaxed);
                        local_lats.push(dt_us);
                    }
                    Ok(CommitOutcome::UpToDate { head, root }) => {
                        tail.refused();
                        snap.branch.head_commit = head;
                        snap.effective_root = root;
                    }
                    Err(Fused::Race) => {
                        tail.refused();
                        races_total.fetch_add(1, Ordering::Relaxed);
                        retries_total.fetch_add(1, Ordering::Relaxed);
                        snap = handle.history.branch_snapshot(bid).unwrap().unwrap();
                    }
                    Err(Fused::Overflow) => {
                        tail.publish().unwrap();
                        let lane = handle.history.publish_lane().unwrap();
                        match handle.history.commit_branch(&req) {
                            Ok(CommitOutcome::Committed { record, .. }) => {
                                snap.branch.head_commit = Some(record.id);
                                snap.effective_root = candidate;
                                commits_total.fetch_add(1, Ordering::Relaxed);
                                local_lats.push(dt_us);
                            }
                            Ok(CommitOutcome::UpToDate { head, root }) => {
                                snap.branch.head_commit = head;
                                snap.effective_root = root;
                            }
                            Err(HistoryError::HeadMoved(_)) => {
                                races_total.fetch_add(1, Ordering::Relaxed);
                                retries_total.fetch_add(1, Ordering::Relaxed);
                                snap = handle.history.branch_snapshot(bid).unwrap().unwrap();
                            }
                            Err(HistoryError::Busy) => {
                                busy_total.fetch_add(1, Ordering::Relaxed);
                                retries_total.fetch_add(1, Ordering::Relaxed);
                            }
                            Err(e) => panic!("worker {w} commit_branch: {e:?}"),
                        }
                        drop(lane);
                    }
                    Err(Fused::History(HistoryError::Busy)) => {
                        tail.refused();
                        busy_total.fetch_add(1, Ordering::Relaxed);
                        retries_total.fetch_add(1, Ordering::Relaxed);
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    Err(e) => panic!("worker {w} commit_fused unexpected error: {e:?}"),
                }
            }
            let _ = storage.release_kept_ordinals();
            latencies_us.lock().unwrap().extend_from_slice(&local_lats);
        }));
    }

    let has_pgss = try_stat_statements_reset(&mut mon);
    let wal0 = pg_wal_snapshot(&mut mon);
    let started = Instant::now();
    barrier.wait();
    std::thread::sleep(Duration::from_secs(duration_secs));
    stop.store(true, Ordering::Relaxed);
    for t in threads {
        t.join().unwrap();
    }
    let elapsed_s = started.elapsed().as_secs_f64();
    let wal1 = pg_wal_snapshot(&mut mon);
    let pgss = if has_pgss {
        try_stat_statements_ms(&mut mon)
    } else {
        None
    };

    let commits = commits_total.load(Ordering::Relaxed);
    let busy = busy_total.load(Ordering::Relaxed);
    let races = races_total.load(Ordering::Relaxed);
    let retries = retries_total.load(Ordering::Relaxed);
    let cps = commits as f64 / elapsed_s;

    let mut lats = latencies_us.lock().unwrap();
    lats.sort_unstable();
    let pct = |p: f64| -> f64 {
        if lats.is_empty() {
            0.0
        } else {
            let idx = ((lats.len() as f64 - 1.0) * p).round() as usize;
            lats[idx.min(lats.len() - 1)] as f64 / 1000.0
        }
    };
    let p50_ms = pct(0.50);
    let p95_ms = pct(0.95);
    let p99_ms = pct(0.99);

    let wal_bytes = wal1.0 - wal0.0;
    let wal_syncs = wal1.1 - wal0.1;
    let wal_sync_ms = wal1.2 - wal0.2;
    let avg_sync_ms = if wal_syncs > 0 {
        wal_sync_ms / wal_syncs as f64
    } else {
        0.0
    };
    let (lock_sql_ms, pub_sql_ms, total_sql_ms) = pgss.unwrap_or((-1.0, -1.0, -1.0));

    println!(
        "JSON:{{\"label\":\"{}\",\"writers\":{},\"daemons\":{},\"branches\":{},\"size\":\"{}\",\"elapsed_s\":{:.3},\"commits\":{},\"commits_per_sec\":{:.1},\"p50_ms\":{:.2},\"p95_ms\":{:.2},\"p99_ms\":{:.2},\"busy\":{},\"races\":{},\"retries\":{},\"wal_bytes\":{},\"wal_syncs\":{},\"wal_sync_ms\":{:.2},\"avg_sync_ms\":{:.3},\"lock_sql_ms\":{:.2},\"pub_sql_ms\":{:.2},\"total_sql_ms\":{:.2}}}",
        label, writers, daemons, branches, size.label(), elapsed_s, commits, cps, p50_ms, p95_ms, p99_ms,
        busy, races, retries, wal_bytes, wal_syncs, wal_sync_ms, avg_sync_ms, lock_sql_ms, pub_sql_ms, total_sql_ms
    );

    drop(daemon_handles);
    mon.batch(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE"));
}
