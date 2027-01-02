// Standalone release benchmark & correctness probe for #310
// (bounded in-memory independent-chunk similarity index + GearHalf #758 rule).
// Configured strictly via typed Store::set_chunk_similarity_mode() /
// Storage::with_chunk_similarity_mode(); no env vars.
#![allow(clippy::too_many_lines)]

use layerfs_content::file::mapping::encode_chunk_object;
use layerfs_content::filesystem::PathName;
use layerfs_content::{FinalizedObject, ObjectRole};
use layerfs_history::{
    BranchId, ForkRequest, ForkSource, HistoryCatalog, HistoryCatalogConfig, HistoryName,
    LayerStackId, WorkspaceId,
};
use layerfs_persistence::diagnostic::{Options, Outcome};
use layerfs_persistence::CompactRequest;
use layerfs_persistence::{
    PersistenceConfig, PostgresHandles, PostgresSelection, SqlWork, SqliteAcquisitionSchema,
    SqliteHandles, SqlitePersistenceProfile, StoreSelection, SynchronousCommit,
};
use layerfs_project::{init, InitRequest};
use layerfs_storage::encoding::delta::chunk_index::{
    ChunkSimilarityMode, CHUNK_INDEX_BYTES, CHUNK_SLOTS,
};
use layerfs_storage::{ReservationBlocks, Storage, StoragePolicy};
use layerfs_store_service::filesystem::change::mutation::Mutation;
use layerfs_store_service::store::open::open_store_observed;
use layerfs_store_service::store::{BindRequest, BoundWorkspace, CommitOptions};
use layerfs_store_service::{Owner, OwnerConfig, StoreService};
use layerfs_telemetry::timer::Timing;
use layerfs_vfs::Operation;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, UNIX_EPOCH};

const DEFAULT_BINDING: &[u8] = b"s3-310-probe-binding";
const DEFAULT_CURSOR: [u8; 32] = [0x31; 32];
const PROJECT: &str = "p310";
const NOW_SECS: u64 = 1_760_000_000;
const READ_CACHE_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, Copy)]
struct Rusage {
    max_rss_kib: i64,
    user_ms: f64,
    sys_ms: f64,
}

fn rusage_self() -> Rusage {
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe {
        libc::getrusage(libc::RUSAGE_SELF, &mut ru);
    }
    let to_ms = |t: &libc::timeval| t.tv_sec as f64 * 1e3 + t.tv_usec as f64 / 1e3;
    Rusage {
        max_rss_kib: ru.ru_maxrss as i64,
        user_ms: to_ms(&ru.ru_utime),
        sys_ms: to_ms(&ru.ru_stime),
    }
}

fn proc_status_u64(key: &str) -> u64 {
    let Ok(text) = std::fs::read_to_string("/proc/self/status") else {
        return 0;
    };
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix(key) {
            if let Some(tok) = rest.split_whitespace().next() {
                if let Ok(v) = tok.parse::<u64>() {
                    return v;
                }
            }
        }
    }
    0
}

fn sha256_hex(bytes: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
        0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    let bit_len = (bytes.len() as u64) * 8;
    let mut msg = bytes.to_vec();
    msg.push(0x80);
    while (msg.len() + 8) % 64 != 0 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for block in msg.chunks_exact(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes(block[i * 4..i * 4 + 4].try_into().unwrap());
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    hex_encode(&out)
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0xf) as usize] as char);
    }
    s
}

fn hex_decode(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    assert!(b.len() % 2 == 0, "odd hex length");
    let val = |c: u8| match c {
        b'0'..=b'9' => c - b'0',
        b'a'..=b'f' => c - b'a' + 10,
        b'A'..=b'F' => c - b'A' + 10,
        _ => panic!("bad hex char"),
    };
    (0..b.len())
        .step_by(2)
        .map(|i| (val(b[i]) << 4) | val(b[i + 1]))
        .collect()
}

fn noise(len: usize, seed: u64) -> Vec<u8> {
    let mut state = 0x9e37_79b9_7f4a_7c15_u64 ^ seed.wrapping_mul(0xa076_1d64_78bd_642f);
    if state == 0 {
        state = 1;
    }
    let mut out = Vec::with_capacity(len);
    for _ in 0..len {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        out.push(state as u8);
    }
    out
}

