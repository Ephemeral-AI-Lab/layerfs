//! #389 round-2 acceptance & noise benchmark (`storage_gate_bench noise-bench`):
//!
//! 1. `--suite hot-branch`: measures 1-32 writers on ONE hot Branch comparing
//!    `old-cas` (expected-head CAS + retry) vs `advisory-lock-first` (pack upload
//!    outside Branch lock, then `pg_advisory_xact_lock(branch_key)` before reading
//!    head, in-lock merge, and commit - targeting ~1,300 commits/s with 0 retries).
//! 2. `--suite noise`: runs Group A (32 small-Commit writers on 32 Branches) +
//!    Group B (8 writers on 1 hot Branch) alongside 1/2/4 slow/large Noise writers
//!    (`none`, `n1`, `n2`, `n3-old`, `n3-new`, `n4-old`, `n4-new`, `n5`), reporting
//!    per-group throughput, end-to-end p50/p99/max latency, `Busy`/`lock_timeout`/
//!    `deadlock(40P01)` counts, wait events, WAL MB/s, and all 4 invariants.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

const SCHEMA_V7: &str = include_str!("../../sql/postgresql/schema/store.sql");
const SCHEMA_GC: &str = include_str!("../../sql/postgresql/schema/gc.sql");

fn store_lane_key(schema: &str) -> (i32, i32) {
    let hash = schema.bytes().fold(0x811c_9dc5_u32, |h, b| {
        (h ^ u32::from(b)).wrapping_mul(0x0100_0193)
    });
    (0x4c46_534c, hash as i32)
}

fn barrier_key(schema: &str) -> (i32, i32) {
    let hash = schema.bytes().fold(0x811c_9dc5_u32, |h, b| {
        (h ^ u32::from(b)).wrapping_mul(0x0100_0193)
    });
    (0x4c46_4c4e, hash as i32)
}

fn branch_key(schema: &str, branch: &[u8]) -> (i32, i32) {
    let hash = schema
        .bytes()
        .chain(std::iter::once(0u8))
        .chain(branch.iter().copied())
        .fold(0x811c_9dc5_u32, |h, b| {
            (h ^ u32::from(b)).wrapping_mul(0x0100_0193)
        });
    (0x4c46_4252, hash as i32)
}

fn id33(tag: u8, a: u64, b: u64) -> Vec<u8> {
    let mut h = Sha256::new();
    h.update([tag]);
    h.update(a.to_le_bytes());
    h.update(b.to_le_bytes());
    let mut out = Vec::with_capacity(33);
    out.push(tag);
    out.extend_from_slice(&h.finalize());
    out
}

fn id32(tag: u8, a: u64, b: u64, c: u64) -> Vec<u8> {
    let mut h = Sha256::new();
    h.update([tag]);
    h.update(a.to_le_bytes());
    h.update(b.to_le_bytes());
    h.update(c.to_le_bytes());
    h.finalize().to_vec()
}

fn id17(tag: u8, a: u64) -> Vec<u8> {
    let mut h = Sha256::new();
    h.update([tag]);
    h.update(a.to_le_bytes());
    let d = h.finalize();
    let mut out = Vec::with_capacity(17);
    out.push(tag);
    out.extend_from_slice(&d[..16]);
    out
}

#[derive(Default)]
struct GroupStats {
    commits: u64,
    failed_attempts: u64,
    deadlocks: u64,
    lock_timeouts: u64,
    other_errors: u64,
    bytes_written: u64,
    latencies_us: Vec<u64>,
}

impl GroupStats {
    fn merge(&mut self, other: GroupStats) {
        self.commits += other.commits;
        self.failed_attempts += other.failed_attempts;
        self.deadlocks += other.deadlocks;
        self.lock_timeouts += other.lock_timeouts;
        self.other_errors += other.other_errors;
        self.bytes_written += other.bytes_written;
        self.latencies_us.extend(other.latencies_us);
    }
}

fn pct(sorted: &[u64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = (((sorted.len() - 1) as f64) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)] as f64 / 1000.0
}

fn max_ms(sorted: &[u64]) -> f64 {
    sorted.last().copied().unwrap_or(0) as f64 / 1000.0
}

fn seed_store(
    admin: &mut postgres::Client,
    schema: &str,
    num_branches: usize,
) -> (Vec<u8>, Vec<u8>, Vec<Vec<u8>>) {
    admin
        .batch_execute(&format!(
            "DROP SCHEMA IF EXISTS {schema} CASCADE; CREATE SCHEMA {schema}; SET search_path TO {schema}, pg_catalog;"
        ))
        .expect("create schema");
    admin.batch_execute(SCHEMA_V7).expect("load v7 ddl");
    admin.batch_execute(SCHEMA_GC).expect("load gc ddl");

    let catalog_id = id32(0x10, 1, 0, 0);
    let binding_key = b"noise-bench".to_vec();
    admin
        .execute(
            &format!(
                "INSERT INTO {schema}.history_meta \
                 (id, catalog_id, catalog_incarnation, binding_key, identity_format, schema_version, \
                  next_history_serial, schema_source, schema_definition) \
                 VALUES (1, $1, 1, $2, 3, 7, 2, 'bench', 'bench')"
            ),
            &[&catalog_id, &binding_key],
        )
        .expect("seed history_meta");
    admin
        .execute(
            &format!("SELECT setval('{schema}.history_serial_seq', 2, false)"),
            &[],
        )
        .expect("seed serial seq");
    admin
        .execute(
            &format!(
                "INSERT INTO {schema}.store_policy \
                 (id, schema_version, format_profile, small_file_threshold_bytes, \
                  whole_file_delta_max_depth, chunk_delta_max_depth, metadata_delta_max_depth, \
                  next_pack_id, next_ordinal) \
                 VALUES (1, 7, 1, 131072, 16, 16, 16, 2000000000, 2000000000)"
            ),
            &[],
        )
        .expect("seed store_policy");

    let pid = id17(49, 1);
    let lid = id33(50, 1, 0);
    let rid = id32(0x22, 1, 0, 0);
    let scope_id = id32(0x11, 1, 0, 0);
    let profile_id = id32(0x12, 1, 0, 0);
    let empty: Vec<u8> = Vec::new();
    {
        let mut tx = admin.transaction().expect("seed tx");
        tx.execute(
            &format!(
                "INSERT INTO {schema}.layer_stack (layer_stack_id, name, scope_id, profile_id, head_layer_id) \
                 VALUES ($1, 'p0', $2, $3, $4)"
            ),
            &[&pid, &scope_id, &profile_id, &lid],
        )
        .expect("seed layer_stack");
        tx.execute(
            &format!(
                "INSERT INTO {schema}.layer (layer_id, layer_stack_id, parent_layer_id, root_id, \
                 source_branch_id, logical, overwrote, source_commit_id, history_serial) \
                 VALUES ($1, $2, NULL, $3, NULL, 0, $4, NULL, 1)"
            ),
            &[&lid, &pid, &rid, &empty],
        )
        .expect("seed layer");
        tx.execute(
            &format!(
                "INSERT INTO {schema}.layer_lineage (layer_id, layer_stack_id, height, overwrote_count) \
                 VALUES ($1, $2, 0, 0)"
            ),
            &[&lid, &pid],
        )
        .expect("seed layer_lineage");
        tx.execute(
            &format!("INSERT INTO {schema}.project_epoch (layer_stack_id, epoch) VALUES ($1, 1)"),
            &[&pid],
        )
        .expect("seed project_epoch");
        tx.commit().expect("commit seed");
    }

    let mut branches = Vec::with_capacity(num_branches);
    for b in 0..num_branches {
        let bid = id17(17, b as u64 + 1);
        let bname = format!("b{b}");
        admin
            .execute(
                &format!(
                    "INSERT INTO {schema}.branch (branch_id, layer_stack_id, name, base_layer_id, head_commit_id) \
                     VALUES ($1, $2, $3, $4, NULL)"
                ),
                &[&bid, &pid, &bname, &lid],
            )
            .expect("seed branch");
        branches.push(bid);
    }
    (pid, lid, branches)
}

