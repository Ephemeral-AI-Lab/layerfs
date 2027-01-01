// Standalone release benchmark & correctness probe for #1601
// (write-side metadata delta retention policy).
// Configured strictly via typed Store::set_metadata_delta_mode(); no env vars.
#![allow(clippy::too_many_lines)]

use layerfs_history::{
    BranchId, ForkRequest, ForkSource, HistoryCatalog, HistoryCatalogConfig, HistoryName,
    LayerId, LayerStackId, WorkspaceId,
};
use layerfs_persistence::diagnostic::{Options, Outcome};
use layerfs_persistence::CompactRequest;
use layerfs_persistence::{
    PersistenceConfig, PostgresHandles, PostgresSelection, SqlWork, SqliteAcquisitionSchema,
    SqliteHandles, SqlitePersistenceProfile, StoreSelection, SynchronousCommit,
};
use layerfs_project::{init, InitRequest};
use layerfs_storage::encoding::delta::retention::MetadataDeltaMode;
use layerfs_storage::{ReservationBlocks, Storage, StoragePolicy};
use layerfs_store_service::filesystem::change::mutation::Mutation;
use layerfs_store_service::store::open::open_store_observed;
use layerfs_store_service::store::{BindRequest, BoundWorkspace, CommitOptions};
use layerfs_store_service::{Owner, OwnerConfig, StoreService};
use layerfs_telemetry::timer::Timing;
use layerfs_vfs::{Operation, Time};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const DEFAULT_BINDING: &[u8] = b"s3-1601-probe-binding";
const DEFAULT_CURSOR: [u8; 32] = [0x61; 32];
const PROJECT: &str = "p1601";
const NOW_SECS: u64 = 1_700_000_000;
const READ_CACHE_BYTES: usize = 64 * 1024 * 1024;

fn set_attrs_mtime(m: &mut Mutation<'_>, serial: u64) {
    m.apply(Operation::SetAttributes {
        serial,
        mode: Some(0o644),
        mtime: Some(Time {
            seconds: NOW_SECS as i64,
            nanoseconds: 0,
        }),
        size: None,
    })
    .unwrap();
}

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

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

fn catalog_cfg(binding: &[u8], cursor: [u8; 32]) -> HistoryCatalogConfig {
    HistoryCatalogConfig {
        binding_key: binding.to_vec(),
        cursor_key: cursor,
        incarnation: 1,
    }
}