fn set_mtime(p: &Path) {
    let t = UNIX_EPOCH + Duration::from_secs(NOW_SECS);
    let _ = std::fs::File::options()
        .write(true)
        .open(p)
        .and_then(|f| f.set_modified(t));
}

fn catalog_cfg(binding: &[u8], cursor: [u8; 32]) -> HistoryCatalogConfig {
    HistoryCatalogConfig {
        binding_key: binding.to_vec(),
        cursor_key: cursor,
        incarnation: 1,
    }
}

enum Backend {
    Sqlite { store_path: PathBuf },
    Postgres { url: String, schema: String },
}

impl Backend {
    fn selection(&self) -> StoreSelection {
        match self {
            Backend::Sqlite { store_path } => StoreSelection::Sqlite(
                PersistenceConfig::sqlite(store_path)
                    .with_sqlite_profile(SqlitePersistenceProfile::Normal)
                    .with_sqlite_acquisition(SqliteAcquisitionSchema::Tables),
            ),
            Backend::Postgres { url, schema } => StoreSelection::Postgres(
                PostgresSelection::new(url, schema)
                    .with_synchronous_commit(SynchronousCommit::Local),
            ),
        }
    }

    fn disk_bytes(&self) -> u64 {
        match self {
            Backend::Sqlite { store_path } => {
                let mut total = 0u64;
                for suffix in ["", "-wal", "-shm"] {
                    let mut p = store_path.as_os_str().to_os_string();
                    p.push(suffix);
                    if let Ok(m) = std::fs::metadata(Path::new(&p)) {
                        total = total.saturating_add(m.len());
                    }
                }
                total
            }
            Backend::Postgres { url, schema } => {
                let mut c = postgres::Client::connect(url, postgres::NoTls).unwrap();
                let row = c
                    .query_one(
                        "SELECT COALESCE(SUM(pg_total_relation_size(c.oid)), 0)::bigint \
                         FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
                         WHERE n.nspname = $1 AND c.relkind IN ('r','p','m','t')",
                        &[schema],
                    )
                    .unwrap();
                row.get::<_, i64>(0).max(0) as u64
            }
        }
    }

    fn create_empty(&self, binding: &[u8], cursor: [u8; 32]) {
        let cfg = catalog_cfg(binding, cursor);
        match self {
            Backend::Sqlite { store_path } => {
                if let Some(parent) = store_path.parent() {
                    std::fs::create_dir_all(parent).unwrap();
                }
                let _ = std::fs::remove_file(store_path);
                let config = PersistenceConfig::sqlite(store_path)
                    .with_sqlite_profile(SqlitePersistenceProfile::Normal)
                    .with_sqlite_acquisition(SqliteAcquisitionSchema::Tables);
                let h = SqliteHandles::create(config, StoragePolicy::frozen_default(), &cfg)
                    .unwrap();
                h.seal().unwrap();
            }
            Backend::Postgres { url, schema } => {
                let sel = PostgresSelection::new(url, schema)
                    .with_synchronous_commit(SynchronousCommit::Local);
                let h = PostgresHandles::create(&sel, StoragePolicy::frozen_default(), &cfg)
                    .unwrap();
                drop(h);
            }
        }
    }