fn verify_invariants(admin: &mut postgres::Client, schema: &str) -> (bool, i64, i64, i64) {
    let row = admin
        .query_one(
            &format!(
                "SELECT \
                 (SELECT COALESCE(SUM(logical),0)::bigint FROM {schema}.store_totals) = \
                   (SELECT COALESCE(SUM(logical),0)::bigint FROM {schema}.\"commit\") + \
                   (SELECT COALESCE(SUM(logical),0)::bigint FROM {schema}.layer) \
                 AND (SELECT COALESCE(SUM(canonical),0)::bigint FROM {schema}.store_totals) = \
                   (SELECT COALESCE(SUM(canonical_length),0)::bigint FROM {schema}.object_location) \
                 AND (SELECT COALESCE(SUM(stored),0)::bigint FROM {schema}.store_totals) = \
                   (SELECT COALESCE(SUM(length),0)::bigint FROM {schema}.pack) \
                 AND (SELECT COALESCE(SUM(metadata),0)::bigint FROM {schema}.store_totals) = \
                   (SELECT COALESCE(SUM(length),0)::bigint FROM {schema}.pack WHERE domain=0), \
                 (SELECT count(*)::bigint FROM {schema}.object_location l \
                  WHERE NOT EXISTS (SELECT 1 FROM {schema}.pack p WHERE p.pack_id = l.pack_id)), \
                 (SELECT (count(*) - count(DISTINCT object_id))::bigint FROM {schema}.object_location), \
                 (SELECT (count(*) - count(DISTINCT history_serial))::bigint FROM {schema}.\"commit\")"
            ),
            &[],
        )
        .expect("verify invariants");
    (row.get(0), row.get(1), row.get(2), row.get(3))
}

fn query_wal(client: &mut postgres::Client) -> (i64, i64) {
    let row = client
        .query_one(
            "SELECT wal_bytes::bigint, wal_sync::bigint FROM pg_stat_wal",
            &[],
        )
        .unwrap();
    (row.get(0), row.get(1))
}

