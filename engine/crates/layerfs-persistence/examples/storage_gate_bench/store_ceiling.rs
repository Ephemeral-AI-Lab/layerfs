//! Precomputed PostgreSQL Store ceiling benchmark (`#389` concurrency model).
//!
//! Eliminates client-side Commit construction (CDC, hashing, compression, pack
//! sealing, daemon FIFO queueing) by pre-building all payloads and SQL
//! parameters in RAM before the measurement window starts, then driving the
//! exact LayerFS fused-Commit SQL pipeline directly over `C` independent
//! PostgreSQL connections (pipelined 1 RTT per Commit via `tokio-postgres`).
//!
//! Supports both `v6-main` (schema 6 `store_lane` serialized baseline) and
//! `v7-pr1298` (schema 7 per-Branch `FOR NO KEY UPDATE`, 64-shard
//! `store_totals`, lock-free `history_serial_seq` / `binding_hint_seq`),
//! covering model tags T1鈥揟8 and verifying all 4 post-run correctness
//! invariants.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

/// One statement of a pipelined transaction, and whether it has finished.
type PipelinedStep<'a> = (
    Pin<Box<dyn Future<Output = Result<(), tokio_postgres::Error>> + 'a>>,
    bool,
);

use sha2::{Digest, Sha256};
use tokio_postgres::types::ToSql;
use tokio_postgres::NoTls;

const SCHEMA_V6: &str = include_str!("../../sql/upgrade/postgresql/v6/schema.sql");
/// Schema 7 as #1298 shipped it: this bench models that release.
const SCHEMA_V7: &str = include_str!("../../sql/upgrade/postgresql/v7/schema.sql");
const SCHEMA_GC: &str = include_str!("../../sql/postgresql/schema/gc.sql");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    V6Main,
    V7Pr1298,
}

impl Mode {
    fn parse(s: &str) -> Self {
        match s {
            "v6-main" => Self::V6Main,
            "v7-pr1298" => Self::V7Pr1298,
            other => panic!("unknown --mode {other}, expected v6-main | v7-pr1298"),
        }
    }
    fn as_str(self) -> &'static str {
        match self {
            Self::V6Main => "v6-main",
            Self::V7Pr1298 => "v7-pr1298",
        }
    }
}

struct Config {
    url: String,
    mode: Mode,
    connections: usize,
    branches: usize,
    projects: usize,
    packs_per_commit: usize,
    objects_per_commit: usize,
    pack_bytes: usize,
    overlap_pct: usize,
    prepopulate_objects: usize,
    read_lookups: usize,
    delta_base_reads: usize,
    duration_secs: u64,
    label: String,
    keep_schema: bool,
    mix_lab: bool,
}

fn parse_args(args: &[String]) -> Config {
    let mut cfg = Config {
        url: std::env::var("LAYERFS_TEST_POSTGRES_URL").unwrap_or_default(),
        mode: Mode::V7Pr1298,
        connections: 16,
        branches: 16,
        projects: 1,
        packs_per_commit: 2,
        objects_per_commit: 13,
        pack_bytes: 512,
        overlap_pct: 0,
        prepopulate_objects: 0,
        read_lookups: 0,
        delta_base_reads: 0,
        duration_secs: 6,
        label: "store_ceiling".to_owned(),
        keep_schema: false,
        mix_lab: false,
    };
    let mut i = 0;
    while i < args.len() {
        let next = |idx: &mut usize| -> String {
            *idx += 1;
            args.get(*idx).expect("missing flag value").clone()
        };
        match args[i].as_str() {
            "--url" => cfg.url = next(&mut i),
            "--mode" => cfg.mode = Mode::parse(&next(&mut i)),
            "--connections" => cfg.connections = next(&mut i).parse().unwrap(),
            "--branches" => cfg.branches = next(&mut i).parse().unwrap(),
            "--projects" => cfg.projects = next(&mut i).parse().unwrap(),
            "--packs" => cfg.packs_per_commit = next(&mut i).parse().unwrap(),
            "--objects" => cfg.objects_per_commit = next(&mut i).parse().unwrap(),
            "--pack-bytes" => cfg.pack_bytes = next(&mut i).parse().unwrap(),
            "--overlap-pct" => cfg.overlap_pct = next(&mut i).parse().unwrap(),
            "--prepopulate-objects" => cfg.prepopulate_objects = next(&mut i).parse().unwrap(),
            "--read-lookups" => cfg.read_lookups = next(&mut i).parse().unwrap(),
            "--delta-base-reads" => cfg.delta_base_reads = next(&mut i).parse().unwrap(),
            "--duration-secs" => cfg.duration_secs = next(&mut i).parse().unwrap(),
            "--label" => cfg.label = next(&mut i),
            "--keep-schema" => cfg.keep_schema = true,
            "--mix-profile" => {
                let m = next(&mut i);
                assert_eq!(m, "lab");
                cfg.mix_lab = true;
            }
            other => panic!("unknown flag: {other}"),
        }
        i += 1;
    }
    assert!(
        !cfg.url.is_empty(),
        "set --url or LAYERFS_TEST_POSTGRES_URL"
    );
    assert!(cfg.connections >= 1);
    assert!(cfg.branches >= 1);
    assert!(cfg.projects >= 1);
    assert!(cfg.packs_per_commit >= 1);
    assert!(cfg.pack_bytes >= 32, "pack.length CHECK requires >= 32");
    cfg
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

#[allow(dead_code)]
fn store_lane_key(schema: &str) -> (i32, i32) {
    let hash = schema.bytes().fold(0x811c_9dc5_u32, |h, b| {
        (h ^ u32::from(b)).wrapping_mul(0x0100_0193)
    });
    (0x4c46_534c, hash as i32)
}

fn branch_advisory_key(schema: &str, branch: &[u8]) -> (i32, i32) {
    let hash = schema
        .bytes()
        .chain(std::iter::once(0u8))
        .chain(branch.iter().copied())
        .fold(0x811c_9dc5_u32, |h, b| {
            (h ^ u32::from(b)).wrapping_mul(0x0100_0193)
        });
    (0x4c46_4252, hash as i32)
}

fn key64(oid: &[u8]) -> i64 {
    let mut buf = [0u8; 8];
    buf.copy_from_slice(&oid[..8]);
    i64::from_be_bytes(buf)
}

/// Polls a batch of homogeneous futures concurrently so `tokio-postgres`
/// pipelines all queued statements in a single TCP flush (1 RTT per Commit).
struct PipelineBatch<F, E>(Vec<(F, bool)>, Option<(usize, E)>);

impl<F, T, E> Future for PipelineBatch<F, E>
where
    F: Future<Output = Result<T, E>> + Unpin,
    E: Unpin,
{
    type Output = Result<(), (usize, E)>;
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let mut all_done = true;
        for (idx, (fut, done)) in this.0.iter_mut().enumerate() {
            if *done {
                continue;
            }
            match Pin::new(fut).poll(cx) {
                Poll::Ready(Ok(_)) => *done = true,
                Poll::Ready(Err(e)) => {
                    *done = true;
                    if this.1.is_none() {
                        this.1 = Some((idx, e));
                    }
                }
                Poll::Pending => all_done = false,
            }
        }
        if all_done {
            match this.1.take() {
                None => Poll::Ready(Ok(())),
                Some(err) => Poll::Ready(Err(err)),
            }
        } else {
            Poll::Pending
        }
    }
}