    fn init_project(
        &self,
        source_dir: &Path,
        binding: &[u8],
        cursor: [u8; 32],
    ) -> (LayerStackId, BranchId) {
        let main_br = BranchId::from_authority([0x32; 16]);
        match self {
            Backend::Sqlite { store_path } => {
                let config = PersistenceConfig::sqlite(store_path)
                    .with_sqlite_profile(SqlitePersistenceProfile::Normal)
                    .with_sqlite_acquisition(SqliteAcquisitionSchema::Tables);
                let h = SqliteHandles::open_writable(config, binding, cursor).unwrap();
                let storage = Storage::new(h.storage.clone()).unwrap();
                let initd = Timing::disabled("init", |t| {
                    init(
                        &storage,
                        &h.history,
                        InitRequest {
                            source: source_dir,
                            acquisition: &h.acquisition,
                            stack: LayerStackId::from_authority([0x31; 16]),
                            name: HistoryName::new(PROJECT).unwrap(),
                            scope_seed: [0x31; 32],
                            deadline: Instant::now() + Duration::from_secs(120),
                        },
                        t,
                    )
                })
                .0
                .unwrap();
                drop(storage);
                h.history
                    .fork(&ForkRequest {
                        stack: initd.stack.id,
                        branch: main_br,
                        name: HistoryName::new("main").unwrap(),
                        source: ForkSource::Layer(initd.stack.head_layer),
                    })
                    .unwrap();
                let out = (initd.stack.id, main_br);
                h.seal().unwrap();
                out
            }
            Backend::Postgres { url, schema } => {
                let sel = PostgresSelection::new(url, schema)
                    .with_synchronous_commit(SynchronousCommit::Local);
                let h = PostgresHandles::open_writable(&sel, binding, cursor).unwrap();
                let storage = Storage::new(h.storage.clone()).unwrap();
                let initd = Timing::disabled("init", |t| {
                    init(
                        &storage,
                        &h.history,
                        InitRequest {
                            source: source_dir,
                            acquisition: &h.acquisition,
                            stack: LayerStackId::from_authority([0x31; 16]),
                            name: HistoryName::new(PROJECT).unwrap(),
                            scope_seed: [0x31; 32],
                            deadline: Instant::now() + Duration::from_secs(120),
                        },
                        t,
                    )
                })
                .0
                .unwrap();
                drop(storage);
                h.history
                    .fork(&ForkRequest {
                        stack: initd.stack.id,
                        branch: main_br,
                        name: HistoryName::new("main").unwrap(),
                        source: ForkSource::Layer(initd.stack.head_layer),
                    })
                    .unwrap();
                (initd.stack.id, main_br)
            }
        }
    }

    fn branch_by_name(
        &self,
        binding: &[u8],
        cursor: [u8; 32],
        proj: &str,
        br_name: &str,
    ) -> (LayerStackId, BranchId) {
        let lookup = |history: &dyn HistoryCatalog| {
            let stack = history
                .layer_stack_named(&HistoryName::new(proj).unwrap())
                .unwrap()
                .expect("stack missing");
            let br = history
                .branch_named(stack.id, &HistoryName::new(br_name).unwrap())
                .unwrap()
                .expect("branch missing");
            (stack.id, br.id)
        };
        match self {
            Backend::Sqlite { store_path } => {
                let config = PersistenceConfig::sqlite(store_path)
                    .with_sqlite_profile(SqlitePersistenceProfile::Normal);
                let h = SqliteHandles::open_writable(config, binding, cursor).unwrap();
                let res = lookup(&h.history);
                h.seal().unwrap();
                res
            }
            Backend::Postgres { url, schema } => {
                let sel = PostgresSelection::new(url, schema)
                    .with_synchronous_commit(SynchronousCommit::Local);
                let h = PostgresHandles::open_writable(&sel, binding, cursor).unwrap();
                lookup(&h.history)
            }
        }
    }

    fn compact(&self, binding: &[u8], cursor: [u8; 32]) -> (String, f64) {
        let mut req = CompactRequest::default();
        req.op_id = [0x33; 16];
        let t0 = Instant::now();
        let receipt = match self {
            Backend::Sqlite { store_path } => {
                let config = PersistenceConfig::sqlite(store_path)
                    .with_sqlite_profile(SqlitePersistenceProfile::Normal);
                let h = SqliteHandles::open_writable(config, binding, cursor).unwrap();
                h.compact(&req).unwrap()
            }
            Backend::Postgres { url, schema } => {
                let sel = PostgresSelection::new(url, schema)
                    .with_synchronous_commit(SynchronousCommit::Local);
                let h = PostgresHandles::open_writable(&sel, binding, cursor).unwrap();
                h.compact(&req).unwrap()
            }
        };
        let ms = t0.elapsed().as_secs_f64() * 1e3;
        let json = format!(
            "{{\"path\":\"{:?}\",\"dead_bytes_bound\":{},\"logical_discarded\":{},\"delta_bases_bytes\":{},\"physical_shrink\":{},\"wall_ms\":{:.2}}}",
            receipt.path, receipt.dead_bytes_bound, receipt.logical_discarded,
            receipt.kept_waste.delta_bases_bytes, receipt.physical_shrink, ms
        );
        (json, ms)
    }