/// Runs one small/hot-Branch writer using the exact HEAD lock strategy:
/// - `lock_first = true`: `store_lane_shared` + packs + rows + `pg_advisory_xact_lock(branch_key)`
///   -> reads current head inside lock -> in-lock lightweight merge -> inserts commit/lineage/advance/hints -> COMMIT (0 retries!)
/// - `lock_first = false`: old CAS + retry (for before/after comparison on hot Branch).
/// - `old_n4_order = true`: reproduces `e47b99ab7` Blocker A order (Rows BEFORE `store_lane FOR KEY SHARE`) for N4 before/after proof.
#[allow(clippy::too_many_arguments)]
fn run_commit_worker(
    url: String,
    schema: String,
    worker_id: u64,
    pack_id_base: i64,
    project_id: Vec<u8>,
    base_layer_id: Vec<u8>,
    branch_id: Vec<u8>,
    lock_first: bool,
    slim_mode: u8,
    old_n4_order: bool,
    old_n3_barrier: bool,
    merge_us: u64,
    stop: Arc<AtomicBool>,
    start_bar: Arc<Barrier>,
    end_bar: Arc<Barrier>,
) -> GroupStats {
    if lock_first && !old_n4_order && !old_n3_barrier {
        return run_commit_worker_pipelined(
            url,
            schema,
            worker_id,
            pack_id_base,
            project_id,
            base_layer_id,
            branch_id,
            slim_mode,
            merge_us,
            stop,
            start_bar,
            end_bar,
        );
    }
    let mut client = postgres::Client::connect(&url, postgres::NoTls).expect("worker connect");
    client
        .batch_execute(&format!(
            "SET search_path TO {schema}, pg_catalog; SET lock_timeout TO 2000;"
        ))
        .expect("set search_path");

    let (sl_c, sl_k) = store_lane_key(&schema);
    let (br_c, br_k) = branch_key(&schema, &branch_id);
    let (ba_c, ba_k) = barrier_key(&schema);

    let pack_stmt = client
        .prepare(&format!(
            "INSERT INTO {schema}.pack (pack_id,domain,digest,length,body,directory) \
             SELECT * FROM unnest($1::bigint[],$2::bigint[],$3::bytea[],$4::bigint[],$5::bytea[],$6::bytea[]) \
             ON CONFLICT (pack_id) DO NOTHING"
        ))
        .unwrap();
    let rows_stmt = client
        .prepare(&format!(
            "WITH ins AS ( \
               INSERT INTO {schema}.object_location(object_id,role,canonical_length,pack_id,group_number,record_number,ancestors) \
               SELECT n.i,n.r,n.l,n.p,n.g,n.c,''::bytea \
               FROM unnest($1::bytea[],$2::bigint[],$3::bigint[],$4::bigint[],$5::bigint[],$6::bigint[]) n(i,r,l,p,g,c) \
               ON CONFLICT (object_id) DO NOTHING \
               RETURNING canonical_length), \
             added AS (SELECT COALESCE(SUM(canonical_length),0)::bigint AS n FROM ins) \
             UPDATE {schema}.store_totals SET canonical=canonical+added.n, stored=stored+$7::bigint, metadata=metadata+$8::bigint \
             FROM added WHERE store_totals.id=1+(abs(pg_backend_pid())%64) AND (added.n<>0 OR $7::bigint<>0 OR $8::bigint<>0)"
        ))
        .unwrap();

    // Single-statement in-lock head read + commit + lineage + advance + epoch + hints!
    let commit_lock_first_stmt = client
        .prepare(&format!(
            "WITH cur AS ( \
               SELECT head_commit_id FROM {schema}.branch WHERE branch_id=$1::bytea \
             ), \
             serial AS (SELECT nextval('{schema}.history_serial_seq') AS n), \
             ins_c AS ( \
               INSERT INTO {schema}.\"commit\" \
                 (commit_id,layer_stack_id,root_id,parent_commit_id,base_layer_id,second_parent_id,branch_id,via, \
                  message,merged_from_id,created_ms,logical,new_canonical,new_stored,new_metadata,lww,displaced_id, \
                  history_serial,attempt,caller) \
               SELECT $2::bytea,$3::bytea,$4::bytea,cur.head_commit_id,$5::bytea,NULL::bytea,$1::bytea,1,'bench',NULL::bytea, \
                      1,256,3328,1024,512,''::bytea,NULL::bytea,serial.n,NULL::bytea,'bench' \
               FROM cur, serial \
               RETURNING commit_id, parent_commit_id \
             ), \
             lin_base AS ( \
               INSERT INTO {schema}.commit_lineage (commit_id,run,depth,newest,merged) \
               SELECT c.commit_id, c.commit_id, 1, l.height, NULL::bytea \
               FROM ins_c c JOIN {schema}.layer_lineage l ON l.layer_id=$5::bytea \
               WHERE c.parent_commit_id IS NULL \
               RETURNING 1 \
             ), \
             parent_lin AS ( \
               SELECT c.commit_id, l.run, l.depth+1 AS depth, l.newest \
               FROM ins_c c JOIN {schema}.commit_lineage l ON l.commit_id=c.parent_commit_id \
               WHERE c.parent_commit_id IS NOT NULL \
             ), \
             lin_try AS ( \
               INSERT INTO {schema}.commit_lineage (commit_id,run,depth,newest,merged) \
               SELECT p.commit_id, p.run, p.depth, p.newest, NULL::bytea FROM parent_lin p \
               WHERE NOT EXISTS (SELECT 1 FROM {schema}.commit_lineage x WHERE x.run=p.run AND x.depth=p.depth) \
               ON CONFLICT (run, depth) DO NOTHING RETURNING 1 \
             ), \
             lin_fb AS ( \
               INSERT INTO {schema}.commit_lineage (commit_id,run,depth,newest,merged) \
               SELECT p.commit_id, p.commit_id, p.depth, p.newest, NULL::bytea FROM parent_lin p \
               WHERE NOT EXISTS (SELECT 1 FROM lin_try) RETURNING 1 \
             ), \
             adv AS ( \
               UPDATE {schema}.branch SET head_commit_id=$2::bytea WHERE branch_id=$1::bytea RETURNING 1 \
             ), \
             ep AS ( \
               SELECT p.epoch FROM {schema}.project_epoch p WHERE p.layer_stack_id=$3::bytea FOR SHARE \
             ), \
             h AS ( \
               INSERT INTO {schema}.binding_hint_block(grp,seq,body) \
               VALUES ($6::bigint, nextval('{schema}.binding_hint_seq'), $7::bytea) RETURNING 1 \
             ) \
             SELECT (SELECT count(*) FROM adv) + (SELECT count(*) FROM ep) + (SELECT count(*) FROM h) + \
                    (SELECT count(*) FROM lin_base) + (SELECT count(*) FROM lin_try) + (SELECT count(*) FROM lin_fb)"
        ))
        .unwrap();

    // Pre-build payloads
    let body = vec![0x42u8; 512];
    let digest = Sha256::digest(&body).to_vec();
    let dir = body[..24].to_vec();
    let hint_body = vec![0x02u8; 32];
    let pack_domains = vec![0i64, 1i64];
    let pack_lengths = vec![512i64, 512i64];
    let pack_digests = vec![digest.clone(), digest];
    let pack_bodies = vec![body.clone(), body];
    let pack_dirs = vec![dir.clone(), dir];
    let obj_roles = vec![1i64; 13];
    let obj_canon = vec![256i64; 13];
    let obj_groups = vec![0i64; 13];
    let obj_recs: Vec<i64> = (0..13).collect();
    let hint_grp = (worker_id % 16) as i64;

    let mut stats = GroupStats::default();
    let mut seq = 0u64;
    let mut cached_head: Option<Vec<u8>> = None;

    start_bar.wait();

    while !stop.load(Ordering::Relaxed) {
        seq += 1;
        let p0 = pack_id_base + (seq as i64) * 2;
        let p1 = p0 + 1;
        let pack_ids = vec![p0, p1];
        let obj_ids: Vec<Vec<u8>> = (0..13u64).map(|o| id32(0x55, worker_id, seq, o)).collect();
        let obj_packs: Vec<i64> = (0..13).map(|o| if o % 2 == 0 { p0 } else { p1 }).collect();
        let commit_id = id33(18, worker_id, seq);
        let root_id = id32(0x41, worker_id, seq, 0);

        let commit_t0 = Instant::now();
        loop {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            let begin_sql = if old_n4_order {
                // Reproduces e47b99ab7: no store_lane lock before Rows!
                "BEGIN ISOLATION LEVEL READ COMMITTED"
            } else {
                // New HEAD: store_lane_shared BEFORE any table/shard write!
                &format!(
                    "BEGIN ISOLATION LEVEL READ COMMITTED; SELECT pg_advisory_xact_lock_shared({sl_c}, {sl_k})"
                )
            };
            let res: Result<(), postgres::Error> = (|| {
                client.batch_execute(begin_sql)?;
                // Packs + Rows BEFORE Branch lock (never hold Branch lock during pack upload!)
                client.execute(
                    &pack_stmt,
                    &[
                        &pack_ids,
                        &pack_domains,
                        &pack_digests,
                        &pack_lengths,
                        &pack_bodies,
                        &pack_dirs,
                    ],
                )?;
                client.execute(
                    &rows_stmt,
                    &[
                        &obj_ids,
                        &obj_roles,
                        &obj_canon,
                        &obj_packs,
                        &obj_groups,
                        &obj_recs,
                        &1024i64,
                        &512i64,
                    ],
                )?;
                if old_n4_order {
                    client.batch_execute(&format!(
                        "SELECT 1 FROM {schema}.store_lane WHERE id = 1 FOR KEY SHARE"
                    ))?;
                }
                if old_n3_barrier {
                    client.batch_execute(&format!(
                        "SELECT pg_advisory_unlock({ba_c}, {ba_k}) FROM (SELECT pg_advisory_lock({ba_c}, {ba_k})) b"
                    ))?;
                }
                if lock_first {
                    client
                        .batch_execute(&format!("SELECT pg_advisory_xact_lock({br_c}, {br_k})"))?;
                    if merge_us > 0 {
                        std::thread::sleep(Duration::from_micros(merge_us));
                    }
                    client.query_one(
                        &commit_lock_first_stmt,
                        &[
                            &branch_id,
                            &commit_id,
                            &project_id,
                            &root_id,
                            &base_layer_id,
                            &hint_grp,
                            &hint_body,
                        ],
                    )?;
                } else {
                    // Old CAS mode: lock branch row, check expected head, fail if moved
                    client.batch_execute(&format!(
                        "SELECT 1 FROM {schema}.branch WHERE branch_id = decode('{}','hex') FOR NO KEY UPDATE",
                        branch_id.iter().map(|b| format!("{b:02x}")).collect::<String>()
                    ))?;
                    let cur_head: Option<Vec<u8>> = client
                        .query_one(
                            &format!(
                                "SELECT head_commit_id FROM {schema}.branch WHERE branch_id = $1"
                            ),
                            &[&branch_id],
                        )?
                        .get(0);
                    if cur_head != cached_head {
                        cached_head = cur_head;
                        client.batch_execute("ROLLBACK")?;
                        stats.failed_attempts += 1;
                        return Ok(());
                    }
                    client.query_one(
                        &commit_lock_first_stmt,
                        &[
                            &branch_id,
                            &commit_id,
                            &project_id,
                            &root_id,
                            &base_layer_id,
                            &hint_grp,
                            &hint_body,
                        ],
                    )?;
                    cached_head = Some(commit_id.clone());
                }
                client.batch_execute("COMMIT")?;
                stats.commits += 1;
                stats.bytes_written += 1024;
                stats
                    .latencies_us
                    .push(commit_t0.elapsed().as_micros() as u64);
                Ok(())
            })();

            match res {
                Ok(()) if lock_first || cached_head.as_deref() == Some(commit_id.as_slice()) => {
                    break
                }
                Ok(()) => continue, // CAS retry
                Err(e) => {
                    let _ = client.batch_execute("ROLLBACK");
                    let code = e.code().map(|c| c.code()).unwrap_or("");
                    match code {
                        "40P01" => stats.deadlocks += 1,
                        "55P03" => stats.lock_timeouts += 1,
                        _ => stats.other_errors += 1,
                    }
                    stats.failed_attempts += 1;
                    break;
                }
            }
        }
    }

    end_bar.wait();
    stats
}

struct NoisePipeline<'a>(
    Vec<(
        Pin<Box<dyn Future<Output = Result<(), tokio_postgres::Error>> + 'a>>,
        bool,
    )>,
    Option<tokio_postgres::Error>,
);