enum Backend {
    Sqlite {
        store_path: PathBuf,
    },
    Postgres {
        url: String,
        schema: String,
    },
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
        work_dir: &Path,
        source_dir: &Path,
        binding: &[u8],
        cursor: [u8; 32],
    ) -> (LayerStackId, BranchId, LayerId) {
        let _ = work_dir;
        let main_br = BranchId::from_authority([0x17; 16]);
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
                            stack: LayerStackId::from_authority([0x16; 16]),
                            name: HistoryName::new(PROJECT).unwrap(),
                            scope_seed: [0x16; 32],
                            deadline: Instant::now() + Duration::from_secs(120),
                        },
                        t,
                    )
                })
                .0
                .unwrap();
                drop(storage);
                let stack = initd.stack.id;
                let head_layer = initd.stack.head_layer;
                h.history
                    .fork(&ForkRequest {
                        stack,
                        branch: main_br,
                        name: HistoryName::new("main").unwrap(),
                        source: ForkSource::Layer(head_layer),
                    })
                    .unwrap();
                h.seal().unwrap();
                (stack, main_br, head_layer)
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
                            stack: LayerStackId::from_authority([0x16; 16]),
                            name: HistoryName::new(PROJECT).unwrap(),
                            scope_seed: [0x16; 32],
                            deadline: Instant::now() + Duration::from_secs(120),
                        },
                        t,
                    )
                })
                .0
                .unwrap();
                drop(storage);
                let stack = initd.stack.id;
                let head_layer = initd.stack.head_layer;
                h.history
                    .fork(&ForkRequest {
                        stack,
                        branch: main_br,
                        name: HistoryName::new("main").unwrap(),
                        source: ForkSource::Layer(head_layer),
                    })
                    .unwrap();
                drop(h);
                (stack, main_br, head_layer)
            }
        }
    }

    fn fork_layer(
        &self,
        binding: &[u8],
        cursor: [u8; 32],
        stack: LayerStackId,
        head_layer: LayerId,
        new_id: BranchId,
        name: &str,
    ) {
        let do_fork = |history: &dyn HistoryCatalog| {
            history
                .fork(&ForkRequest {
                    stack,
                    branch: new_id,
                    name: HistoryName::new(name).unwrap(),
                    source: ForkSource::Layer(head_layer),
                })
                .unwrap();
        };
        match self {
            Backend::Sqlite { store_path } => {
                let config = PersistenceConfig::sqlite(store_path)
                    .with_sqlite_profile(SqlitePersistenceProfile::Normal);
                let h = SqliteHandles::open_writable(config, binding, cursor).unwrap();
                do_fork(&h.history);
                h.seal().unwrap();
            }
            Backend::Postgres { url, schema } => {
                let sel = PostgresSelection::new(url, schema)
                    .with_synchronous_commit(SynchronousCommit::Local);
                let h = PostgresHandles::open_writable(&sel, binding, cursor).unwrap();
                do_fork(&h.history);
            }
        }
    }

    fn remove_branch(&self, binding: &[u8], cursor: [u8; 32], branch: BranchId) {
        match self {
            Backend::Sqlite { store_path } => {
                let config = PersistenceConfig::sqlite(store_path)
                    .with_sqlite_profile(SqlitePersistenceProfile::Normal);
                let h = SqliteHandles::open_writable(config, binding, cursor).unwrap();
                h.history.mark_branch_removed(branch, now_ms()).unwrap();
                h.seal().unwrap();
            }
            Backend::Postgres { url, schema } => {
                let sel = PostgresSelection::new(url, schema)
                    .with_synchronous_commit(SynchronousCommit::Local);
                let h = PostgresHandles::open_writable(&sel, binding, cursor).unwrap();
                h.history.mark_branch_removed(branch, now_ms()).unwrap();
            }
        }
    }

    fn stack_head_by_name(
        &self,
        binding: &[u8],
        cursor: [u8; 32],
        proj: &str,
    ) -> (LayerStackId, LayerId) {
        let lookup = |history: &dyn HistoryCatalog| {
            let stack = history
                .layer_stack_named(&HistoryName::new(proj).unwrap())
                .unwrap()
                .expect("stack missing");
            (stack.id, stack.head_layer)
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

    fn compact(&self, binding: &[u8], cursor: [u8; 32], op_tag: u8) -> (CompactJson, f64) {
        let mut req = CompactRequest::default();
        req.op_id = [op_tag; 16];
        let t0 = Instant::now();
        let receipt = match self {
            Backend::Sqlite { store_path } => {
                let config = PersistenceConfig::sqlite(store_path)
                    .with_sqlite_profile(SqlitePersistenceProfile::Normal);
                let h = SqliteHandles::open_writable(config, binding, cursor).unwrap();
                let r = h.compact(&req).unwrap();
                r
            }
            Backend::Postgres { url, schema } => {
                let sel = PostgresSelection::new(url, schema)
                    .with_synchronous_commit(SynchronousCommit::Local);
                let h = PostgresHandles::open_writable(&sel, binding, cursor).unwrap();
                h.compact(&req).unwrap()
            }
        };
        let ms = t0.elapsed().as_secs_f64() * 1e3;
        let path = format!("{:?}", receipt.path);
        (
            CompactJson {
                path,
                dead_bytes_bound: receipt.dead_bytes_bound,
                logical_discarded: receipt.logical_discarded,
                backend_reusable: receipt.backend_reusable,
                physical_shrink: receipt.physical_shrink,
                delta_bases_bytes: receipt.kept_waste.delta_bases_bytes,
                dead_in_retained_packs_bytes: receipt.kept_waste.dead_in_retained_packs_bytes,
                inode_blocks_bytes: receipt.kept_waste.inode_blocks_bytes,
                wall_ms: ms,
            },
            ms,
        )
    }

    fn verify(&self, binding: &[u8], cursor: [u8; 32]) -> VerifyJson {
        let t0 = Instant::now();
        let mut pass = 0u64;
        let mut fail = 0u64;
        let mut skipped = 0u64;
        let mut unknown = 0u64;
        let mut amcheck_summary = String::from("n/a");
        let mut amcheck_outcome = String::from("n/a");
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
        res.expect("verify returned Err");
        VerifyJson {
            pass,
            fail,
            skipped,
            unknown,
            amcheck_outcome,
            amcheck_summary,
            wall_ms: ms,
        }
    }
}

struct CompactJson {
    path: String,
    dead_bytes_bound: u64,
    logical_discarded: u64,
    backend_reusable: u64,
    physical_shrink: u64,
    delta_bases_bytes: u64,
    dead_in_retained_packs_bytes: u64,
    inode_blocks_bytes: u64,
    wall_ms: f64,
}

impl CompactJson {
    fn json(&self) -> String {
        format!(
            "{{\"path\":\"{}\",\"dead_bytes_bound\":{},\"logical_discarded\":{},\"backend_reusable\":{},\"physical_shrink\":{},\"delta_bases_bytes\":{},\"dead_in_retained_packs_bytes\":{},\"inode_blocks_bytes\":{},\"wall_ms\":{:.2}}}",
            self.path,
            self.dead_bytes_bound,
            self.logical_discarded,
            self.backend_reusable,
            self.physical_shrink,
            self.delta_bases_bytes,
            self.dead_in_retained_packs_bytes,
            self.inode_blocks_bytes,
            self.wall_ms
        )
    }
}

struct VerifyJson {
    pass: u64,
    fail: u64,
    skipped: u64,
    unknown: u64,
    amcheck_outcome: String,
    amcheck_summary: String,
    wall_ms: f64,
}

impl VerifyJson {
    fn json(&self) -> String {
        let msg = self.amcheck_summary.replace('\\', "\\\\").replace('"', "\\\"");
        format!(
            "{{\"pass\":{},\"fail\":{},\"skipped\":{},\"unknown\":{},\"amcheck_outcome\":\"{}\",\"amcheck_summary\":\"{}\",\"wall_ms\":{:.2}}}",
            self.pass, self.fail, self.skipped, self.unknown, self.amcheck_outcome, msg, self.wall_ms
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
        mode: MetadataDeltaMode,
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
        opened.store.set_metadata_delta_mode(mode);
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

#[derive(Clone, Copy, Default)]
struct CommitStat {
    wall_ms: f64,
    stored_bytes: u64,
    metadata_bytes: u64,
    canonical_bytes: u64,
    full_records: u64,
    prefix_records: u64,
    packs: u64,
    inserted: u64,
    reused: u64,
    sql_statements: u64,
    sql_round_trips: u64,
    sql_transactions: u64,
    sql_returned_bytes: u64,
    sql_bound_bytes: u64,
}

impl CommitStat {
    fn add(&mut self, o: &CommitStat) {
        self.wall_ms += o.wall_ms;
        self.stored_bytes += o.stored_bytes;
        self.metadata_bytes += o.metadata_bytes;
        self.canonical_bytes += o.canonical_bytes;
        self.full_records += o.full_records;
        self.prefix_records += o.prefix_records;
        self.packs += o.packs;
        self.inserted += o.inserted;
        self.reused += o.reused;
        self.sql_statements += o.sql_statements;
        self.sql_round_trips += o.sql_round_trips;
        self.sql_transactions += o.sql_transactions;
        self.sql_returned_bytes += o.sql_returned_bytes;
        self.sql_bound_bytes += o.sql_bound_bytes;
    }

    fn json(&self) -> String {
        format!(
            "{{\"wall_ms\":{:.2},\"stored_bytes\":{},\"metadata_bytes\":{},\"canonical_bytes\":{},\"full_records\":{},\"prefix_records\":{},\"packs\":{},\"inserted\":{},\"reused\":{},\"sql_statements\":{},\"sql_round_trips\":{},\"sql_transactions\":{},\"sql_returned_bytes\":{},\"sql_bound_bytes\":{}}}",
            self.wall_ms,
            self.stored_bytes,
            self.metadata_bytes,
            self.canonical_bytes,
            self.full_records,
            self.prefix_records,
            self.packs,
            self.inserted,
            self.reused,
            self.sql_statements,
            self.sql_round_trips,
            self.sql_transactions,
            self.sql_returned_bytes,
            self.sql_bound_bytes
        )
    }
}

fn do_commit(opened: &Opened, ws: &BoundWorkspace, msg: &str) -> CommitStat {
    let before = opened.sql_totals();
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
    let delta = opened.sql_totals().since(&before);
    CommitStat {
        wall_ms,
        stored_bytes: ok.saved.stored_bytes,
        metadata_bytes: ok.saved.metadata_bytes,
        canonical_bytes: ok.saved.canonical_bytes,
        full_records: ok.saved.full_records,
        prefix_records: ok.saved.prefix_records,
        packs: ok.saved.packs,
        inserted: ok.saved.inserted,
        reused: ok.saved.reused,
        sql_statements: delta.statements,
        sql_round_trips: delta.round_trips,
        sql_transactions: delta.transactions,
        sql_returned_bytes: delta.returned_bytes,
        sql_bound_bytes: delta.bound_bytes,
    }
}

fn read_full_file(ws: &BoundWorkspace, path: &str, expected_len: usize) -> Vec<u8> {
    let m = Mutation::new(ws).unwrap();
    let stat = m.resolve(path).unwrap();
    assert_eq!(
        stat.logical_len, expected_len as u64,
        "{path}: len mismatch"
    );
    let mut out = Vec::with_capacity(expected_len);
    let mut off = 0u64;
    while off < stat.logical_len {
        let want = ((stat.logical_len - off) as usize).min(128 * 1024) as u32;
        let chunk = m.read(stat.serial, off, want).unwrap();
        assert!(!chunk.is_empty(), "{path}: short read at {off}");
        off += chunk.len() as u64;
        out.extend_from_slice(&chunk);
    }
    m.finish().unwrap();
    out
}

fn populate_small_tree(source: &Path, count: usize, big_bytes: Option<&[u8]>) {
    let _ = std::fs::remove_dir_all(source);
    std::fs::create_dir_all(source).unwrap();
    for i in 0..count {
        let dir = source.join(format!("d{}", i / 32));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join(format!("f{i:04}.bin"));
        std::fs::write(&file, noise(1024, 10_000 + i as u64)).unwrap();
        set_mtime(&file);
    }
    if let Some(big) = big_bytes {
        let file = source.join("big.bin");
        std::fs::write(&file, big).unwrap();
        set_mtime(&file);
    }
}

fn set_mtime(p: &Path) {
    let t = UNIX_EPOCH + Duration::from_secs(NOW_SECS);
    let _ = std::fs::File::options()
        .write(true)
        .open(p)
        .and_then(|f| f.set_modified(t));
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
    let mode = MetadataDeltaMode::parse(&mode_str).expect("invalid --mode");

    let binding = arg_val(&args, "--binding-hex")
        .map(|s| hex_decode(&s))
        .unwrap_or_else(|| DEFAULT_BINDING.to_vec());
    let cursor: [u8; 32] = arg_val(&args, "--cursor-hex")
        .map(|s| hex_decode(&s).try_into().expect("cursor 32 bytes"))
        .unwrap_or(DEFAULT_CURSOR);
    let skip_create = args.iter().any(|a| a == "--existing-store");
    let existing_project = args.iter().any(|a| a == "--existing-project");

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
        "inode-reclaim" => {
            let big_v0 = noise(4 * 1024 * 1024, 1);
            let big_v1 = b"small-replacement".to_vec();
            populate_small_tree(&src_dir, 400, None);
            let big_seed = src_dir.join("big.txt");
            std::fs::write(&big_seed, b"placeholder\n").unwrap();
            set_mtime(&big_seed);
            backend.create_empty(&binding, cursor);
            let (stack, _main_br, head_layer) = backend.init_project(&work_dir, &src_dir, &binding, cursor);
            let disk_init = backend.disk_bytes();

            let gone_br = BranchId::from_authority([0x71; 16]);
            let kept_br = BranchId::from_authority([0x74; 16]);
            backend.fork_layer(&binding, cursor, stack, head_layer, gone_br, "gone");
            backend.fork_layer(&binding, cursor, stack, head_layer, kept_br, "kept");

            let opened = Opened::open(&overlay_root, backend.selection(), &binding, cursor, mode, "w1");
            let gws = opened.bind(1, gone_br);
            {
                let mut m = Mutation::new(&gws).unwrap();
                m.write("/big.txt", &big_v0, Some(0o644)).unwrap();
                let serial = m.resolve("/big.txt").unwrap().serial;
                set_attrs_mtime(&mut m, serial);
                m.finish().unwrap();
            }
            let g1 = do_commit(&opened, &gws, "gone v0");
            {
                let mut m = Mutation::new(&gws).unwrap();
                m.write("/big.txt", &big_v1, Some(0o644)).unwrap();
                let serial = m.resolve("/big.txt").unwrap().serial;
                set_attrs_mtime(&mut m, serial);
                m.finish().unwrap();
            }
            let g2 = do_commit(&opened, &gws, "gone overwrite 17B");
            opened.unmount(gws);

            let kws = opened.bind(2, kept_br);
            {
                let mut m = Mutation::new(&kws).unwrap();
                m.write("/big.txt", &big_v1, Some(0o644)).unwrap();
                let serial = m.resolve("/big.txt").unwrap().serial;
                set_attrs_mtime(&mut m, serial);
                m.finish().unwrap();
            }
            let k1 = do_commit(&opened, &kws, "kept same 17B");
            opened.unmount(kws);
            opened.stop();
            let disk_after_c1 = backend.disk_bytes();

            backend.remove_branch(&binding, cursor, gone_br);
            let (cmp1, _) = backend.compact(&binding, cursor, 1);
            let disk_after_cmp1 = backend.disk_bytes();
            let ver1 = backend.verify(&binding, cursor);
            assert_eq!(ver1.fail, 0, "verify #1 failed");

            let ro = Opened::open(&overlay_root, backend.selection(), &binding, cursor, mode, "r1");
            let rws = ro.bind(3, kept_br);
            assert_eq!(sha256_hex(&read_full_file(&rws, "/big.txt", big_v1.len())), sha256_hex(&big_v1));
            ro.unmount(rws);
            ro.stop();

            // Re-commit original 4 MiB v0 bytes on kept.
            let op2 = Opened::open(&overlay_root, backend.selection(), &binding, cursor, mode, "w2");
            let ws2 = op2.bind(4, kept_br);
            {
                let mut m = Mutation::new(&ws2).unwrap();
                m.write("/big.txt", &big_v0, Some(0o644)).unwrap();
                let serial = m.resolve("/big.txt").unwrap().serial;
                set_attrs_mtime(&mut m, serial);
                m.finish().unwrap();
            }
            let c2 = do_commit(&op2, &ws2, "kept recommit v0");
            op2.unmount(ws2);
            op2.stop();

            let (cmp2, _) = backend.compact(&binding, cursor, 2);
            let disk_after_cmp2 = backend.disk_bytes();
            let ver2 = backend.verify(&binding, cursor);
            assert_eq!(ver2.fail, 0, "verify #2 failed");

            let ro2 = Opened::open(&overlay_root, backend.selection(), &binding, cursor, mode, "r2");
            let rws2 = ro2.bind(5, kept_br);
            assert_eq!(sha256_hex(&read_full_file(&rws2, "/big.txt", big_v0.len())), sha256_hex(&big_v0));
            ro2.unmount(rws2);
            ro2.stop();

            format!(
                "{{\"scenario\":\"inode-reclaim\",\"backend\":\"{}\",\"mode\":\"{}\",\"disk_init\":{},\"disk_after_c1\":{},\"disk_after_cmp1\":{},\"disk_after_cmp2\":{},\"c_gone_seed\":{},\"c_gone_overwrite\":{},\"c_kept\":{},\"c2\":{},\"compact1\":{},\"compact2\":{},\"verify1\":{},\"verify2\":{},\"sha256_v0\":\"{}\",\"sha256_v1\":\"{}\"}}",
                backend_name, mode_str, disk_init, disk_after_c1, disk_after_cmp1, disk_after_cmp2,
                g1.json(), g2.json(), k1.json(), c2.json(), cmp1.json(), cmp2.json(), ver1.json(), ver2.json(),
                sha256_hex(&big_v0), sha256_hex(&big_v1)
            )
        }
        "extent-reclaim" => {
            let total = 2_621_440usize; // 2.5 MiB: two ~80-entry ExtentLeaf pages under an ExtentBranch
            let off = 256 * 1024usize;
            let patch_len = 512 * 1024usize;
            let v_seed = noise(total, 500);
            let patch_a = noise(patch_len, 510);
            let patch_b = noise(patch_len, 520);
            let dead_4m = noise(4 * 1024 * 1024, 650);
            let mut v_b = v_seed.clone();
            v_b[off..off + patch_len].copy_from_slice(&patch_b);
            let mut v_a = v_seed.clone();
            v_a[off..off + patch_len].copy_from_slice(&patch_a);

            populate_small_tree(&src_dir, 64, None);
            let ext_path = src_dir.join("extent.bin");
            std::fs::write(&ext_path, &v_seed).unwrap();
            set_mtime(&ext_path);

            backend.create_empty(&binding, cursor);
            let (stack, _main_br, head_layer) = backend.init_project(&work_dir, &src_dir, &binding, cursor);
            let disk_init = backend.disk_bytes();

            let gone_br = BranchId::from_authority([0x72; 16]);
            let kept_br = BranchId::from_authority([0x75; 16]);
            backend.fork_layer(&binding, cursor, stack, head_layer, gone_br, "gone");
            backend.fork_layer(&binding, cursor, stack, head_layer, kept_br, "kept");

            let opened = Opened::open(&overlay_root, backend.selection(), &binding, cursor, mode, "w1");
            let gws = opened.bind(1, gone_br);
            {
                let mut m = Mutation::new(&gws).unwrap();
                let serial = m.resolve("/extent.bin").unwrap().serial;
                m.write_at(serial, off as u64, &patch_a).unwrap();
                set_attrs_mtime(&mut m, serial);
                m.write("/dead.bin", &dead_4m, Some(0o644)).unwrap();
                m.finish().unwrap();
            }
            let g1 = do_commit(&opened, &gws, "gone extent patch_a+dead");
            {
                let mut m = Mutation::new(&gws).unwrap();
                let serial = m.resolve("/extent.bin").unwrap().serial;
                m.write_at(serial, off as u64, &patch_b).unwrap();
                set_attrs_mtime(&mut m, serial);
                m.finish().unwrap();
            }
            let g2 = do_commit(&opened, &gws, "gone in-place extent patch_b");
            opened.unmount(gws);

            let kws = opened.bind(2, kept_br);
            {
                let mut m = Mutation::new(&kws).unwrap();
                let serial = m.resolve("/extent.bin").unwrap().serial;
                m.write_at(serial, off as u64, &patch_b).unwrap();
                set_attrs_mtime(&mut m, serial);
                m.finish().unwrap();
            }
            let k1 = do_commit(&opened, &kws, "kept same in-place extent patch_b");
            opened.unmount(kws);
            opened.stop();
            let disk_after_c1 = backend.disk_bytes();

            backend.remove_branch(&binding, cursor, gone_br);
            let (cmp1, _) = backend.compact(&binding, cursor, 1);
            let disk_after_cmp1 = backend.disk_bytes();
            let ver1 = backend.verify(&binding, cursor);
            assert_eq!(ver1.fail, 0, "verify #1 failed");

            let ro = Opened::open(&overlay_root, backend.selection(), &binding, cursor, mode, "r1");
            let rws = ro.bind(3, kept_br);
            assert_eq!(sha256_hex(&read_full_file(&rws, "/extent.bin", total)), sha256_hex(&v_b));
            ro.unmount(rws);
            ro.stop();

            // Restore patch_a in-place on kept.
            let op2 = Opened::open(&overlay_root, backend.selection(), &binding, cursor, mode, "w2");
            let ws2 = op2.bind(4, kept_br);
            {
                let mut m = Mutation::new(&ws2).unwrap();
                let serial = m.resolve("/extent.bin").unwrap().serial;
                m.write_at(serial, off as u64, &patch_a).unwrap();
                set_attrs_mtime(&mut m, serial);
                m.finish().unwrap();
            }
            let c2 = do_commit(&op2, &ws2, "kept restore patch_a in-place");
            op2.unmount(ws2);
            op2.stop();

            let (cmp2, _) = backend.compact(&binding, cursor, 2);
            let disk_after_cmp2 = backend.disk_bytes();
            let ver2 = backend.verify(&binding, cursor);
            assert_eq!(ver2.fail, 0, "verify #2 failed");

            let ro2 = Opened::open(&overlay_root, backend.selection(), &binding, cursor, mode, "r2");
            let rws2 = ro2.bind(5, kept_br);
            assert_eq!(sha256_hex(&read_full_file(&rws2, "/extent.bin", total)), sha256_hex(&v_a));
            ro2.unmount(rws2);
            ro2.stop();

            format!(
                "{{\"scenario\":\"extent-reclaim\",\"backend\":\"{}\",\"mode\":\"{}\",\"disk_init\":{},\"disk_after_c1\":{},\"disk_after_cmp1\":{},\"disk_after_cmp2\":{},\"c_gone_seed\":{},\"c_gone_overwrite\":{},\"c_kept\":{},\"c2\":{},\"compact1\":{},\"compact2\":{},\"verify1\":{},\"verify2\":{},\"sha256_va\":\"{}\",\"sha256_vb\":\"{}\"}}",
                backend_name, mode_str, disk_init, disk_after_c1, disk_after_cmp1, disk_after_cmp2,
                g1.json(), g2.json(), k1.json(), c2.json(), cmp1.json(), cmp2.json(), ver1.json(), ver2.json(),
                sha256_hex(&v_a), sha256_hex(&v_b)
            )
        }
        "repeat-8x64k" | "repeat-40x64k" | "repeat-80x64k" | "repeat-8x256k" => {
            let (iters, width) = match scenario.as_str() {
                "repeat-8x64k" => (8usize, 64 * 1024usize),
                "repeat-40x64k" => (40usize, 64 * 1024usize),
                "repeat-80x64k" => (80usize, 64 * 1024usize),
                "repeat-8x256k" => (8usize, 256 * 1024usize),
                _ => unreachable!(),
            };
            let base_len = 8 * 1024 * 1024usize;
            let off = 2 * 1024 * 1024usize;
            let base = noise(base_len, 50);
            let dead_2m = noise(2 * 1024 * 1024, 55);
            let _ = std::fs::remove_dir_all(&src_dir);
            std::fs::create_dir_all(&src_dir).unwrap();
            let target_path = src_dir.join("big16.bin");
            std::fs::write(&target_path, &base).unwrap();
            set_mtime(&target_path);

            backend.create_empty(&binding, cursor);
            let (stack, _main_br, head_layer) = backend.init_project(&work_dir, &src_dir, &binding, cursor);
            let disk_init = backend.disk_bytes();

            let gone_br = BranchId::from_authority([0x90; 16]);
            let kept_br = BranchId::from_authority([0x91; 16]);
            backend.fork_layer(&binding, cursor, stack, head_layer, gone_br, "gone");
            backend.fork_layer(&binding, cursor, stack, head_layer, kept_br, "kept");

            let mut sum = CommitStat::default();
            let mut first = CommitStat::default();
            let mut last_patch = Vec::new();
            let opened = Opened::open(&overlay_root, backend.selection(), &binding, cursor, mode, "wrep");
            let gws = opened.bind(1, gone_br);
            for i in 1..=iters {
                let patch = noise(width, 1000 + i as u64 + width as u64);
                {
                    let mut m = Mutation::new(&gws).unwrap();
                    let serial = m.resolve("/big16.bin").unwrap().serial;
                    m.write_at(serial, off as u64, &patch).unwrap();
                    set_attrs_mtime(&mut m, serial);
                    if i == 1 {
                        m.write("/dead.bin", &dead_2m, Some(0o644)).unwrap();
                    }
                    m.finish().unwrap();
                }
                let st = do_commit(&opened, &gws, &format!("gone iter {i}"));
                if i == 1 {
                    first = st;
                }
                sum.add(&st);
                last_patch = patch;
            }
            opened.unmount(gws);

            let kws = opened.bind(2, kept_br);
            {
                let mut m = Mutation::new(&kws).unwrap();
                let serial = m.resolve("/big16.bin").unwrap().serial;
                m.write_at(serial, off as u64, &last_patch).unwrap();
                set_attrs_mtime(&mut m, serial);
                m.finish().unwrap();
            }
            let ck = do_commit(&opened, &kws, "kept final");
            sum.add(&ck);
            opened.unmount(kws);
            opened.stop();
            let disk_after_writes = backend.disk_bytes();

            backend.remove_branch(&binding, cursor, gone_br);
            let (cmp1, _) = backend.compact(&binding, cursor, 3);
            let disk_after_cmp1 = backend.disk_bytes();
            let ver1 = backend.verify(&binding, cursor);
            assert_eq!(ver1.fail, 0, "verify failed");

            let mut expected = base;
            expected[off..off + width].copy_from_slice(&last_patch);
            let ro = Opened::open(&overlay_root, backend.selection(), &binding, cursor, mode, "rrep");
            let rws = ro.bind(3, kept_br);
            assert_eq!(sha256_hex(&read_full_file(&rws, "/big16.bin", base_len)), sha256_hex(&expected));
            ro.unmount(rws);
            ro.stop();

            format!(
                "{{\"scenario\":\"{}\",\"backend\":\"{}\",\"mode\":\"{}\",\"iters\":{},\"patch_bytes\":{},\"base_bytes\":{},\"disk_init\":{},\"disk_after_writes\":{},\"disk_after_cmp1\":{},\"first_save\":{},\"total_saves\":{},\"kept_save\":{},\"compact1\":{},\"verify1\":{}}}",
                scenario, backend_name, mode_str, iters, width, base_len, disk_init, disk_after_writes, disk_after_cmp1,
                first.json(), sum.json(), ck.json(), cmp1.json(), ver1.json()
            )
        }
        "small-edit-kept" => {
            let iters = 20usize;
            populate_small_tree(&src_dir, 256, None);
            backend.create_empty(&binding, cursor);
            let (_stack, main_br, _head_layer) = backend.init_project(&work_dir, &src_dir, &binding, cursor);
            let disk_init = backend.disk_bytes();

            let opened = Opened::open(&overlay_root, backend.selection(), &binding, cursor, mode, "wk");
            let ws = opened.bind(1, main_br);
            let mut sum = CommitStat::default();
            let mut first = CommitStat::default();
            for i in 0..iters {
                let p = format!("/d{}/f{:04}.bin", i / 32, i);
                let data = noise(1024, 90_000 + i as u64);
                {
                    let mut m = Mutation::new(&ws).unwrap();
                    m.write(&p, &data, Some(0o644)).unwrap();
                    m.finish().unwrap();
                }
                let st = do_commit(&opened, &ws, &format!("small kept {i}"));
                if i == 0 {
                    first = st;
                }
                sum.add(&st);
            }
            opened.unmount(ws);
            opened.stop();
            let disk_after_writes = backend.disk_bytes();
            let ver1 = backend.verify(&binding, cursor);
            assert_eq!(ver1.fail, 0, "verify failed");

            format!(
                "{{\"scenario\":\"small-edit-kept\",\"backend\":\"{}\",\"mode\":\"{}\",\"iters\":{},\"disk_init\":{},\"disk_after_writes\":{},\"first_save\":{},\"total_saves\":{},\"verify1\":{}}}",
                backend_name, mode_str, iters, disk_init, disk_after_writes, first.json(), sum.json(), ver1.json()
            )
        }
        "extent-local-kept" => {
            let iters = 10usize;
            let total = 8 * 1024 * 1024;
            let v0 = noise(total, 500);
            let _ = std::fs::remove_dir_all(&src_dir);
            std::fs::create_dir_all(&src_dir).unwrap();
            std::fs::write(src_dir.join("extent.bin"), &v0).unwrap();
            set_mtime(&src_dir.join("extent.bin"));

            backend.create_empty(&binding, cursor);
            let (_stack, main_br, _head_layer) = backend.init_project(&work_dir, &src_dir, &binding, cursor);
            let disk_init = backend.disk_bytes();

            let opened = Opened::open(&overlay_root, backend.selection(), &binding, cursor, mode, "wek");
            let ws = opened.bind(1, main_br);
            let mut sum = CommitStat::default();
            let mut first = CommitStat::default();
            let mut expected = v0;
            for i in 0..iters {
                let off = i * 512 * 1024;
                let patch = noise(16 * 1024, 95_000 + i as u64);
                expected[off..off + patch.len()].copy_from_slice(&patch);
                {
                    let mut m = Mutation::new(&ws).unwrap();
                    let serial = m.resolve("/extent.bin").unwrap().serial;
                    m.write_at(serial, off as u64, &patch).unwrap();
                    m.finish().unwrap();
                }
                let st = do_commit(&opened, &ws, &format!("extent kept {i}"));
                if i == 0 {
                    first = st;
                }
                sum.add(&st);
            }
            opened.unmount(ws);
            opened.stop();
            let disk_after_writes = backend.disk_bytes();
            let ver1 = backend.verify(&binding, cursor);
            assert_eq!(ver1.fail, 0, "verify failed");

            let ro = Opened::open(&overlay_root, backend.selection(), &binding, cursor, mode, "rek");
            let rws = ro.bind(2, main_br);
            assert_eq!(sha256_hex(&read_full_file(&rws, "/extent.bin", total)), sha256_hex(&expected));
            ro.unmount(rws);
            ro.stop();

            format!(
                "{{\"scenario\":\"extent-local-kept\",\"backend\":\"{}\",\"mode\":\"{}\",\"iters\":{},\"disk_init\":{},\"disk_after_writes\":{},\"first_save\":{},\"total_saves\":{},\"verify1\":{}}}",
                backend_name, mode_str, iters, disk_init, disk_after_writes, first.json(), sum.json(), ver1.json()
            )
        }
        "xver-write" => {
            // Write into an existing Store created by unmodified 2.0.1.
            let total = 2_621_440usize;
            let off = 256 * 1024usize;
            let patch_len = 512 * 1024usize;
            let v_seed = noise(total, 500);
            let patch_a = noise(patch_len, 510);
            let patch_b = noise(patch_len, 520);
            let mut v_b = v_seed.clone();
            v_b[off..off + patch_len].copy_from_slice(&patch_b);

            populate_small_tree(&src_dir, 64, None);
            let ext_path = src_dir.join("extent.bin");
            std::fs::write(&ext_path, &v_seed).unwrap();
            set_mtime(&ext_path);
            let big_seed = src_dir.join("big.txt");
            std::fs::write(&big_seed, b"placeholder\n").unwrap();
            set_mtime(&big_seed);

            if !skip_create {
                backend.create_empty(&binding, cursor);
            }
            let (stack, head_layer) = if existing_project {
                backend.stack_head_by_name(&binding, cursor, PROJECT)
            } else {
                let (s, _m, hl) = backend.init_project(&work_dir, &src_dir, &binding, cursor);
                (s, hl)
            };
            let gone_br = BranchId::from_authority([0x73; 16]);
            let kept_br = BranchId::from_authority([0x76; 16]);
            backend.fork_layer(&binding, cursor, stack, head_layer, gone_br, "gone");
            backend.fork_layer(&binding, cursor, stack, head_layer, kept_br, "kept");

            let big_v0 = noise(4 * 1024 * 1024, 1);
            let big_v1 = b"small-replacement".to_vec();
            let opened = Opened::open(&overlay_root, backend.selection(), &binding, cursor, mode, "xw");
            let gws = opened.bind(1, gone_br);
            {
                let mut m = Mutation::new(&gws).unwrap();
                let ext_ser = m.resolve("/extent.bin").unwrap().serial;
                m.write_at(ext_ser, off as u64, &patch_a).unwrap();
                set_attrs_mtime(&mut m, ext_ser);
                m.write("/big.txt", &big_v0, Some(0o644)).unwrap();
                let big_ser = m.resolve("/big.txt").unwrap().serial;
                set_attrs_mtime(&mut m, big_ser);
                m.finish().unwrap();
            }
            let _g1 = do_commit(&opened, &gws, "xver gone v0");
            {
                let mut m = Mutation::new(&gws).unwrap();
                let ext_ser = m.resolve("/extent.bin").unwrap().serial;
                m.write_at(ext_ser, off as u64, &patch_b).unwrap();
                set_attrs_mtime(&mut m, ext_ser);
                m.write("/big.txt", &big_v1, Some(0o644)).unwrap();
                let big_ser = m.resolve("/big.txt").unwrap().serial;
                set_attrs_mtime(&mut m, big_ser);
                m.finish().unwrap();
            }
            let g2 = do_commit(&opened, &gws, "xver gone overwrite");
            opened.unmount(gws);

            let kws = opened.bind(2, kept_br);
            {
                let mut m = Mutation::new(&kws).unwrap();
                let ext_ser = m.resolve("/extent.bin").unwrap().serial;
                m.write_at(ext_ser, off as u64, &patch_b).unwrap();
                set_attrs_mtime(&mut m, ext_ser);
                m.write("/big.txt", &big_v1, Some(0o644)).unwrap();
                let big_ser = m.resolve("/big.txt").unwrap().serial;
                set_attrs_mtime(&mut m, big_ser);
                m.finish().unwrap();
            }
            let k1 = do_commit(&opened, &kws, "xver kept v1");
            opened.unmount(kws);
            opened.stop();

            backend.remove_branch(&binding, cursor, gone_br);
            let (cmp1, _) = backend.compact(&binding, cursor, 9);
            let ver1 = backend.verify(&binding, cursor);
            assert_eq!(ver1.fail, 0, "xver verify failed");

            format!(
                "{{\"scenario\":\"xver-write\",\"backend\":\"{}\",\"mode\":\"{}\",\"c_gone_overwrite\":{},\"c_kept\":{},\"compact1\":{},\"verify1\":{},\"sha256_extent_v1\":\"{}\",\"sha256_big_v1\":\"{}\"}}",
                backend_name, mode_str, g2.json(), k1.json(), cmp1.json(), ver1.json(),
                sha256_hex(&v_b), sha256_hex(&big_v1)
            )
        }
        "xver-from-201" => {
            // Read a Store initialized and overwritten by unmodified 2.0.1, then overwrite again under 32x,
            // remove `old` branch holding v0, compact, and verify.
            let proj_name = arg_val(&args, "--project").unwrap_or_else(|| PROJECT.to_owned());
            let expected_v0_sha = arg_val(&args, "--expected-sha").unwrap_or_default();
            let (stack, main_br) = backend.branch_by_name(&binding, cursor, &proj_name, "main");
            let (_s2, work_br) = backend.branch_by_name(&binding, cursor, &proj_name, "work");
            let _ = stack;

            // Read existing 2.0.1-written /extent.bin on work_br first.
            let ro = Opened::open(&overlay_root, backend.selection(), &binding, cursor, mode, "xr");
            let rws = ro.bind(1, work_br);
            let got = read_full_file(&rws, "/extent.bin", 8 * 1024 * 1024);
            let read_sha = sha256_hex(&got);
            if !expected_v0_sha.is_empty() {
                assert_eq!(read_sha, expected_v0_sha, "201_to_32x initial read sha mismatch");
            }
            // Now overwrite in-place on work_br under `mode`.
            let patch = noise(1024 * 1024, 777);
            {
                let mut m = Mutation::new(&rws).unwrap();
                let serial = m.resolve("/extent.bin").unwrap().serial;
                m.write_at(serial, 1024 * 1024, &patch).unwrap();
                m.finish().unwrap();
            }
            let c1 = do_commit(&ro, &rws, "32x overwrite on 201 store");
            ro.unmount(rws);
            ro.stop();

            // Remove `main` so only `work` (and its ancestor chain if pinned by 2.0.1 delta) matters.
            backend.remove_branch(&binding, cursor, main_br);
            let (cmp1, _) = backend.compact(&binding, cursor, 11);
            let ver1 = backend.verify(&binding, cursor);
            assert_eq!(ver1.fail, 0, "201_to_32x verify failed");

            let mut want = got;
            want[1024 * 1024..2 * 1024 * 1024].copy_from_slice(&patch);
            let ro2 = Opened::open(&overlay_root, backend.selection(), &binding, cursor, mode, "xr2");
            let rws2 = ro2.bind(2, work_br);
            assert_eq!(sha256_hex(&read_full_file(&rws2, "/extent.bin", want.len())), sha256_hex(&want));
            ro2.unmount(rws2);
            ro2.stop();

            format!(
                "{{\"scenario\":\"xver-from-201\",\"backend\":\"{}\",\"mode\":\"{}\",\"read_201_sha\":\"{}\",\"c1\":{},\"compact1\":{},\"verify1\":{},\"disk_after_cmp1\":{}}}",
                backend_name, mode_str, read_sha, c1.json(), cmp1.json(), ver1.json(), backend.disk_bytes()
            )
        }
        other => panic!("unknown scenario {other}"),
    };

    let ru_end = rusage_self();
    let total_wall_ms = wall_start.elapsed().as_secs_f64() * 1e3;
    let vm_rss_kib = proc_status_u64("VmRSS:");
    let threads = proc_status_u64("Threads:");
    let cpu_user_ms = ru_end.user_ms - ru_start.user_ms;
    let cpu_sys_ms = ru_end.sys_ms - ru_start.sys_ms;

    println!(
        "{{\"data\":{},\"axes\":{{\"wall_ms\":{:.2},\"cpu_user_ms\":{:.2},\"cpu_sys_ms\":{:.2},\"peak_rss_kib\":{},\"retained_vmrss_kib\":{},\"threads\":{},\"read_cache_bytes\":{},\"tracker_entry_cap\":4096}}}}",
        result_json, total_wall_ms, cpu_user_ms, cpu_sys_ms, ru_end.max_rss_kib, vm_rss_kib, threads, READ_CACHE_BYTES
    );
}