    fn verify(&self, binding: &[u8], cursor: [u8; 32]) -> String {
        let t0 = Instant::now();
        let mut pass = 0u64;
        let mut fail = 0u64;
        let mut skipped = 0u64;
        let mut unknown = 0u64;
        let mut amcheck_outcome = String::from("n/a");
        let mut amcheck_summary = String::from("n/a");
        let mut obs = |o: layerfs_persistence::diagnostic::Observation| {
            match o.outcome {
                Outcome::Pass => pass += 1,
                Outcome::Fail => {
                    fail += 1;
                    eprintln!("VERIFY FAIL [{}]: {}", o.id, o.message);
                }
                Outcome::Skipped => skipped += 1,
                Outcome::Unknown => {
                    unknown += 1;
                    eprintln!("VERIFY UNKNOWN [{}]: {}", o.id, o.message);
                }
            }
            if o.id == "store.database.relations.summary" {
                amcheck_outcome = format!("{:?}", o.outcome);
                amcheck_summary = o.message;
            }
        };
        let res = match self {
            Backend::Sqlite { store_path } => {
                let config = PersistenceConfig::sqlite(store_path)
                    .with_sqlite_profile(SqlitePersistenceProfile::Normal);
                let h = SqliteHandles::open_writable(config, binding, cursor).unwrap();
                let r = h.verify(None, Options::default(), &mut obs);
                let _ = h.seal();
                r
            }
            Backend::Postgres { url, schema } => {
                let sel = PostgresSelection::new(url, schema)
                    .with_synchronous_commit(SynchronousCommit::Local);
                let h = PostgresHandles::open_writable(&sel, binding, cursor).unwrap();
                h.verify(None, Options::default(), &mut obs)
            }
        };
        let ms = t0.elapsed().as_secs_f64() * 1e3;
        res.expect("verify Err");
        assert_eq!(fail, 0, "verify reported failures");
        let msg = amcheck_summary.replace('\\', "\\\\").replace('"', "\\\"");
        format!(
            "{{\"pass\":{},\"fail\":{},\"skipped\":{},\"unknown\":{},\"amcheck_outcome\":\"{}\",\"amcheck_summary\":\"{}\",\"wall_ms\":{:.2}}}",
            pass, fail, skipped, unknown, amcheck_outcome, msg, ms
        )
    }
}

struct Opened {
    service: StoreService,
    owner: Owner,
    overlay_dir: PathBuf,
}

impl Opened {
    fn open(
        overlay_root: &Path,
        selection: StoreSelection,
        binding: &[u8],
        cursor: [u8; 32],
        mode: ChunkSimilarityMode,
        tag: &str,
    ) -> Self {
        let opened = open_store_observed(
            selection,
            binding,
            cursor,
            OwnerConfig::default().namespaces,
            READ_CACHE_BYTES,
            ReservationBlocks::default(),
        )
        .unwrap();
        opened.store.set_chunk_similarity_mode(mode);
        let overlay_dir = overlay_root.join(tag);
        let _ = std::fs::remove_dir_all(&overlay_dir);
        std::fs::create_dir_all(&overlay_dir).unwrap();
        let owner = Owner::start(
            &overlay_dir.join("overlay.sqlite"),
            layerfs_overlay::ProfileConfig::default(),
            OwnerConfig::default(),
        )
        .unwrap();
        let service = StoreService::new(opened, &owner);
        Self {
            service,
            owner,
            overlay_dir,
        }
    }

    fn bind(&self, id_byte: u8, branch: BranchId) -> BoundWorkspace {
        self.service
            .store
            .bind(
                self.owner.client(),
                BindRequest {
                    branch,
                    workspace: WorkspaceId::from_authority([id_byte; 32]).unwrap(),
                },
            )
            .unwrap()
            .workspace
    }

    fn sql_totals(&self) -> SqlWork {
        let (w, r, _) = self.service.opened.sql_sessions().totals();
        let mut total = w.unwrap_or_default();
        total.accumulate(&r.unwrap_or_default());
        total
    }

    fn unmount(&self, ws: BoundWorkspace) {
        let ns = ws.route().namespace();
        ws.close().unwrap();
        self.owner.client().retire_namespace(ns).unwrap();
    }

    fn stop(self) {
        drop(self.service);
        self.owner.stop().unwrap();
        let _ = std::fs::remove_dir_all(&self.overlay_dir);
    }
}