impl<'a> Future for NoisePipeline<'a> {
    type Output = Result<(), tokio_postgres::Error>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let mut all_done = true;
        for (fut, done) in this.0.iter_mut() {
            if *done {
                continue;
            }
            match fut.as_mut().poll(cx) {
                Poll::Ready(Ok(())) => *done = true,
                Poll::Ready(Err(e)) => {
                    *done = true;
                    if this.1.is_none() {
                        this.1 = Some(e);
                    }
                }
                Poll::Pending => all_done = false,
            }
        }
        if all_done {
            match this.1.take() {
                None => Poll::Ready(Ok(())),
                Some(e) => Poll::Ready(Err(e)),
            }
        } else {
            Poll::Pending
        }
    }
}

/// 1-RTT pipelined `advisory-lock-first` commit worker using `tokio-postgres`.
///
/// Packs + Rows execute BEFORE `pg_advisory_xact_lock(branch_key)` on the
/// server, and the locked critical section (`branch_key` -> read head + insert
/// commit/lineage/advance/epoch/hints -> `COMMIT`) runs with zero extra network
/// round-trips inside the Branch lock (or 1 RTT after `merge_us` when modeling
/// an in-lock incremental merge).
#[allow(clippy::too_many_arguments)]
fn run_commit_worker_pipelined(
    url: String,
    schema: String,
    worker_id: u64,
    pack_id_base: i64,
    project_id: Vec<u8>,
    base_layer_id: Vec<u8>,
    branch_id: Vec<u8>,
    slim_mode: u8,
    merge_us: u64,
    stop: Arc<AtomicBool>,
    start_bar: Arc<Barrier>,
    end_bar: Arc<Barrier>,
) -> GroupStats {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");

    rt.block_on(async move {
        let (client, connection) = tokio_postgres::connect(&url, tokio_postgres::NoTls)
            .await
            .expect("worker connect");
        tokio::spawn(async move {
            let _ = connection.await;
        });
        client
            .batch_execute(&format!(
                "SET search_path TO {schema}, pg_catalog; SET lock_timeout TO 2000;"
            ))
            .await
            .expect("set search_path");

        let (sl_c, sl_k) = store_lane_key(&schema);
        let (br_c, br_k) = branch_key(&schema, &branch_id);

        let begin_stmt = client
            .prepare("BEGIN ISOLATION LEVEL READ COMMITTED")
            .await
            .unwrap();
        let sl_lock_stmt = client
            .prepare("SELECT pg_advisory_xact_lock_shared($1::int4, $2::int4)")
            .await
            .unwrap();
        let br_lock_stmt = client
            .prepare("SELECT pg_advisory_xact_lock($1::int4, $2::int4)")
            .await
            .unwrap();
        let end_stmt = client.prepare("COMMIT").await.unwrap();

        let pack_stmt = client
            .prepare(&format!(
                "INSERT INTO {schema}.pack (pack_id,domain,digest,length,body,directory)                  SELECT * FROM unnest($1::bigint[],$2::bigint[],$3::bytea[],$4::bigint[],$5::bytea[],$6::bytea[])                  ON CONFLICT (pack_id) DO NOTHING"
            ))
            .await
            .unwrap();
        let logical_inc = if slim_mode >= 3 { ", logical=logical+256" } else { "" };
        let rows_stmt = client
            .prepare(&format!(
                "WITH ins AS (INSERT INTO {schema}.object_location(object_id,role,canonical_length,pack_id,group_number,record_number,ancestors) SELECT n.i,n.r,n.l,n.p,n.g,n.c,''::bytea FROM unnest($1::bytea[],$2::bigint[],$3::bigint[],$4::bigint[],$5::bigint[],$6::bigint[]) n(i,r,l,p,g,c) ON CONFLICT (object_id) DO NOTHING RETURNING canonical_length), added AS (SELECT COALESCE(SUM(canonical_length),0)::bigint AS n FROM ins) UPDATE {schema}.store_totals SET canonical=canonical+added.n, stored=stored+$7::bigint, metadata=metadata+$8::bigint{logical_inc} FROM added WHERE store_totals.id=1+(abs(pg_backend_pid())%64) AND (added.n<>0 OR $7::bigint<>0 OR $8::bigint<>0)"
            ))
            .await
            .unwrap();
        let hint_stmt = client
            .prepare(&format!(
                "INSERT INTO {schema}.binding_hint_block(grp,seq,body) VALUES ($1::bigint, nextval('{schema}.binding_hint_seq'), $2::bytea)"
            ))
            .await
            .unwrap();
        let commit_sql = match slim_mode {
            0 => format!(
                "WITH cur AS (SELECT head_commit_id FROM {schema}.branch WHERE branch_id=$1::bytea), serial AS (SELECT nextval('{schema}.history_serial_seq') AS n), ins_c AS (INSERT INTO {schema}.\"commit\" (commit_id,layer_stack_id,root_id,parent_commit_id,base_layer_id,second_parent_id,branch_id,via,message,merged_from_id,created_ms,logical,new_canonical,new_stored,new_metadata,lww,displaced_id,history_serial,attempt,caller) SELECT $2::bytea,$3::bytea,$4::bytea,cur.head_commit_id,$5::bytea,NULL::bytea,$1::bytea,1,'bench',NULL::bytea,1,256,3328,1024,512,''::bytea,NULL::bytea,serial.n,NULL::bytea,'bench' FROM cur, serial RETURNING commit_id, parent_commit_id), lin_base AS (INSERT INTO {schema}.commit_lineage (commit_id,run,depth,newest,merged) SELECT c.commit_id, c.commit_id, 1, l.height, NULL::bytea FROM ins_c c JOIN {schema}.layer_lineage l ON l.layer_id=$5::bytea WHERE c.parent_commit_id IS NULL RETURNING 1), parent_lin AS (SELECT c.commit_id, l.run, l.depth+1 AS depth, l.newest FROM ins_c c JOIN {schema}.commit_lineage l ON l.commit_id=c.parent_commit_id WHERE c.parent_commit_id IS NOT NULL), lin_try AS (INSERT INTO {schema}.commit_lineage (commit_id,run,depth,newest,merged) SELECT p.commit_id, p.run, p.depth, p.newest, NULL::bytea FROM parent_lin p WHERE NOT EXISTS (SELECT 1 FROM {schema}.commit_lineage x WHERE x.run=p.run AND x.depth=p.depth) ON CONFLICT (run, depth) DO NOTHING RETURNING 1), lin_fb AS (INSERT INTO {schema}.commit_lineage (commit_id,run,depth,newest,merged) SELECT p.commit_id, p.commit_id, p.depth, p.newest, NULL::bytea FROM parent_lin p WHERE NOT EXISTS (SELECT 1 FROM lin_try) RETURNING 1), adv AS (UPDATE {schema}.branch SET head_commit_id=$2::bytea WHERE branch_id=$1::bytea RETURNING 1), ep AS (SELECT 1 FROM {schema}.project_epoch WHERE layer_stack_id=$3::bytea FOR SHARE), h AS (INSERT INTO {schema}.binding_hint_block(grp,seq,body) VALUES ($6::bigint, nextval('{schema}.binding_hint_seq'), $7::bytea) RETURNING 1) SELECT (SELECT count(*) FROM adv) + (SELECT count(*) FROM ep) + (SELECT count(*) FROM h) + (SELECT count(*) FROM lin_base) + (SELECT count(*) FROM lin_try) + (SELECT count(*) FROM lin_fb)"
            ),
            1 => format!(
                "WITH cur AS (SELECT head_commit_id FROM {schema}.branch WHERE branch_id=$1::bytea), ins_c AS (INSERT INTO {schema}.\"commit\" (commit_id,layer_stack_id,root_id,parent_commit_id,base_layer_id,second_parent_id,branch_id,via,message,merged_from_id,created_ms,logical,new_canonical,new_stored,new_metadata,lww,displaced_id,history_serial,attempt,caller) SELECT $2::bytea,$3::bytea,$4::bytea,cur.head_commit_id,$5::bytea,NULL::bytea,$1::bytea,1,'bench',NULL::bytea,1,256,3328,1024,512,''::bytea,NULL::bytea,nextval('{schema}.history_serial_seq'),NULL::bytea,'bench' FROM cur RETURNING commit_id, parent_commit_id), lin_base AS (INSERT INTO {schema}.commit_lineage (commit_id,run,depth,newest,merged) SELECT c.commit_id, c.commit_id, 1, l.height, NULL::bytea FROM ins_c c JOIN {schema}.layer_lineage l ON l.layer_id=$5::bytea WHERE c.parent_commit_id IS NULL RETURNING 1), parent_lin AS (SELECT c.commit_id, l.run, l.depth+1 AS depth, l.newest FROM ins_c c JOIN {schema}.commit_lineage l ON l.commit_id=c.parent_commit_id WHERE c.parent_commit_id IS NOT NULL), lin_try AS (INSERT INTO {schema}.commit_lineage (commit_id,run,depth,newest,merged) SELECT p.commit_id, p.run, p.depth, p.newest, NULL::bytea FROM parent_lin p ON CONFLICT (run, depth) DO NOTHING RETURNING 1), lin_fb AS (INSERT INTO {schema}.commit_lineage (commit_id,run,depth,newest,merged) SELECT p.commit_id, p.commit_id, p.depth, p.newest, NULL::bytea FROM parent_lin p WHERE NOT EXISTS (SELECT 1 FROM lin_try) RETURNING 1), adv AS (UPDATE {schema}.branch SET head_commit_id=$2::bytea WHERE branch_id=$1::bytea RETURNING 1), ep AS (SELECT 1 FROM {schema}.project_epoch WHERE layer_stack_id=$3::bytea FOR SHARE) SELECT (SELECT count(*) FROM adv) + (SELECT count(*) FROM ep) + (SELECT count(*) FROM lin_base) + (SELECT count(*) FROM lin_try) + (SELECT count(*) FROM lin_fb)"
            ),
            _ => format!(
                "WITH cur AS (SELECT head_commit_id FROM {schema}.branch WHERE branch_id=$1::bytea), ins_c AS (INSERT INTO {schema}.\"commit\" (commit_id,layer_stack_id,root_id,parent_commit_id,base_layer_id,second_parent_id,branch_id,via,message,merged_from_id,created_ms,logical,new_canonical,new_stored,new_metadata,lww,displaced_id,history_serial,attempt,caller) SELECT $2::bytea,$3::bytea,$4::bytea,cur.head_commit_id,$5::bytea,NULL::bytea,$1::bytea,1,'bench',NULL::bytea,1,256,3328,1024,512,''::bytea,NULL::bytea,nextval('{schema}.history_serial_seq'),NULL::bytea,'bench' FROM cur RETURNING commit_id), lin AS (INSERT INTO {schema}.commit_lineage (commit_id,run,depth,newest,merged) SELECT c.commit_id, c.commit_id, 1, 0, NULL::bytea FROM ins_c c RETURNING 1), adv AS (UPDATE {schema}.branch SET head_commit_id=$2::bytea WHERE branch_id=$1::bytea RETURNING 1), ep AS (SELECT 1 FROM {schema}.project_epoch WHERE layer_stack_id=$3::bytea FOR SHARE) SELECT (SELECT count(*) FROM adv) + (SELECT count(*) FROM ep) + (SELECT count(*) FROM lin)"
            ),
        };
        let commit_lock_first_stmt = client.prepare(&commit_sql).await.unwrap();

        let body = vec![0x42u8; 512];
        let digest = Sha256::digest(&body).to_vec();
        let dir = body[..24].to_vec();
        let hint_body = vec![0x02u8; 32];
        let pack_domains = vec![0i64, 1i64];
        let pack_lengths = vec![512i64, 512i64];
        let pack_digests = vec![digest.clone(), digest];
        let pack_bodies = vec![body.clone(), body];
        let pack_dirs = vec![dir.clone(), dir];
        let obj_roles = vec![1i64; 13];
        let obj_canon = vec![256i64; 13];
        let obj_groups = vec![0i64; 13];
        let obj_recs: Vec<i64> = (0..13).collect();
        let hint_grp = (worker_id % 16) as i64;

        let mut stats = GroupStats::default();
        let mut seq = 0u64;

        start_bar.wait();

        while !stop.load(Ordering::Relaxed) {
            seq += 1;
            let p0 = pack_id_base + (seq as i64) * 2;
            let p1 = p0 + 1;
            let pack_ids = vec![p0, p1];
            let obj_ids: Vec<Vec<u8>> = (0..13u64).map(|o| id32(0x55, worker_id, seq, o)).collect();
            let obj_packs: Vec<i64> = (0..13).map(|o| if o % 2 == 0 { p0 } else { p1 }).collect();
            let commit_id = id33(18, worker_id, seq);
            let root_id = id32(0x41, worker_id, seq, 0);

            let stored_b = 1024i64;
            let meta_b = 512i64;
            let sl_params: [&(dyn tokio_postgres::types::ToSql + Sync); 2] = [&sl_c, &sl_k];
            let br_params: [&(dyn tokio_postgres::types::ToSql + Sync); 2] = [&br_c, &br_k];
            let pack_params: [&(dyn tokio_postgres::types::ToSql + Sync); 6] = [
                &pack_ids, &pack_domains, &pack_digests, &pack_lengths, &pack_bodies, &pack_dirs,
            ];
            let row_params: [&(dyn tokio_postgres::types::ToSql + Sync); 8] = [
                &obj_ids, &obj_roles, &obj_canon, &obj_packs, &obj_groups, &obj_recs, &stored_b, &meta_b,
            ];
            let hint_params: [&(dyn tokio_postgres::types::ToSql + Sync); 2] = [&hint_grp, &hint_body];
            let commit_params_full: [&(dyn tokio_postgres::types::ToSql + Sync); 7] = [
                &branch_id, &commit_id, &project_id, &root_id, &base_layer_id, &hint_grp, &hint_body,
            ];
            let commit_params_slim: [&(dyn tokio_postgres::types::ToSql + Sync); 5] = [
                &branch_id, &commit_id, &project_id, &root_id, &base_layer_id,
            ];

            let commit_t0 = Instant::now();
            let res: Result<(), tokio_postgres::Error> = if merge_us == 0 && slim_mode == 0 {
                let f_begin = client.execute(&begin_stmt, &[]);
                let f_sl = client.execute(&sl_lock_stmt, &sl_params);
                let f_pack = client.execute(&pack_stmt, &pack_params);
                let f_rows = client.execute(&rows_stmt, &row_params);
                let f_br = client.execute(&br_lock_stmt, &br_params);
                let f_commit = client.query_one(&commit_lock_first_stmt, &commit_params_full);
                let f_end = client.execute(&end_stmt, &[]);

                let futs: Vec<(Pin<Box<dyn Future<Output = Result<(), tokio_postgres::Error>> + '_>>, bool)> = vec![
                    (Box::pin(async { f_begin.await.map(|_| ()) }), false),
                    (Box::pin(async { f_sl.await.map(|_| ()) }), false),
                    (Box::pin(async { f_pack.await.map(|_| ()) }), false),
                    (Box::pin(async { f_rows.await.map(|_| ()) }), false),
                    (Box::pin(async { f_br.await.map(|_| ()) }), false),
                    (Box::pin(async { f_commit.await.map(|_| ()) }), false),
                    (Box::pin(async { f_end.await.map(|_| ()) }), false),
                ];
                NoisePipeline(futs, None).await
            } else if merge_us == 0 {
                let f_begin = client.execute(&begin_stmt, &[]);
                let f_sl = client.execute(&sl_lock_stmt, &sl_params);
                let f_pack = client.execute(&pack_stmt, &pack_params);
                let f_rows = client.execute(&rows_stmt, &row_params);
                let f_hint = client.execute(&hint_stmt, &hint_params);
                let f_br = client.execute(&br_lock_stmt, &br_params);
                let f_commit = client.query_one(&commit_lock_first_stmt, &commit_params_slim);
                let f_end = client.execute(&end_stmt, &[]);

                let futs: Vec<(Pin<Box<dyn Future<Output = Result<(), tokio_postgres::Error>> + '_>>, bool)> = vec![
                    (Box::pin(async { f_begin.await.map(|_| ()) }), false),
                    (Box::pin(async { f_sl.await.map(|_| ()) }), false),
                    (Box::pin(async { f_pack.await.map(|_| ()) }), false),
                    (Box::pin(async { f_rows.await.map(|_| ()) }), false),
                    (Box::pin(async { f_hint.await.map(|_| ()) }), false),
                    (Box::pin(async { f_br.await.map(|_| ()) }), false),
                    (Box::pin(async { f_commit.await.map(|_| ()) }), false),
                    (Box::pin(async { f_end.await.map(|_| ()) }), false),
                ];
                NoisePipeline(futs, None).await
            } else {
                // Phase 1: upload packs + rows BEFORE acquiring branch_key, then acquire branch_key (1 RTT)
                let p1_res = {
                    let f_begin = client.execute(&begin_stmt, &[]);
                    let f_sl = client.execute(&sl_lock_stmt, &sl_params);
                    let f_pack = client.execute(&pack_stmt, &pack_params);
                    let f_rows = client.execute(&rows_stmt, &row_params);
                    let f_br = client.execute(&br_lock_stmt, &br_params);
                    let futs: Vec<(Pin<Box<dyn Future<Output = Result<(), tokio_postgres::Error>> + '_>>, bool)> = vec![
                        (Box::pin(async { f_begin.await.map(|_| ()) }), false),
                        (Box::pin(async { f_sl.await.map(|_| ()) }), false),
                        (Box::pin(async { f_pack.await.map(|_| ()) }), false),
                        (Box::pin(async { f_rows.await.map(|_| ()) }), false),
                        (Box::pin(async { f_br.await.map(|_| ()) }), false),
                    ];
                    NoisePipeline(futs, None).await
                };
                match p1_res {
                    Err(e) => Err(e),
                    Ok(()) => {
                        tokio::time::sleep(Duration::from_micros(merge_us)).await;
                        let f_commit = client.query_one(&commit_lock_first_stmt, &commit_params_full);
                        let f_end = client.execute(&end_stmt, &[]);
                        let futs: Vec<(Pin<Box<dyn Future<Output = Result<(), tokio_postgres::Error>> + '_>>, bool)> = vec![
                            (Box::pin(async { f_commit.await.map(|_| ()) }), false),
                            (Box::pin(async { f_end.await.map(|_| ()) }), false),
                        ];
                        NoisePipeline(futs, None).await
                    }
                }
            };

            match res {
                Ok(()) => {
                    stats.commits += 1;
                    stats.bytes_written += 1024;
                    stats.latencies_us.push(commit_t0.elapsed().as_micros() as u64);
                }
                Err(e) => {
                    let _ = client.batch_execute("ROLLBACK").await;
                    let code = e.code().map(|c| c.code()).unwrap_or("");
                    match code {
                        "40P01" => stats.deadlocks += 1,
                        "55P03" => stats.lock_timeouts += 1,
                        _ => stats.other_errors += 1,
                    }
                    stats.failed_attempts += 1;
                }
            }
        }

        end_bar.wait();
        stats
    })
}