#[allow(dead_code)]
struct PrebuiltStep {
    attempt: String,
    pack_ids: Vec<i64>,
    pack_domains: Vec<i64>,
    pack_digests: Vec<Vec<u8>>,
    pack_lengths: Vec<i64>,
    pack_bodies: Vec<Vec<u8>>,
    pack_dirs: Vec<Vec<u8>>,
    stored_total: i64,
    metadata_total: i64,
    obj_ids: Vec<Vec<u8>>,
    obj_roles: Vec<i64>,
    obj_canon: Vec<i64>,
    obj_packs: Vec<i64>,
    obj_groups: Vec<i64>,
    obj_recs: Vec<i64>,
    obj_keys: Vec<i64>,
    obj_bases: Vec<Option<Vec<u8>>>,
    obj_base_keys: Vec<Option<i64>>,
    commit_id: Vec<u8>,
    root_id: Vec<u8>,
    hint_grps: Vec<i64>,
    hint_bodies: Vec<Vec<u8>>,
    lookup_ids: Vec<Vec<u8>>,
    base_pack_ids: Vec<i64>,
}

struct WorkerSetup {
    worker_idx: usize,
    branch_id: Vec<u8>,
    project_id: Vec<u8>,
    base_layer_id: Vec<u8>,
    initial_root_id: Vec<u8>,
    steps: Vec<PrebuiltStep>,
}

struct WorkerStats {
    commits: u64,
    objects: u64,
    stored_bytes: u64,
    races: u64,
    errors: u64,
    latencies_us: Vec<u64>,
}

fn cpu_time_ms() -> f64 {
    if let Ok(stat) = std::fs::read_to_string("/proc/self/stat") {
        if let Some(rparen) = stat.rfind(')') {
            let fields: Vec<&str> = stat[rparen + 2..].split_whitespace().collect();
            if fields.len() > 13 {
                let utime: u64 = fields[11].parse().unwrap_or(0);
                let stime: u64 = fields[12].parse().unwrap_or(0);
                return (utime + stime) as f64 * 10.0; // USER_HZ=100 => 10 ms/tick
            }
        }
    }
    0.0
}

fn read_pg_cpu_jiffies(admin: &mut postgres::Client) -> u64 {
    let mut total = 0u64;
    let Ok(rows) = admin.query("SELECT pid FROM pg_stat_activity", &[]) else {
        return 0;
    };
    for row in rows {
        let pid: i32 = row.get(0);
        if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            if let Some(rparen) = stat.rfind(')') {
                let fields: Vec<&str> = stat[rparen + 2..].split_whitespace().collect();
                if fields.len() > 13 {
                    let utime: u64 = fields[11].parse().unwrap_or(0);
                    let stime: u64 = fields[12].parse().unwrap_or(0);
                    total += utime + stime;
                }
            }
        }
    }
    total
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

fn query_db_stats(client: &mut postgres::Client) -> (i64, i64, i64, i64) {
    let row = client
        .query_one(
            "SELECT xact_commit::bigint, xact_rollback::bigint, blks_read::bigint, blks_hit::bigint \
             FROM pg_stat_database WHERE datname = current_database()",
            &[],
        )
        .unwrap();
    (row.get(0), row.get(1), row.get(2), row.get(3))
}

fn percentile(sorted: &[u64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = (((sorted.len() - 1) as f64) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)] as f64 / 1000.0
}