fn do_commit(opened: &Opened, ws: &BoundWorkspace, msg: &str) -> String {
    let before = opened.sql_totals();
    let ru0 = rusage_self();
    let t0 = Instant::now();
    let ok = ws
        .commit_captured(&CommitOptions {
            caller: None,
            force: false,
            message: Some(msg.to_owned()),
            expected: None,
            writeback: false,
        })
        .unwrap();
    let wall_ms = t0.elapsed().as_secs_f64() * 1e3;
    let ru1 = rusage_self();
    let delta = opened.sql_totals().since(&before);
    format!(
        "{{\"wall_ms\":{:.2},\"cpu_user_ms\":{:.2},\"cpu_sys_ms\":{:.2},\"stored_bytes\":{},\"canonical_bytes\":{},\"full_records\":{},\"prefix_records\":{},\"packs\":{},\"inserted\":{},\"reused\":{},\"delta_trials\":{},\"delta_prefix_selected\":{},\"delta_full_losses\":{},\"delta_rebased_full\":{},\"sql_statements\":{},\"sql_round_trips\":{},\"sql_transactions\":{},\"sql_returned_bytes\":{},\"sql_bound_bytes\":{}}}",
        wall_ms,
        ru1.user_ms - ru0.user_ms,
        ru1.sys_ms - ru0.sys_ms,
        ok.saved.stored_bytes,
        ok.saved.canonical_bytes,
        ok.saved.full_records,
        ok.saved.prefix_records,
        ok.saved.packs,
        ok.saved.inserted,
        ok.saved.reused,
        ok.saved.delta.trials,
        ok.saved.delta.prefix_selected,
        ok.saved.delta.full_losses,
        ok.saved.delta.rebased_full,
        delta.statements,
        delta.round_trips,
        delta.transactions,
        delta.returned_bytes,
        delta.bound_bytes
    )
}

fn read_all_sha(ws: &BoundWorkspace, paths: &[(String, String, usize)]) -> (f64, f64, f64) {
    let ru0 = rusage_self();
    let t0 = Instant::now();
    let m = Mutation::new(ws).unwrap();
    for (p, want_sha, want_len) in paths {
        let stat = m.resolve(p).unwrap();
        assert_eq!(stat.logical_len, *want_len as u64, "{p}: len mismatch");
        let mut out = Vec::with_capacity(*want_len);
        let mut off = 0u64;
        while off < stat.logical_len {
            let chunk = m
                .read(
                    stat.serial,
                    off,
                    ((stat.logical_len - off) as usize).min(128 * 1024) as u32,
                )
                .unwrap();
            assert!(!chunk.is_empty(), "{p}: short read");
            off += chunk.len() as u64;
            out.extend_from_slice(&chunk);
        }
        assert_eq!(sha256_hex(&out), *want_sha, "{p}: sha mismatch");
    }
    m.finish().unwrap();
    let wall_ms = t0.elapsed().as_secs_f64() * 1e3;
    let ru1 = rusage_self();
    (wall_ms, ru1.user_ms - ru0.user_ms, ru1.sys_ms - ru0.sys_ms)
}

/// Generates qv2-shaped hashed-filename rebuilds:
/// - 80% of files have localized ~2% edits + 37-byte shift (high recall for Gear and GearHalf).
/// - 20% of files have ~58% middle replaced (shows Gear vs GearHalf #758 half-FULL drift cap).
fn make_qv2_pair(idx: usize, file_bytes: usize) -> (Vec<u8>, Vec<u8>) {
    let base = noise(file_bytes, 4_000 + idx as u64);
    let mut rebuilt = base.clone();
    if idx % 5 == 4 {
        // ~58% localized replacement -> Gear accepts shorter delta, GearHalf rejects > full/2.
        let keep = file_bytes * 21 / 100;
        let rep_len = file_bytes - 2 * keep;
        rebuilt[keep..keep + rep_len].copy_from_slice(&noise(rep_len, 8_000 + idx as u64));
    } else {
        // Shift by 37 bytes + mutate 2% window near 1/3.
        let mut shifted = Vec::with_capacity(file_bytes);
        shifted.extend_from_slice(&noise(37, 9_000 + idx as u64));
        shifted.extend_from_slice(&base[..file_bytes - 37]);
        let win = (file_bytes / 50).max(64).min(file_bytes / 4);
        let at = file_bytes / 3;
        shifted[at..at + win].copy_from_slice(&noise(win, 12_000 + idx as u64));
        rebuilt = shifted;
    }
    (base, rebuilt)
}