/// Runs one Noise writer (N1..N5) on its own Branch.
#[allow(clippy::too_many_arguments)]
fn run_noise_worker(
    url: String,
    schema: String,
    noise_kind: String,
    worker_id: u64,
    pack_id_base: i64,
    project_id: Vec<u8>,
    base_layer_id: Vec<u8>,
    branch_id: Vec<u8>,
    stop: Arc<AtomicBool>,
    start_bar: Arc<Barrier>,
    end_bar: Arc<Barrier>,
) -> GroupStats {
    let mut client = postgres::Client::connect(&url, postgres::NoTls).expect("noise connect");
    client
        .batch_execute(&format!(
            "SET search_path TO {schema}, pg_catalog; SET lock_timeout TO 5000;"
        ))
        .expect("set search_path");

    let (sl_c, sl_k) = store_lane_key(&schema);
    let (br_c, br_k) = branch_key(&schema, &branch_id);
    let (ba_c, ba_k) = barrier_key(&schema);

    // 4 MiB chunk per upload (kept within disk budget on PKUlab115 while exercising WAL + TOAST heavily)
    let big_len: usize = 4 * 1024 * 1024;
    let big_body: Vec<u8> = (0..big_len)
        .map(|i| ((i.wrapping_mul(17) ^ (i >> 5)) & 0xff) as u8)
        .collect();
    let big_digest = Sha256::digest(&big_body).to_vec();
    let big_dir = big_body[..24].to_vec();

    let pack_stmt = client
        .prepare(&format!(
            "INSERT INTO {schema}.pack (pack_id,domain,digest,length,body,directory) \
             VALUES ($1, 1, $2, $3, $4, $5) ON CONFLICT (pack_id) DO NOTHING"
        ))
        .unwrap();
    let row_stmt = client
        .prepare(&format!(
            "WITH ins AS ( \
               INSERT INTO {schema}.object_location(object_id,role,canonical_length,pack_id,group_number,record_number,ancestors) \
               VALUES ($1, 1, $2, $3, 0, 0, ''::bytea) ON CONFLICT (object_id) DO NOTHING RETURNING canonical_length), \
             added AS (SELECT COALESCE(SUM(canonical_length),0)::bigint AS n FROM ins) \
             UPDATE {schema}.store_totals SET canonical=canonical+added.n, stored=stored+$4::bigint \
             FROM added WHERE store_totals.id=1+(abs(pg_backend_pid())%64)"
        ))
        .unwrap();

    let _ = (&project_id, &base_layer_id);
    let mut stats = GroupStats::default();
    let mut seq = 0u64;
    let mut logged_errs = 0u32;

    start_bar.wait();

    while !stop.load(Ordering::Relaxed) {
        seq += 1;
        let pid = pack_id_base + (seq as i64);
        let oid = id32(0x99, worker_id, seq, 0);
        let t0 = Instant::now();
        let res: Result<(), postgres::Error> = match noise_kind.as_str() {
            "n1" => (|| {
                // N1: Big save —4 MiB pack + row in one lock-free TX
                client.batch_execute(&format!(
                    "BEGIN; SELECT pg_advisory_xact_lock_shared({sl_c}, {sl_k})"
                ))?;
                client.execute(
                    &pack_stmt,
                    &[&pid, &big_digest, &(big_len as i64), &big_body, &big_dir],
                )?;
                client.execute(
                    &row_stmt,
                    &[&oid, &(big_len as i32), &pid, &(big_len as i64)],
                )?;
                client.batch_execute("COMMIT")?;
                stats.bytes_written += big_len as u64;
                Ok(())
            })(),
            "n2" => (|| {
                // N2: Slow uploader —open TX with 400ms trickle delay during pack upload, NO Branch lock
                client.batch_execute(&format!(
                    "BEGIN; SELECT pg_advisory_xact_lock_shared({sl_c}, {sl_k})"
                ))?;
                client.execute(
                    &pack_stmt,
                    &[&pid, &big_digest, &(big_len as i64), &big_body, &big_dir],
                )?;
                std::thread::sleep(Duration::from_millis(400));
                client.execute(
                    &row_stmt,
                    &[&oid, &(big_len as i32), &pid, &(big_len as i64)],
                )?;
                client.batch_execute("COMMIT")?;
                stats.bytes_written += big_len as u64;
                Ok(())
            })(),
            "n3-old" => (|| {
                // N3-old (e47b99ab7): slow merge in fallback holds shared barrier + store_lane FOR UPDATE!
                client.batch_execute(&format!(
                    "BEGIN; SELECT 1 FROM {schema}.store_lane WHERE id=1 FOR UPDATE; SELECT pg_advisory_xact_lock_shared({ba_c}, {ba_k})"
                ))?;
                std::thread::sleep(Duration::from_millis(300));
                client.batch_execute("COMMIT")?;
                Ok(())
            })(),
            "n3-new" => (|| {
                // N3-new (new HEAD): slow merge holds ONLY store_lane_shared + its own per-Branch advisory lock!
                client.batch_execute(&format!(
                    "BEGIN; SELECT pg_advisory_xact_lock_shared({sl_c}, {sl_k}); SELECT pg_advisory_xact_lock({br_c}, {br_k})"
                ))?;
                std::thread::sleep(Duration::from_millis(300));
                client.batch_execute("COMMIT")?;
                Ok(())
            })(),
            "n4-old" | "n4-new" => (|| {
                // N4: exclusive store_lane holder (LayerStack removal / Mode::Write) locking all 64 store_totals shards!
                client.batch_execute(&format!(
                    "BEGIN; SELECT 1 FROM {schema}.store_lane WHERE id=1 FOR UPDATE; SELECT pg_advisory_xact_lock({sl_c}, {sl_k})"
                ))?;
                std::thread::sleep(Duration::from_millis(150));
                client.batch_execute(&format!(
                    "SELECT 1 FROM {schema}.store_totals ORDER BY id FOR UPDATE"
                ))?;
                client.batch_execute("COMMIT")?;
                std::thread::sleep(Duration::from_millis(300));
                Ok(())
            })(),
            "n5" => (|| {
                // N5: anti-pattern holding per-Branch lock BEFORE uploading 4 MiB + 300ms delay (only blocks its own Branch!)
                client.batch_execute(&format!(
                    "BEGIN; SELECT pg_advisory_xact_lock_shared({sl_c}, {sl_k}); SELECT pg_advisory_xact_lock({br_c}, {br_k})"
                ))?;
                client.execute(
                    &pack_stmt,
                    &[&pid, &big_digest, &(big_len as i64), &big_body, &big_dir],
                )?;
                std::thread::sleep(Duration::from_millis(300));
                client.execute(
                    &row_stmt,
                    &[&oid, &(big_len as i32), &pid, &(big_len as i64)],
                )?;
                client.batch_execute("COMMIT")?;
                stats.bytes_written += big_len as u64;
                Ok(())
            })(),
            other => panic!("unknown noise kind: {other}"),
        };
        match res {
            Ok(()) => {
                stats.commits += 1;
                stats.latencies_us.push(t0.elapsed().as_micros() as u64);
            }
            Err(e) => {
                if logged_errs < 3 {
                    eprintln!("[noise:{noise_kind}:w{worker_id}] error: {e}");
                    logged_errs += 1;
                }
                let _ = client.batch_execute("ROLLBACK");
                let code = e.code().map(|c| c.code()).unwrap_or("");
                match code {
                    "40P01" => stats.deadlocks += 1,
                    "55P03" => stats.lock_timeouts += 1,
                    _ => stats.other_errors += 1,
                }
            }
        }
    }

    end_bar.wait();
    stats
}