pub fn run(args: &[String]) {
    let cfg = parse_args(args);
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    let schema = format!(
        "sc_{}_{}_{}",
        if cfg.mode == Mode::V6Main { "v6" } else { "v7" },
        std::process::id(),
        ts % 1_000_000
    );

    let mut admin = postgres::Client::connect(&cfg.url, postgres::NoTls).expect("admin connect");
    admin
        .batch_execute(&format!(
            "DROP SCHEMA IF EXISTS {schema} CASCADE; CREATE SCHEMA {schema}; SET search_path TO {schema}, pg_catalog;"
        ))
        .expect("create schema");
    let ddl = match cfg.mode {
        Mode::V6Main => SCHEMA_V6,
        Mode::V7Pr1298 => SCHEMA_V7,
    };
    admin.batch_execute(ddl).expect("load store ddl");
    admin.batch_execute(SCHEMA_GC).expect("load gc ddl");

    // Seed authority metadata so generation fence = 1 and pre-allocated pack_id/ordinal bounds pass doctor.
    let catalog_id = id32(0x10, 1, 0, 0);
    let binding_key = b"store-ceiling-bench".to_vec();
    let init_serial = (cfg.projects as i64) + 1;
    let schema_ver = if cfg.mode == Mode::V6Main { 6i64 } else { 7i64 };
    admin
        .execute(
            &format!(
                "INSERT INTO {schema}.history_meta \
                 (id, catalog_id, catalog_incarnation, binding_key, identity_format, schema_version, \
                  next_history_serial, schema_source, schema_definition) \
                 VALUES (1, $1, 1, $2, 3, $3, $4, 'bench', 'bench')"
            ),
            &[&catalog_id, &binding_key, &schema_ver, &init_serial],
        )
        .expect("seed history_meta");
    if cfg.mode == Mode::V7Pr1298 {
        admin
            .execute(
                &format!("SELECT setval('{schema}.history_serial_seq', $1, false)"),
                &[&init_serial],
            )
            .expect("seed history_serial_seq");
    }
    admin
        .execute(
            &format!(
                "INSERT INTO {schema}.store_policy \
                 (id, schema_version, format_profile, small_file_threshold_bytes, \
                  whole_file_delta_max_depth, chunk_delta_max_depth, metadata_delta_max_depth, \
                  next_pack_id, next_ordinal) \
                 VALUES (1, $1, 1, 131072, 16, 16, 16, 2000000000, 2000000000)"
            ),
            &[&schema_ver],
        )
        .expect("seed store_policy");

    // Seed P projects and B branches inside one transaction (DEFERRABLE FKs).
    let mut projects = Vec::with_capacity(cfg.projects);
    {
        let mut tx = admin.transaction().expect("seed tx");
        let empty_bytes: Vec<u8> = Vec::new();
        let scope_id = id32(0x11, 1, 0, 0);
        let profile_id = id32(0x12, 1, 0, 0);
        for p in 0..cfg.projects {
            let pid = id17(49, p as u64 + 1);
            let lid = id33(50, p as u64 + 1, 0);
            let rid = id32(0x22, p as u64 + 1, 0, 0);
            let serial = (p as i64) + 1;
            let pname = format!("p{p}");
            tx.execute(
                &format!(
                    "INSERT INTO {schema}.layer_stack (layer_stack_id, name, scope_id, profile_id, head_layer_id) \
                     VALUES ($1, $2, $3, $4, $5)"
                ),
                &[&pid, &pname, &scope_id, &profile_id, &lid],
            )
            .expect("seed layer_stack");
            tx.execute(
                &format!(
                    "INSERT INTO {schema}.layer (layer_id, layer_stack_id, parent_layer_id, root_id, \
                     source_branch_id, logical, overwrote, source_commit_id, history_serial) \
                     VALUES ($1, $2, NULL, $3, NULL, 0, $4, NULL, $5)"
                ),
                &[&lid, &pid, &rid, &empty_bytes, &serial],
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
                &format!(
                    "INSERT INTO {schema}.project_epoch (layer_stack_id, epoch) VALUES ($1, 1)"
                ),
                &[&pid],
            )
            .expect("seed project_epoch");
            projects.push((pid, lid, rid));
        }
        tx.commit().expect("commit projects");
    }

    let mut branches = Vec::with_capacity(cfg.branches);
    for b in 0..cfg.branches {
        let bid = id17(17, b as u64 + 1);
        let bname = format!("b{b}");
        let (pid, lid, rid) = &projects[b % projects.len()];
        admin
            .execute(
                &format!(
                    "INSERT INTO {schema}.branch (branch_id, layer_stack_id, name, base_layer_id, head_commit_id) \
                     VALUES ($1, $2, $3, $4, NULL)"
                ),
                &[&bid, pid, &bname, lid],
            )
            .expect("seed branch");
        branches.push((bid, pid.clone(), lid.clone(), rid.clone()));
    }

    // Optional T2/T8 base pack + pre-populated object_location rows.
    let mut existing_oids: Vec<Vec<u8>> = Vec::new();
    let mut existing_base_packs: Vec<i64> = Vec::new();
    let need_base = cfg.prepopulate_objects > 0 || cfg.read_lookups > 0 || cfg.delta_base_reads > 0;
    if need_base {
        let base_pack_count = cfg.delta_base_reads.clamp(1, 32);
        let base_body = vec![0x5Au8; cfg.pack_bytes.max(4096)];
        let base_digest = Sha256::digest(&base_body).to_vec();
        let base_dir = base_body[..24].to_vec();
        let mut total_base_stored = 0i64;
        for idx in 0..base_pack_count {
            let pid = (idx as i64) + 1;
            admin
                .execute(
                    &format!(
                        "INSERT INTO {schema}.pack (pack_id, domain, digest, length, body, directory) \
                         VALUES ($1, 1, $2, $3, $4, $5)"
                    ),
                    &[&pid, &base_digest, &(base_body.len() as i64), &base_body, &base_dir],
                )
                .expect("seed base pack");
            total_base_stored += base_body.len() as i64;
            existing_base_packs.push(pid);
        }
        admin
            .execute(
                &format!("UPDATE {schema}.store_totals SET stored = stored + $1 WHERE id = 1"),
                &[&total_base_stored],
            )
            .expect("account base packs");

        let seed_objs = cfg.prepopulate_objects.max(cfg.read_lookups * 4);
        if seed_objs > 0 {
            let t0 = Instant::now();
            // Bulk insert synthetic objects via generate_series (server-side, fast, low RAM).
            let batch_sql = format!(
                "INSERT INTO {schema}.object_location \
                 (object_id, role, canonical_length, pack_id, group_number, record_number, ancestors) \
                 SELECT decode(md5('prepop-' || g::text) || md5('prepop2-' || g::text), 'hex'), \
                        1, 256, 1, (g % 256)::smallint, ((g / 256) % 8190)::smallint, ''::bytea \
                 FROM generate_series(1, $1::bigint) g \
                 ON CONFLICT DO NOTHING"
            );
            admin
                .execute(&batch_sql, &[&(seed_objs as i64)])
                .expect("prepopulate objects");
            admin
                .execute(
                    &format!(
                        "UPDATE {schema}.store_totals SET canonical = canonical + \
                         (SELECT COALESCE(SUM(canonical_length),0)::bigint FROM {schema}.object_location) \
                         WHERE id = 1"
                    ),
                    &[],
                )
                .expect("account prepopulated canonical");
            admin
                .batch_execute(&format!(
                    "ANALYZE {schema}.object_location; ANALYZE {schema}.pack;"
                ))
                .expect("analyze");
            let idx_bytes: i64 = admin
                .query_one(
                    &format!(
                        "SELECT COALESCE(pg_indexes_size('{schema}.object_location'), 0)::bigint"
                    ),
                    &[],
                )
                .unwrap()
                .get(0);
            eprintln!(
                "Prepopulated {} objects in {:.2}s (object_location index size = {:.1} MB)",
                seed_objs,
                t0.elapsed().as_secs_f64(),
                idx_bytes as f64 / (1024.0 * 1024.0)
            );
            // Fetch a small sample of existing object_ids for T8 lookups.
            if cfg.read_lookups > 0 {
                let sample_n = (cfg.read_lookups * 8).min(seed_objs) as i64;
                for row in admin
                    .query(
                        &format!("SELECT object_id FROM {schema}.object_location LIMIT $1"),
                        &[&sample_n],
                    )
                    .unwrap()
                {
                    existing_oids.push(row.get(0));
                }
            }
        }
    }

    // Pre-build commit payloads per connection (kept compact in memory: ring of pre-built bodies + unique IDs per step).
    let max_steps_per_worker: usize = if cfg.pack_bytes >= 1_048_576 {
        80
    } else if cfg.pack_bytes >= 65_536 {
        500
    } else {
        6000
    };
    let template_body: Vec<u8> = (0..cfg.pack_bytes)
        .map(|i| ((i.wrapping_mul(31) ^ (i >> 3)) & 0xff) as u8)
        .collect();
    let template_digest = Sha256::digest(&template_body).to_vec();
    let template_hint = vec![0x02u8; 32];

    let mut workers_setup = Vec::with_capacity(cfg.connections);
    let base_pack_id_start: i64 = 1000;
    for w in 0..cfg.connections {
        let (bid, pid, lid, rid) = &branches[w % branches.len()];
        let mut steps = Vec::with_capacity(max_steps_per_worker);
        for s in 0..max_steps_per_worker {
            let step_u64 = s as u64;
            let w_u64 = w as u64;
            let mut pack_ids = Vec::with_capacity(cfg.packs_per_commit);
            let mut pack_domains = Vec::with_capacity(cfg.packs_per_commit);
            let mut pack_digests = Vec::with_capacity(cfg.packs_per_commit);
            let mut pack_lengths = Vec::with_capacity(cfg.packs_per_commit);
            let mut pack_bodies = Vec::with_capacity(cfg.packs_per_commit);
            let mut pack_dirs = Vec::with_capacity(cfg.packs_per_commit);
            let mut stored_total = 0i64;
            let mut metadata_total = 0i64;
            for p_idx in 0..cfg.packs_per_commit {
                let pack_id = base_pack_id_start
                    + ((w as i64) * (max_steps_per_worker as i64) + (s as i64))
                        * (cfg.packs_per_commit as i64)
                    + (p_idx as i64);
                let domain = if p_idx == 0 { 0i64 } else { 1i64 };
                let body = if cfg.mix_lab {
                    let bucket = (s * 37 + w * 13) % 100;
                    let sz = if domain == 0 {
                        if bucket < 89 {
                            455
                        } else if bucket < 96 {
                            2048
                        } else {
                            4096
                        }
                    } else if bucket < 89 {
                        220 // ~675 B total stored (p50 file commit)
                    } else if bucket < 96 {
                        18_432 // ~20 KiB workspace commit
                    } else if bucket < 99 {
                        1_536 // ~3.5 KiB merge
                    } else {
                        1_048_576 // 1% heavy-tail spike
                    };
                    (0..sz)
                        .map(|k: usize| ((k.wrapping_mul(31) ^ (s + w)) & 0xff) as u8)
                        .collect()
                } else if domain == 0 && cfg.pack_bytes > 262_144 {
                    template_body[..4096].to_vec()
                } else {
                    template_body.clone()
                };
                let digest = if body.len() == template_body.len() {
                    template_digest.clone()
                } else {
                    Sha256::digest(&body).to_vec()
                };
                let len = body.len() as i64;
                stored_total += len;
                if domain == 0 {
                    metadata_total += len;
                }
                pack_ids.push(pack_id);
                pack_domains.push(domain);
                pack_digests.push(digest);
                pack_lengths.push(len);
                pack_dirs.push(body[..24].to_vec());
                pack_bodies.push(body);
            }

            let overlap_count = (cfg.objects_per_commit * cfg.overlap_pct) / 100;
            let mut obj_ids = Vec::with_capacity(cfg.objects_per_commit);
            let mut obj_roles = Vec::with_capacity(cfg.objects_per_commit);
            let mut obj_canon = Vec::with_capacity(cfg.objects_per_commit);
            let mut obj_packs = Vec::with_capacity(cfg.objects_per_commit);
            let mut obj_groups = Vec::with_capacity(cfg.objects_per_commit);
            let mut obj_recs = Vec::with_capacity(cfg.objects_per_commit);
            let mut obj_keys = Vec::with_capacity(cfg.objects_per_commit);
            let mut obj_bases = Vec::with_capacity(cfg.objects_per_commit);
            let mut obj_base_keys = Vec::with_capacity(cfg.objects_per_commit);
            for o_idx in 0..cfg.objects_per_commit {
                let oid = if o_idx < overlap_count {
                    // T3: shared across all concurrent writers on the same step!
                    id32(0x77, step_u64, o_idx as u64, 0)
                } else {
                    id32(0x55, w_u64, step_u64, o_idx as u64)
                };
                let k = key64(&oid);
                obj_ids.push(oid);
                obj_roles.push(1);
                obj_canon.push(256);
                obj_packs.push(pack_ids[o_idx % pack_ids.len()]);
                obj_groups.push(0);
                obj_recs.push((o_idx % 8190) as i64);
                obj_keys.push(k);
                obj_bases.push(None);
                obj_base_keys.push(None);
            }

            let mut lookup_ids = Vec::with_capacity(cfg.read_lookups);
            if !existing_oids.is_empty() {
                for l in 0..cfg.read_lookups {
                    lookup_ids.push(existing_oids[(w * 7 + s + l) % existing_oids.len()].clone());
                }
            }
            let mut base_pack_ids = Vec::with_capacity(cfg.delta_base_reads);
            if !existing_base_packs.is_empty() {
                for d in 0..cfg.delta_base_reads {
                    base_pack_ids
                        .push(existing_base_packs[(w + s + d) % existing_base_packs.len()]);
                }
            }

            steps.push(PrebuiltStep {
                attempt: format!("a-{w}-{s}"),
                pack_ids,
                pack_domains,
                pack_digests,
                pack_lengths,
                pack_bodies,
                pack_dirs,
                stored_total,
                metadata_total,
                obj_ids,
                obj_roles,
                obj_canon,
                obj_packs,
                obj_groups,
                obj_recs,
                obj_keys,
                obj_bases,
                obj_base_keys,
                commit_id: id33(18, w_u64, step_u64 + 1),
                root_id: id32(0x41, w_u64, step_u64 + 1, 0),
                hint_grps: vec![(w % 16) as i64],
                hint_bodies: vec![template_hint.clone()],
                lookup_ids,
                base_pack_ids,
            });
        }
        workers_setup.push(WorkerSetup {
            worker_idx: w,
            branch_id: bid.clone(),
            project_id: pid.clone(),
            base_layer_id: lid.clone(),
            initial_root_id: rid.clone(),
            steps,
        });
    }

    let stop = Arc::new(AtomicBool::new(false));
    let start_barrier = Arc::new(Barrier::new(cfg.connections + 1));
    let finish_barrier = Arc::new(Barrier::new(cfg.connections + 1));
    let wait_events: Arc<Mutex<BTreeMap<String, u64>>> = Arc::new(Mutex::new(BTreeMap::new()));
    let active_samples = Arc::new(AtomicU64::new(0));

    // Background wait-event sampler thread.
    let sampler_stop = stop.clone();
    let sampler_url = cfg.url.clone();
    let sampler_events = wait_events.clone();
    let sampler_samples = active_samples.clone();
    let sampler_handle = std::thread::spawn(move || {
        let Ok(mut mon) = postgres::Client::connect(&sampler_url, postgres::NoTls) else {
            return;
        };
        while !sampler_stop.load(Ordering::Relaxed) {
            if let Ok(rows) = mon.query(
                "SELECT COALESCE(wait_event_type || ':' || wait_event, 'CPU:Running') AS ev \
                 FROM pg_stat_activity \
                 WHERE datname = current_database() AND pid <> pg_backend_pid() AND state = 'active'",
                &[],
            ) {
                let mut map = sampler_events.lock().unwrap();
                for row in rows {
                    let ev: String = row.get(0);
                    *map.entry(ev).or_insert(0) += 1;
                    sampler_samples.fetch_add(1, Ordering::Relaxed);
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    });

    let mode = cfg.mode;
    let url = cfg.url.clone();
    let single_branch_contention = cfg.branches < cfg.connections;

    let mut handles = Vec::with_capacity(cfg.connections);
    for setup in workers_setup {
        let schema = schema.clone();
        let url = url.clone();
        let stop = stop.clone();
        let barrier = start_barrier.clone();
        let end_barrier = finish_barrier.clone();
        let h = std::thread::spawn(move || -> WorkerStats {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio rt");
            rt.block_on(run_worker(
                mode,
                &url,
                &schema,
                setup,
                single_branch_contention,
                stop,
                barrier,
                end_barrier,
            ))
        });
        handles.push(h);
    }

    // Wait until all C connections are connected and statements prepared.
    start_barrier.wait();
    let t_start = Instant::now();
    let cpu_start_ms = cpu_time_ms();
    let pg_cpu_start = read_pg_cpu_jiffies(&mut admin);
    let (wal_b0, wal_s0) = query_wal(&mut admin);
    let (xc0, xr0, br0, bh0) = query_db_stats(&mut admin);

    std::thread::sleep(Duration::from_secs(cfg.duration_secs));
    stop.store(true, Ordering::SeqCst);
    finish_barrier.wait();
    let elapsed = t_start.elapsed().as_secs_f64();
    let cpu_end_ms = cpu_time_ms();
    let pg_cpu_end = read_pg_cpu_jiffies(&mut admin);
    let (wal_b1, wal_s1) = query_wal(&mut admin);
    let (xc1, xr1, br1, bh1) = query_db_stats(&mut admin);

    let mut all_lats = Vec::new();
    let mut total_commits = 0u64;
    let mut total_objects = 0u64;
    let mut total_stored = 0u64;
    let mut total_races = 0u64;
    let mut total_errors = 0u64;
    for h in handles {
        let st = h.join().expect("worker join");
        total_commits += st.commits;
        total_objects += st.objects;
        total_stored += st.stored_bytes;
        total_races += st.races;
        total_errors += st.errors;
        all_lats.extend(st.latencies_us);
    }
    let _ = sampler_handle.join();

    // Post-run 4-invariant correctness verification (#4 in concurrency model).
    let (totals_ok, orphan_locators, dup_objects, dup_serials) =
        verify_invariants(&mut admin, &schema);

    if !cfg.keep_schema {
        let _ = admin.batch_execute(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE"));
    }

    all_lats.sort_unstable();
    let cps = total_commits as f64 / elapsed;
    let ops = total_objects as f64 / elapsed;
    let stored_mb_s = (total_stored as f64 / (1024.0 * 1024.0)) / elapsed;
    let wal_bytes = (wal_b1 - wal_b0).max(0);
    let wal_syncs = (wal_s1 - wal_s0).max(0);
    let wal_mb_s = (wal_bytes as f64 / (1024.0 * 1024.0)) / elapsed;
    let commits_per_sync = if wal_syncs > 0 {
        total_commits as f64 / wal_syncs as f64
    } else {
        0.0
    };
    let client_cpu_cores = ((cpu_end_ms - cpu_start_ms) / 1000.0) / elapsed;
    // Linux USER_HZ is 100 ticks/sec.
    let pg_cpu_cores = ((pg_cpu_end.saturating_sub(pg_cpu_start)) as f64 / 100.0) / elapsed;

    let mut top_waits: Vec<(String, u64)> = wait_events
        .lock()
        .unwrap()
        .iter()
        .map(|(k, v)| (k.clone(), *v))
        .collect();
    top_waits.sort_by(|a, b| b.1.cmp(&a.1));
    let total_w = active_samples.load(Ordering::Relaxed).max(1) as f64;
    let wait_summary: Vec<String> = top_waits
        .into_iter()
        .take(5)
        .map(|(k, v)| format!("{k}={:.1}%", (v as f64 * 100.0) / total_w))
        .collect();

    println!(
        "JSON:{{\"label\":\"{}\",\"mode\":\"{}\",\"connections\":{},\"branches\":{},\"projects\":{},\
         \"packs\":{},\"objects\":{},\"pack_bytes\":{},\"overlap_pct\":{},\"prepop\":{},\
         \"read_lookups\":{},\"delta_reads\":{},\"elapsed_s\":{:.3},\"commits\":{},\
         \"commits_per_sec\":{:.1},\"objects_per_sec\":{:.1},\"ordinals_per_sec_est\":{:.0},\"stored_mb_s\":{:.2},\
         \"p50_ms\":{:.2},\"p95_ms\":{:.2},\"p99_ms\":{:.2},\"races\":{},\"errors\":{},\
         \"wal_mb_s\":{:.2},\"wal_syncs\":{},\"commits_per_sync\":{:.2},\
         \"xact_commit\":{},\"xact_rollback\":{},\"blks_read\":{},\"blks_hit\":{},\
         \"client_cpu_cores\":{:.2},\"pg_cpu_cores\":{:.2},\"waits\":\"{}\",\
         \"totals_ok\":{},\"orphan_locators\":{},\"dup_objects\":{},\"dup_serials\":{}}}",
        cfg.label,
        cfg.mode.as_str(),
        cfg.connections,
        cfg.branches,
        cfg.projects,
        cfg.packs_per_commit,
        cfg.objects_per_commit,
        cfg.pack_bytes,
        cfg.overlap_pct,
        cfg.prepopulate_objects,
        cfg.read_lookups,
        cfg.delta_base_reads,
        elapsed,
        total_commits,
        cps,
        ops,
        cps * 273.0,
        stored_mb_s,
        percentile(&all_lats, 0.50),
        percentile(&all_lats, 0.95),
        percentile(&all_lats, 0.99),
        total_races,
        total_errors,
        wal_mb_s,
        wal_syncs,
        commits_per_sync,
        (xc1 - xc0).max(0),
        (xr1 - xr0).max(0),
        (br1 - br0).max(0),
        (bh1 - bh0).max(0),
        client_cpu_cores,
        pg_cpu_cores,
        wait_summary.join(","),
        totals_ok,
        orphan_locators,
        dup_objects,
        dup_serials
    );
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
                   (SELECT COALESCE(SUM(length),0)::bigint FROM {schema}.pack WHERE domain=0) AS totals_ok, \
                 (SELECT count(*)::bigint FROM {schema}.object_location l \
                  WHERE NOT EXISTS (SELECT 1 FROM {schema}.pack p WHERE p.pack_id = l.pack_id)) AS orphans, \
                 (SELECT (count(*) - count(DISTINCT object_id))::bigint FROM {schema}.object_location) AS dup_obj, \
                 (SELECT (count(*) - count(DISTINCT history_serial))::bigint FROM {schema}.\"commit\") AS dup_ser"
            ),
            &[],
        )
        .expect("verify invariants");
    (row.get(0), row.get(1), row.get(2), row.get(3))
}

#[allow(clippy::too_many_arguments)]
async fn run_worker(
    mode: Mode,
    url: &str,
    schema: &str,
    setup: WorkerSetup,
    shared_branch: bool,
    stop: Arc<AtomicBool>,
    barrier: Arc<Barrier>,
    end_barrier: Arc<Barrier>,
) -> WorkerStats {
    let (client, connection) = match tokio_postgres::connect(url, NoTls).await {
        Ok(pair) => pair,
        Err(_) => {
            barrier.wait();
            end_barrier.wait();
            return WorkerStats {
                commits: 0,
                objects: 0,
                stored_bytes: 0,
                races: 0,
                errors: 1,
                latencies_us: Vec::new(),
            };
        }
    };
    tokio::spawn(async move {
        let _ = connection.await;
    });
    client
        .batch_execute(&format!("SET search_path TO {schema}, pg_catalog"))
        .await
        .unwrap();

    // Prepare exact LayerFS fused-Commit SQL statements once before measurement.
    let begin_stmt = client.prepare("BEGIN").await.unwrap();
    let commit_tx_stmt = client.prepare("COMMIT").await.unwrap();
    let rollback_stmt = client.prepare("ROLLBACK").await.unwrap();
    let (sl_class, sl_key) = store_lane_key(schema);
    let fence_sql = match mode {
        Mode::V6Main => format!(
            "SELECT CASE WHEN catalog_incarnation = 1 \
             THEN set_config('layerfs.attempt', $1::text, true) ELSE (1/(id - id))::text END \
             FROM {schema}.history_meta WHERE id=1"
        ),
        Mode::V7Pr1298 => format!(
            "SELECT CASE WHEN catalog_incarnation = 1 \
             THEN (SELECT set_config('layerfs.attempt', $1::text, true) FROM (SELECT pg_advisory_xact_lock_shared({sl_class}, {sl_key})) l) \
             ELSE (1/(id - id))::text END \
             FROM {schema}.history_meta WHERE id=1"
        ),
    };
    let fence_stmt = client.prepare(&fence_sql).await.unwrap();

    let (br_class, br_key) = branch_advisory_key(schema, &setup.branch_id);
    let lock_stmt = match mode {
        Mode::V6Main => client
            .prepare(&format!(
                "SELECT 1 FROM {schema}.store_lane WHERE id=1 FOR UPDATE"
            ))
            .await
            .unwrap(),
        Mode::V7Pr1298 => client
            .prepare(&format!(
                "SELECT pg_advisory_xact_lock({br_class}, {br_key})"
            ))
            .await
            .unwrap(),
    };

    let pack_sql = match mode {
        Mode::V6Main => format!(
            "INSERT INTO {schema}.pack (pack_id,domain,digest,length,body,directory) \
             SELECT * FROM unnest($1::bigint[],$2::bigint[],$3::bytea[],$4::bigint[],$5::bytea[],$6::bytea[]) \
             WHERE 1/(current_setting('layerfs.attempt',true) IS NOT DISTINCT FROM $7::text)::int=1"
        ),
        Mode::V7Pr1298 => format!(
            "INSERT INTO {schema}.pack (pack_id,domain,digest,length,body,directory) \
             SELECT * FROM unnest($1::bigint[],$2::bigint[],$3::bytea[],$4::bigint[],$5::bytea[],$6::bytea[]) \
             WHERE 1/(current_setting('layerfs.attempt',true) IS NOT DISTINCT FROM $7::text)::int=1 \
             ON CONFLICT (pack_id) DO NOTHING"
        ),
    };
    let pack_stmt = client.prepare(&pack_sql).await.unwrap();

    let rows_sql = match mode {
        Mode::V6Main => format!(
            "WITH ins AS ( \
               INSERT INTO {schema}.object_location(object_id,role,canonical_length,pack_id,group_number,record_number,ancestors) \
               SELECT n.i,n.r,n.l,n.p,n.g,n.c,''::bytea \
               FROM unnest($1::bytea[],$2::bigint[],$3::bigint[],$4::bigint[],$5::bigint[],$6::bigint[],$9::bigint[]) n(i,r,l,p,g,c,k) \
               WHERE NOT EXISTS (SELECT 1 FROM {schema}.object_location x \
                 WHERE ('x'||encode(substring(x.object_id FROM 1 FOR 8),'hex'))::bit(64)::bigint = n.k \
                   AND x.object_id=n.i OFFSET 0) \
               RETURNING canonical_length), \
             added AS (SELECT COALESCE(SUM(canonical_length),0)::bigint AS n FROM ins) \
             UPDATE {schema}.store_totals SET canonical=canonical+added.n, stored=stored+$7::bigint, metadata=metadata+$8::bigint \
             FROM added WHERE store_totals.id=1 AND (added.n<>0 OR $7::bigint<>0 OR $8::bigint<>0)"
        ),
        Mode::V7Pr1298 => format!(
            "WITH ins AS ( \
               INSERT INTO {schema}.object_location(object_id,role,canonical_length,pack_id,group_number,record_number,ancestors) \
               SELECT n.i,n.r,n.l,n.p,n.g,n.c,''::bytea \
               FROM unnest($1::bytea[],$2::bigint[],$3::bigint[],$4::bigint[],$5::bigint[],$6::bigint[]) n(i,r,l,p,g,c) \
               ON CONFLICT (object_id) DO NOTHING \
               RETURNING canonical_length), \
             added AS (SELECT COALESCE(SUM(canonical_length),0)::bigint AS n FROM ins) \
             UPDATE {schema}.store_totals SET canonical=canonical+added.n, stored=stored+$7::bigint, metadata=metadata+$8::bigint \
             FROM added WHERE store_totals.id=1+(abs(pg_backend_pid())%64) AND (added.n<>0 OR $7::bigint<>0 OR $8::bigint<>0)"
        ),
    };
    let rows_stmt = client.prepare(&rows_sql).await.unwrap();

    let head_stmt = client
        .prepare(&format!(
            "SELECT CASE WHEN NOT x.unmoved THEN (1/(x.n - x.n))::text \
             ELSE set_config('layerfs.epoch', x.epoch::text, true) END \
             FROM (SELECT EXISTS (SELECT 1 FROM {schema}.branch b WHERE b.branch_id=$1::bytea \
               AND b.layer_stack_id=$2::bytea AND b.base_layer_id=$3::bytea AND b.head_commit_id IS NOT DISTINCT FROM $4::bytea \
               AND NOT EXISTS (SELECT 1 FROM {schema}.branch_retired r WHERE r.branch_id=b.branch_id)) AS unmoved, \
               (SELECT p.epoch FROM {schema}.project_epoch p WHERE p.layer_stack_id=$2::bytea) AS epoch, \
               (SELECT count(*) FROM {schema}.project_epoch p WHERE p.layer_stack_id=$2::bytea) AS n) x"
        ))
        .await
        .unwrap();

    let commit_sql = match mode {
        Mode::V6Main => format!(
            "WITH serial AS (UPDATE {schema}.history_meta SET next_history_serial=next_history_serial+1 \
               WHERE id=1 RETURNING next_history_serial-1 AS n) \
             INSERT INTO {schema}.\"commit\" \
               (commit_id,layer_stack_id,root_id,parent_commit_id,base_layer_id,second_parent_id,branch_id,via,\
                message,merged_from_id,created_ms,logical,new_canonical,new_stored,new_metadata,lww,displaced_id,\
                history_serial,attempt,caller) \
             SELECT $1::bytea,$2::bytea,$3::bytea,$4::bytea,$5::bytea,NULL::bytea,$6::bytea,1,'bench',NULL::bytea,\
                    1,256,$7::bigint,$8::bigint,$9::bigint,''::bytea,NULL::bytea,serial.n,NULL::bytea,'bench' \
             FROM serial"
        ),
        Mode::V7Pr1298 => format!(
            "WITH serial AS (SELECT nextval('{schema}.history_serial_seq') AS n) \
             INSERT INTO {schema}.\"commit\" \
               (commit_id,layer_stack_id,root_id,parent_commit_id,base_layer_id,second_parent_id,branch_id,via,\
                message,merged_from_id,created_ms,logical,new_canonical,new_stored,new_metadata,lww,displaced_id,\
                history_serial,attempt,caller) \
             SELECT $1::bytea,$2::bytea,$3::bytea,$4::bytea,$5::bytea,NULL::bytea,$6::bytea,1,'bench',NULL::bytea,\
                    1,256,$7::bigint,$8::bigint,$9::bigint,''::bytea,NULL::bytea,serial.n,NULL::bytea,'bench' \
             FROM serial"
        ),
    };
    let commit_stmt = client.prepare(&commit_sql).await.unwrap();

    let lineage_base_stmt = client
        .prepare(&format!(
            "INSERT INTO {schema}.commit_lineage (commit_id,run,depth,newest,merged) \
             SELECT $1::bytea,$1::bytea,1,l.height,NULL::bytea FROM {schema}.layer_lineage l WHERE l.layer_id=$2::bytea"
        ))
        .await
        .unwrap();

    let lineage_parent_stmt = client
        .prepare(&format!(
            "WITH parent AS (SELECT l.run, l.depth+1 AS depth, l.newest FROM {schema}.commit_lineage l WHERE l.commit_id=$2::bytea), \
             try_c AS (INSERT INTO {schema}.commit_lineage (commit_id,run,depth,newest,merged) \
               SELECT $1::bytea, p.run, p.depth, p.newest, NULL::bytea FROM parent p \
               WHERE NOT EXISTS (SELECT 1 FROM {schema}.commit_lineage x WHERE x.run=p.run AND x.depth=p.depth) \
               ON CONFLICT (run, depth) DO NOTHING RETURNING 1), \
             fb AS (INSERT INTO {schema}.commit_lineage (commit_id,run,depth,newest,merged) \
               SELECT $1::bytea, $1::bytea, p.depth, p.newest, NULL::bytea FROM parent p \
               WHERE NOT EXISTS (SELECT 1 FROM try_c) RETURNING 1) \
             SELECT 1/(((SELECT count(*) FROM try_c)+(SELECT count(*) FROM fb))=1)::int"
        ))
        .await
        .unwrap();

    let advance_stmt = client
        .prepare(&format!(
            "WITH a AS (UPDATE {schema}.branch SET head_commit_id=$1::bytea \
               WHERE branch_id=$2::bytea AND base_layer_id=$3::bytea AND head_commit_id IS NOT DISTINCT FROM $4::bytea RETURNING 1) \
             SELECT 1/(count(*)=1)::int FROM a"
        ))
        .await
        .unwrap();

    let epoch_stmt = client
        .prepare(&format!(
            "SELECT 1/((SELECT count(*) FROM (SELECT p.epoch FROM {schema}.project_epoch p WHERE p.layer_stack_id=$1::bytea FOR SHARE) e)=1)::int"
        ))
        .await
        .unwrap();

    let hints_sql = match mode {
        Mode::V6Main => format!(
            "INSERT INTO {schema}.binding_hint_block(grp,seq,body) \
             SELECT n.g, COALESCE((SELECT max(b.seq) FROM {schema}.binding_hint_block b WHERE b.grp=n.g), 0) + n.o, n.body \
             FROM unnest($1::bigint[],$2::bytea[]) WITH ORDINALITY n(g,body,o)"
        ),
        Mode::V7Pr1298 => format!(
            "INSERT INTO {schema}.binding_hint_block(grp,seq,body) \
             SELECT n.g, nextval('{schema}.binding_hint_seq'), n.body \
             FROM unnest($1::bigint[],$2::bytea[]) WITH ORDINALITY n(g,body,o)"
        ),
    };
    let hints_stmt = client.prepare(&hints_sql).await.unwrap();

    let read_head_stmt = client
        .prepare(&format!(
            "SELECT head_commit_id FROM {schema}.branch WHERE branch_id=$1::bytea"
        ))
        .await
        .unwrap();

    let lookup_stmt = client
        .prepare(&format!(
            "SELECT object_id, pack_id FROM {schema}.object_location WHERE object_id = ANY($1::bytea[])"
        ))
        .await
        .unwrap();
    let base_read_stmt = client
        .prepare(&format!(
            "SELECT body FROM {schema}.pack WHERE pack_id = $1::bigint"
        ))
        .await
        .unwrap();

    let _ = setup.initial_root_id;
    let mut head_commit: Option<Vec<u8>> = None;
    let mut step_idx: usize = 0;
    let mut stats = WorkerStats {
        commits: 0,
        objects: 0,
        stored_bytes: 0,
        races: 0,
        errors: 0,
        latencies_us: Vec::with_capacity(4096),
    };

    barrier.wait();

    let mut commit_t0: Option<Instant> = None;
    while !stop.load(Ordering::Relaxed) && step_idx < setup.steps.len() {
        let step = &setup.steps[step_idx];
        let t0 = *commit_t0.get_or_insert_with(Instant::now);

        // Optional T8 pre-commit reads (existence check + delta base reads).
        if !step.lookup_ids.is_empty() {
            let _ = client.query(&lookup_stmt, &[&step.lookup_ids]).await;
        }
        for bp in &step.base_pack_ids {
            let _ = client.query_one(&base_read_stmt, &[bp]).await;
        }

        let canon_total = (step.obj_ids.len() as i64) * 256;
        let fence_params: [&(dyn ToSql + Sync); 1] = [&step.attempt];
        let lock_params: [&(dyn ToSql + Sync); 1] = [&setup.branch_id];
        let pack_params: [&(dyn ToSql + Sync); 7] = [
            &step.pack_ids,
            &step.pack_domains,
            &step.pack_digests,
            &step.pack_lengths,
            &step.pack_bodies,
            &step.pack_dirs,
            &step.attempt,
        ];
        let row_params_v6: [&(dyn ToSql + Sync); 9] = [
            &step.obj_ids,
            &step.obj_roles,
            &step.obj_canon,
            &step.obj_packs,
            &step.obj_groups,
            &step.obj_recs,
            &step.stored_total,
            &step.metadata_total,
            &step.obj_keys,
        ];
        let row_params_v7: [&(dyn ToSql + Sync); 8] = [
            &step.obj_ids,
            &step.obj_roles,
            &step.obj_canon,
            &step.obj_packs,
            &step.obj_groups,
            &step.obj_recs,
            &step.stored_total,
            &step.metadata_total,
        ];
        let head_params: [&(dyn ToSql + Sync); 4] = [
            &setup.branch_id,
            &setup.project_id,
            &setup.base_layer_id,
            &head_commit,
        ];
        let commit_params: [&(dyn ToSql + Sync); 9] = [
            &step.commit_id,
            &setup.project_id,
            &step.root_id,
            &head_commit,
            &setup.base_layer_id,
            &setup.branch_id,
            &canon_total,
            &step.stored_total,
            &step.metadata_total,
        ];
        let lineage_base_params: [&(dyn ToSql + Sync); 2] = [&step.commit_id, &setup.base_layer_id];
        let lineage_parent_params: Option<[&(dyn ToSql + Sync); 2]> =
            head_commit.as_ref().map(|parent| {
                [
                    &step.commit_id as &(dyn ToSql + Sync),
                    parent as &(dyn ToSql + Sync),
                ]
            });
        let advance_params: [&(dyn ToSql + Sync); 4] = [
            &step.commit_id,
            &setup.branch_id,
            &setup.base_layer_id,
            &head_commit,
        ];
        let epoch_params: [&(dyn ToSql + Sync); 1] = [&setup.project_id];
        let hints_params: [&(dyn ToSql + Sync); 2] = [&step.hint_grps, &step.hint_bodies];

        let f_begin = client.execute(&begin_stmt, &[]);
        let f_fence = client.query(&fence_stmt, &fence_params);
        let _ = &lock_params;
        let f_lock = client.query(&lock_stmt, &[]);
        let f_pack = client.execute(&pack_stmt, &pack_params);
        let f_rows = if mode == Mode::V6Main {
            client.execute(&rows_stmt, &row_params_v6)
        } else {
            client.execute(&rows_stmt, &row_params_v7)
        };
        let f_head = client.query(&head_stmt, &head_params);
        let f_commit = client.execute(&commit_stmt, &commit_params);
        let f_lineage = match &lineage_parent_params {
            None => client.execute(&lineage_base_stmt, &lineage_base_params),
            Some(params) => client.execute(&lineage_parent_stmt, params),
        };
        let f_advance = client.query(&advance_stmt, &advance_params);
        let f_epoch = client.query(&epoch_stmt, &epoch_params);
        let f_hints = client.execute(&hints_stmt, &hints_params);
        let f_end = client.execute(&commit_tx_stmt, &[]);

        // Drive all 12 statements concurrently in ONE pipelined TCP round-trip!
        let futs: Vec<PipelinedStep<'_>> = if mode == Mode::V6Main {
            vec![
                (Box::pin(async { f_begin.await.map(|_| ()) }), false),
                (Box::pin(async { f_fence.await.map(|_| ()) }), false),
                (Box::pin(async { f_lock.await.map(|_| ()) }), false),
                (Box::pin(async { f_pack.await.map(|_| ()) }), false),
                (Box::pin(async { f_rows.await.map(|_| ()) }), false),
                (Box::pin(async { f_head.await.map(|_| ()) }), false),
                (Box::pin(async { f_commit.await.map(|_| ()) }), false),
                (Box::pin(async { f_lineage.await.map(|_| ()) }), false),
                (Box::pin(async { f_advance.await.map(|_| ()) }), false),
                (Box::pin(async { f_epoch.await.map(|_| ()) }), false),
                (Box::pin(async { f_hints.await.map(|_| ()) }), false),
                (Box::pin(async { f_end.await.map(|_| ()) }), false),
            ]
        } else {
            // HEAD order: Begin+store_lane_shared -> Packs -> Rows -> Per-Branch Advisory Lock -> Head -> Commit...
            vec![
                (Box::pin(async { f_begin.await.map(|_| ()) }), false),
                (Box::pin(async { f_fence.await.map(|_| ()) }), false),
                (Box::pin(async { f_pack.await.map(|_| ()) }), false),
                (Box::pin(async { f_rows.await.map(|_| ()) }), false),
                (Box::pin(async { f_lock.await.map(|_| ()) }), false),
                (Box::pin(async { f_head.await.map(|_| ()) }), false),
                (Box::pin(async { f_commit.await.map(|_| ()) }), false),
                (Box::pin(async { f_lineage.await.map(|_| ()) }), false),
                (Box::pin(async { f_advance.await.map(|_| ()) }), false),
                (Box::pin(async { f_epoch.await.map(|_| ()) }), false),
                (Box::pin(async { f_hints.await.map(|_| ()) }), false),
                (Box::pin(async { f_end.await.map(|_| ()) }), false),
            ]
        };
        let res = PipelineBatch(futs, None).await;
        let lat_us = t0.elapsed().as_micros() as u64;

        match res {
            Ok(()) => {
                head_commit = Some(step.commit_id.clone());
                stats.commits += 1;
                stats.objects += step.obj_ids.len() as u64;
                stats.stored_bytes += step.stored_total as u64;
                stats.latencies_us.push(lat_us);
                commit_t0 = None;
                step_idx += 1;
            }
            Err((stmt_idx, e)) => {
                let _ = client.execute(&rollback_stmt, &[]).await;
                let code = e.code().map(|c| c.code()).unwrap_or("");
                if shared_branch && (code == "22012" || code == "23505" || code == "25P02") {
                    stats.races += 1;
                    if let Ok(row) = client.query_one(&read_head_stmt, &[&setup.branch_id]).await {
                        head_commit = row.get(0);
                    }
                } else {
                    stats.errors += 1;
                    if stats.errors <= 3 {
                        eprintln!(
                            "worker {} stmt {} err ({code}): {e:?}",
                            setup.worker_idx, stmt_idx
                        );
                    }
                    step_idx += 1;
                }
            }
        }
    }

    end_barrier.wait();
    stats
}