fn structured_chunk(seed: u64, len: usize) -> Vec<u8> {
    // Compressible log-like prefix (~8 KiB) + 512 B unique tail so DB stays compact
    // across 70,000 chunks while every chunk has a distinct ObjectId.
    let templates = [
        "INFO worker completed pack flush elapsed_ms=42 rows=128\n",
        "WARN retry scheduled backoff_ms=100 shard=03 status=ok\n",
        "INFO delta trial base_match=true saved_bytes=4096 mode=g\n",
        "INFO checkpoint complete wal_pages=16 dirty=0 ok=true!!\n",
    ];
    let mut out = Vec::with_capacity(len);
    let mut line = 0u64;
    let body_len = len.saturating_sub(512);
    while out.len() < body_len {
        let t = templates[((seed.wrapping_add(line)) % 4) as usize].as_bytes();
        out.extend_from_slice(t);
        line += 1;
    }
    out.truncate(body_len);
    // Unique deterministic tail (makes ObjectId distinct and tests Gear signature indexing).
    out.extend_from_slice(&noise(len - body_len, seed.wrapping_mul(31).wrapping_add(7)));
    out
}

fn arg_val(args: &[String], flag: &str) -> Option<String> {
    args.windows(2).find(|w| w[0] == flag).map(|w| w[1].clone())
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let scenario = arg_val(&args, "--scenario").expect("--scenario required");
    let backend_name = arg_val(&args, "--backend").expect("--backend required");
    let mode_str = arg_val(&args, "--mode").expect("--mode required");
    let work_dir = PathBuf::from(arg_val(&args, "--work-dir").expect("--work-dir required"));
    let mode = ChunkSimilarityMode::parse(&mode_str).expect("invalid --mode");

    let binding = arg_val(&args, "--binding-hex")
        .map(|s| hex_decode(&s))
        .unwrap_or_else(|| DEFAULT_BINDING.to_vec());
    let cursor: [u8; 32] = arg_val(&args, "--cursor-hex")
        .map(|s| hex_decode(&s).try_into().expect("cursor 32 bytes"))
        .unwrap_or(DEFAULT_CURSOR);
    let skip_create = args.iter().any(|a| a == "--existing-store");
    let existing_project = args.iter().any(|a| a == "--existing-project");
    let branch_name = arg_val(&args, "--branch").unwrap_or_else(|| "main".to_owned());

    std::fs::create_dir_all(&work_dir).unwrap();
    let backend = match backend_name.as_str() {
        "sqlite" => {
            let store_path = arg_val(&args, "--store-path")
                .map(PathBuf::from)
                .unwrap_or_else(|| work_dir.join("store.sqlite"));
            Backend::Sqlite { store_path }
        }
        "postgres" => {
            let url = std::env::var("S3_PG_URL").expect("S3_PG_URL required for postgres");
            let schema = arg_val(&args, "--schema").expect("--schema required for postgres");
            Backend::Postgres { url, schema }
        }
        other => panic!("unknown backend {other}"),
    };

    let ru_start = rusage_self();
    let wall_start = Instant::now();
    let overlay_root = work_dir.join("ovl");
    std::fs::create_dir_all(&overlay_root).unwrap();
    let src_dir = work_dir.join("src");

    let result_json = match scenario.as_str() {
        "small_2m" | "large_20m" => {
            let (file_count, file_bytes) = if scenario == "small_2m" {
                (10usize, 200 * 1024usize) // ~2 MiB
            } else {
                (100usize, 200 * 1024usize) // ~20 MiB (exact 10x)
            };
            let _ = std::fs::remove_dir_all(&src_dir);
            std::fs::create_dir_all(src_dir.join("target")).unwrap();
            let note = src_dir.join("note.txt");
            std::fs::write(&note, b"initial note").unwrap();
            set_mtime(&note);

            if !skip_create {
                backend.create_empty(&binding, cursor);
            }
            let (_stack, main_br) = if existing_project {
                backend.branch_by_name(&binding, cursor, PROJECT, &branch_name)
            } else {
                backend.init_project(&src_dir, &binding, cursor)
            };

            let mut v1_paths = Vec::with_capacity(file_count);
            let mut v2_paths = Vec::with_capacity(file_count);
            let mut v2_verify = Vec::with_capacity(file_count);
            let mut v2_data = Vec::with_capacity(file_count);
            let opened = Opened::open(&overlay_root, backend.selection(), &binding, cursor, mode, "w1");
            let ws = opened.bind(1, main_br);

            // Build-1: write hashed filenames through Store::producer() so the in-memory ring is populated.
            {
                let mut m = Mutation::new(&ws).unwrap();
                for i in 0..file_count {
                    let (b1, b2) = make_qv2_pair(i, file_bytes);
                    let p1 = format!("/target/crate_{i:03}_a1b2c3d4.rlib");
                    let p2 = format!("/target/crate_{i:03}_e5f60718.rlib");
                    m.write(&p1, &b1, Some(0o644)).unwrap();
                    v1_paths.push(p1);
                    v2_paths.push(p2.clone());
                    v2_verify.push((p2, sha256_hex(&b2), b2.len()));
                    v2_data.push(b2);
                }
                m.finish().unwrap();
            }
            let c1 = do_commit(&opened, &ws, "build-1");
            let disk_after_c1 = backend.disk_bytes();

            // Build-2: unlink old hashed names and create new hashed names (same Storage handle & ring!).
            {
                let mut m = Mutation::new(&ws).unwrap();
                let target_dir = m.resolve("/target").unwrap().serial;
                for i in 0..file_count {
                    let name = v1_paths[i].rsplit('/').next().unwrap();
                    m.apply(Operation::Unlink {
                        parent: target_dir,
                        name: PathName::new(name).unwrap(),
                    })
                    .unwrap();
                    m.write(&v2_paths[i], &v2_data[i], Some(0o644)).unwrap();
                }
                m.finish().unwrap();
            }
            let c2 = do_commit(&opened, &ws, "build-2");
            let disk_after_c2 = backend.disk_bytes();

            // Zero-chunk Commit: tiny file edit only.
            {
                let mut m = Mutation::new(&ws).unwrap();
                m.write("/note.txt", b"updated note with zero new chunks", Some(0o644))
                    .unwrap();
                m.finish().unwrap();
            }
            let c3 = do_commit(&opened, &ws, "zero-chunk");
            let disk_after_c3 = backend.disk_bytes();
            opened.unmount(ws);
            opened.stop();

            // Cold readback on fresh Store open.
            let ro = Opened::open(&overlay_root, backend.selection(), &binding, cursor, mode, "rc");
            let rws = ro.bind(2, main_br);
            let (cold_wall_ms, cold_cpu_u, cold_cpu_s) = read_all_sha(&rws, &v2_verify);
            let (warm_wall_ms, warm_cpu_u, warm_cpu_s) = read_all_sha(&rws, &v2_verify);
            ro.unmount(rws);
            ro.stop();

            let (cmp, _) = backend.compact(&binding, cursor);
            let ver = backend.verify(&binding, cursor);
            let disk_final = backend.disk_bytes();

            format!(
                "{{\"scenario\":\"{}\",\"backend\":\"{}\",\"mode\":\"{}\",\"file_count\":{},\"file_bytes\":{},\"disk_after_c1\":{},\"disk_after_c2\":{},\"disk_after_c3\":{},\"disk_final\":{},\"build1\":{},\"build2\":{},\"zero_chunk\":{},\"cold_read_ms\":{:.2},\"cold_cpu_ms\":{:.2},\"warm_read_ms\":{:.2},\"warm_cpu_ms\":{:.2},\"compact\":{},\"verify\":{}}}",
                scenario, backend_name, mode_str, file_count, file_bytes,
                disk_after_c1, disk_after_c2, disk_after_c3, disk_final,
                c1, c2, c3, cold_wall_ms, cold_cpu_u + cold_cpu_s, warm_wall_ms, warm_cpu_u + warm_cpu_s,
                cmp, ver
            )
        }
        "ring_sat_70k" => {
            assert_eq!(backend_name, "sqlite", "ring_sat_70k runs on sqlite ext4");
            let store_path = match &backend {
                Backend::Sqlite { store_path } => store_path.clone(),
                _ => unreachable!(),
            };
            backend.create_empty(&binding, cursor);
            let config = PersistenceConfig::sqlite(&store_path)
                .with_sqlite_profile(SqlitePersistenceProfile::Normal)
                .with_sqlite_acquisition(SqliteAcquisitionSchema::Tables);
            let h = SqliteHandles::open_writable(config, &binding, cursor).unwrap();
            let storage = Storage::new(h.storage.clone())
                .unwrap()
                .with_chunk_similarity_mode(mode);

            let waves = 70usize;
            let per_wave = 1_000usize;
            let chunk_len = 9 * 1024usize; // > MINIMUM_CHUNK_BYTES (8,192)
            let mut total_stored = 0u64;
            let mut total_full = 0u64;
            let mut total_prefix = 0u64;
            let mut total_rebased_full = 0u64;
            let mut sample_wave0 = Vec::new();
            let mut sample_wave65 = Vec::new();
            let mut sample_wave69 = Vec::new();
            let mut wave_rss = Vec::new();

            let t0 = Instant::now();
            for w in 0..waves {
                let save = storage.begin_save().unwrap();
                for i in 0..per_wave {
                    let seed = (w * per_wave + i) as u64;
                    let raw = if w >= 66 {
                        // Near-copies of wave 65 chunks so post-wraparound hits are exercised too!
                        let base_seed = (65 * per_wave + i) as u64;
                        let mut c = structured_chunk(base_seed, chunk_len);
                        let delta_off = 4_000;
                        c[delta_off..delta_off + 64]
                            .copy_from_slice(&noise(64, 900_000 + seed));
                        c
                    } else {
                        structured_chunk(seed, chunk_len)
                    };
                    let canonical = encode_chunk_object(&raw).unwrap();
                    let obj = FinalizedObject::new(ObjectRole::Chunk, canonical.clone()).unwrap();
                    if w == 0 && i < 8 {
                        sample_wave0.push((obj.id(), canonical));
                    } else if w == 65 && i < 8 {
                        sample_wave65.push((obj.id(), canonical));
                    } else if w == 69 && i < 8 {
                        sample_wave69.push((obj.id(), canonical));
                    }
                    save.accept(obj).unwrap();
                }
                let out = save.finish().unwrap();
                total_stored += out.stored_bytes;
                total_full += out.full_records;
                total_prefix += out.prefix_records;
                total_rebased_full += out.delta.rebased_full;
                if w % 10 == 9 {
                    wave_rss.push((w + 1, proc_status_u64("VmRSS:"), rusage_self().max_rss_kib));
                }
            }
            let write_ms = t0.elapsed().as_secs_f64() * 1e3;

            // Sampled readback across pre-eviction (wave 0), anchor (wave 65), and post-wraparound (wave 69).
            let reader = storage.reader().unwrap();
            for (id, want) in sample_wave0
                .iter()
                .chain(sample_wave65.iter())
                .chain(sample_wave69.iter())
            {
                assert_eq!(reader.read_objects(&[*id]).unwrap(), vec![want.clone()]);
            }
            drop(reader);
            drop(storage);
            h.seal().unwrap();

            let disk_final = backend.disk_bytes();
            let ver = backend.verify(&binding, cursor);
            let rss_json = wave_rss
                .iter()
                .map(|(w, vm, pk)| format!("{{\"wave\":{w},\"vmrss_kib\":{vm},\"peak_rss_kib\":{pk}}}"))
                .collect::<Vec<_>>()
                .join(",");

            format!(
                "{{\"scenario\":\"ring_sat_70k\",\"backend\":\"sqlite\",\"mode\":\"{}\",\"chunks\":{},\"chunk_bytes\":{},\"write_ms\":{:.2},\"total_stored_bytes\":{},\"disk_final\":{},\"full_records\":{},\"prefix_records\":{},\"rebased_full\":{},\"wave_rss\":[{}],\"verify\":{}}}",
                mode_str, waves * per_wave, chunk_len, write_ms, total_stored, disk_final,
                total_full, total_prefix, total_rebased_full, rss_json, ver
            )
        }
        other => panic!("unknown scenario {other}"),
    };

    let ru_end = rusage_self();
    let total_wall_ms = wall_start.elapsed().as_secs_f64() * 1e3;
    let vm_rss_kib = proc_status_u64("VmRSS:");
    let threads = proc_status_u64("Threads:");

    println!(
        "{{\"data\":{},\"axes\":{{\"wall_ms\":{:.2},\"cpu_user_ms\":{:.2},\"cpu_sys_ms\":{:.2},\"peak_rss_kib\":{},\"retained_vmrss_kib\":{},\"threads\":{},\"read_cache_bytes\":{},\"chunk_index_bytes\":{},\"chunk_slots\":{}}}}}",
        result_json, total_wall_ms, ru_end.user_ms - ru_start.user_ms, ru_end.sys_ms - ru_start.sys_ms,
        ru_end.max_rss_kib, vm_rss_kib, threads, READ_CACHE_BYTES, CHUNK_INDEX_BYTES, CHUNK_SLOTS
    );
}