pub fn run(args: &[String]) {
    let mut url = std::env::var("LAYERFS_TEST_POSTGRES_URL").unwrap_or_default();
    let mut suite = "hot-branch".to_owned();
    let mut strategy = "advisory-lock-first".to_owned();
    let mut writers = 32usize;
    let mut small_writers = 32usize;
    let mut hot_writers = 8usize;
    let mut noise = "none".to_owned();
    let mut noise_writers = 0usize;
    let mut merge_us = 0u64;
    let mut duration_secs = 6u64;
    let mut label = "noise_bench".to_owned();

    let mut i = 0;
    while i < args.len() {
        let next = |idx: &mut usize| -> String {
            *idx += 1;
            args.get(*idx).expect("missing flag value").clone()
        };
        match args[i].as_str() {
            "--url" => url = next(&mut i),
            "--suite" => suite = next(&mut i),
            "--strategy" => strategy = next(&mut i),
            "--writers" => writers = next(&mut i).parse().unwrap(),
            "--small-writers" => small_writers = next(&mut i).parse().unwrap(),
            "--hot-writers" => hot_writers = next(&mut i).parse().unwrap(),
            "--noise" => noise = next(&mut i),
            "--noise-writers" => noise_writers = next(&mut i).parse().unwrap(),
            "--merge-us" => merge_us = next(&mut i).parse().unwrap(),
            "--duration-secs" => duration_secs = next(&mut i).parse().unwrap(),
            "--label" => label = next(&mut i),
            other => panic!("unknown flag: {other}"),
        }
        i += 1;
    }
    assert!(!url.is_empty(), "set --url or LAYERFS_TEST_POSTGRES_URL");

    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    let schema = format!("nb_{}_{}", std::process::id(), ts % 1_000_000);
    let mut admin = postgres::Client::connect(&url, postgres::NoTls).expect("admin connect");

    let total_branches = if suite == "hot-branch" {
        1
    } else {
        small_writers + 1 + noise_writers
    };
    let (project_id, base_layer_id, branches) = seed_store(&mut admin, &schema, total_branches);

    let total_threads = if suite == "hot-branch" {
        writers
    } else {
        small_writers + hot_writers + if noise == "none" { 0 } else { noise_writers }
    };

    let stop = Arc::new(AtomicBool::new(false));
    let start_bar = Arc::new(Barrier::new(total_threads + 1));
    let end_bar = Arc::new(Barrier::new(total_threads + 1));
    let waits: Arc<Mutex<BTreeMap<String, u64>>> = Arc::new(Mutex::new(BTreeMap::new()));
    let wait_total = Arc::new(AtomicU64::new(0));

    let mon_stop = stop.clone();
    let mon_url = url.clone();
    let mon_waits = waits.clone();
    let mon_total = wait_total.clone();
    let mon_h = std::thread::spawn(move || {
        let Ok(mut mon) = postgres::Client::connect(&mon_url, postgres::NoTls) else {
            return;
        };
        while !mon_stop.load(Ordering::Relaxed) {
            if let Ok(rows) = mon.query(
                "SELECT COALESCE(wait_event_type || ':' || wait_event, 'CPU:Running') \
                 FROM pg_stat_activity \
                 WHERE datname = current_database() AND pid <> pg_backend_pid() AND state = 'active'",
                &[],
            ) {
                let mut m = mon_waits.lock().unwrap();
                for r in rows {
                    let ev: String = r.get(0);
                    *m.entry(ev).or_insert(0) += 1;
                    mon_total.fetch_add(1, Ordering::Relaxed);
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    });

    let mut group_a_handles = Vec::new();
    let mut group_b_handles = Vec::new();
    let mut noise_handles = Vec::new();

    if suite == "hot-branch" {
        let slim_mode: u8 = match strategy.as_str() {
            "slim" => 1,
            "slim-cached-lin" => 2,
            "slim-no-trig" => 3,
            _ => 0,
        };
        let lock_first = matches!(
            strategy.as_str(),
            "advisory-lock-first" | "slim" | "slim-cached-lin" | "slim-no-trig"
        );
        for w in 0..writers {
            let h = std::thread::spawn({
                let (u, s, p, l, b, st, sb, eb) = (
                    url.clone(),
                    schema.clone(),
                    project_id.clone(),
                    base_layer_id.clone(),
                    branches[0].clone(),
                    stop.clone(),
                    start_bar.clone(),
                    end_bar.clone(),
                );
                move || {
                    run_commit_worker(
                        u,
                        s,
                        w as u64 + 1,
                        10_000 + (w as i64) * 100_000,
                        p,
                        l,
                        b,
                        lock_first,
                        slim_mode,
                        false,
                        false,
                        merge_us,
                        st,
                        sb,
                        eb,
                    )
                }
            });
            group_b_handles.push(h);
        }
    } else {
        let old_n4 = noise == "n4-old";
        let old_n3 = noise == "n3-old";
        for w in 0..small_writers {
            let h = std::thread::spawn({
                let (u, s, p, l, b, st, sb, eb) = (
                    url.clone(),
                    schema.clone(),
                    project_id.clone(),
                    base_layer_id.clone(),
                    branches[w].clone(),
                    stop.clone(),
                    start_bar.clone(),
                    end_bar.clone(),
                );
                move || {
                    run_commit_worker(
                        u,
                        s,
                        w as u64 + 1,
                        10_000 + (w as i64) * 100_000,
                        p,
                        l,
                        b,
                        true,
                        0,
                        old_n4,
                        old_n3,
                        0,
                        st,
                        sb,
                        eb,
                    )
                }
            });
            group_a_handles.push(h);
        }
        let hot_branch = branches[small_writers].clone();
        for w in 0..hot_writers {
            let wid = small_writers + w;
            let h = std::thread::spawn({
                let (u, s, p, l, b, st, sb, eb) = (
                    url.clone(),
                    schema.clone(),
                    project_id.clone(),
                    base_layer_id.clone(),
                    hot_branch.clone(),
                    stop.clone(),
                    start_bar.clone(),
                    end_bar.clone(),
                );
                move || {
                    run_commit_worker(
                        u,
                        s,
                        wid as u64 + 1,
                        10_000 + (wid as i64) * 100_000,
                        p,
                        l,
                        b,
                        true,
                        0,
                        old_n4,
                        old_n3,
                        merge_us,
                        st,
                        sb,
                        eb,
                    )
                }
            });
            group_b_handles.push(h);
        }
        if noise != "none" {
            for w in 0..noise_writers {
                let wid = small_writers + hot_writers + w;
                let nb = branches[small_writers + 1 + w].clone();
                let nk = noise.clone();
                let h = std::thread::spawn({
                    let (u, s, p, l, st, sb, eb) = (
                        url.clone(),
                        schema.clone(),
                        project_id.clone(),
                        base_layer_id.clone(),
                        stop.clone(),
                        start_bar.clone(),
                        end_bar.clone(),
                    );
                    move || {
                        run_noise_worker(
                            u,
                            s,
                            nk,
                            wid as u64 + 1,
                            50_000_000 + (w as i64) * 100_000,
                            p,
                            l,
                            nb,
                            st,
                            sb,
                            eb,
                        )
                    }
                });
                noise_handles.push(h);
            }
        }
    }

    start_bar.wait();
    let t0 = Instant::now();
    let (wal_b0, wal_s0) = query_wal(&mut admin);
    std::thread::sleep(Duration::from_secs(duration_secs));
    stop.store(true, Ordering::SeqCst);
    end_bar.wait();
    let elapsed = t0.elapsed().as_secs_f64();
    let (wal_b1, wal_s1) = query_wal(&mut admin);
    let _ = mon_h.join();

    let mut ga = GroupStats::default();
    for h in group_a_handles {
        ga.merge(h.join().unwrap());
    }
    let mut gb = GroupStats::default();
    for h in group_b_handles {
        gb.merge(h.join().unwrap());
    }
    let mut gn = GroupStats::default();
    for h in noise_handles {
        gn.merge(h.join().unwrap());
    }
    ga.latencies_us.sort_unstable();
    gb.latencies_us.sort_unstable();

    let (totals_ok, orphans, dup_obj, dup_ser) = verify_invariants(&mut admin, &schema);
    let _ = admin.batch_execute(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE"));

    let wal_mb_s = ((wal_b1 - wal_b0).max(0) as f64 / (1024.0 * 1024.0)) / elapsed;
    let wal_syncs = (wal_s1 - wal_s0).max(0);
    let noise_mb_s = (gn.bytes_written as f64 / (1024.0 * 1024.0)) / elapsed;
    let mut top_w: Vec<(String, u64)> = waits
        .lock()
        .unwrap()
        .iter()
        .map(|(k, v)| (k.clone(), *v))
        .collect();
    top_w.sort_by(|a, b| b.1.cmp(&a.1));
    let wt = wait_total.load(Ordering::Relaxed).max(1) as f64;
    let waits_str: Vec<String> = top_w
        .into_iter()
        .take(5)
        .map(|(k, v)| format!("{k}={:.1}%", (v as f64 * 100.0) / wt))
        .collect();

    println!(
        "JSON:{{\"label\":\"{}\",\"suite\":\"{}\",\"strategy\":\"{}\",\"noise\":\"{}\",\"noise_writers\":{},\
         \"elapsed_s\":{:.3},\
         \"ga_cps\":{:.1},\"ga_p50\":{:.2},\"ga_p99\":{:.2},\"ga_max\":{:.2},\"ga_deadlocks\":{},\"ga_timeouts\":{},\
         \"gb_cps\":{:.1},\"gb_p50\":{:.2},\"gb_p99\":{:.2},\"gb_max\":{:.2},\"gb_failed_per_ok\":{:.2},\"gb_deadlocks\":{},\"gb_timeouts\":{},\
         \"noise_ops\":{},\"noise_mb_s\":{:.2},\"noise_deadlocks\":{},\"noise_timeouts\":{},\
         \"wal_mb_s\":{:.2},\"wal_syncs\":{},\"waits\":\"{}\",\
         \"totals_ok\":{},\"orphans\":{},\"dup_obj\":{},\"dup_ser\":{}}}",
        label,
        suite,
        strategy,
        noise,
        noise_writers,
        elapsed,
        ga.commits as f64 / elapsed,
        pct(&ga.latencies_us, 0.50),
        pct(&ga.latencies_us, 0.99),
        max_ms(&ga.latencies_us),
        ga.deadlocks,
        ga.lock_timeouts,
        gb.commits as f64 / elapsed,
        pct(&gb.latencies_us, 0.50),
        pct(&gb.latencies_us, 0.99),
        max_ms(&gb.latencies_us),
        if gb.commits > 0 { gb.failed_attempts as f64 / gb.commits as f64 } else { 0.0 },
        gb.deadlocks,
        gb.lock_timeouts,
        gn.commits,
        noise_mb_s,
        gn.deadlocks,
        gn.lock_timeouts,
        wal_mb_s,
        wal_syncs,
        waits_str.join(","),
        totals_ok,
        orphans,
        dup_obj,
        dup_ser
    );
}
