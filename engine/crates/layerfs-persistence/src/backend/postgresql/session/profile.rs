//! Per-transaction settings and server TCP keepalive settings.
//!
//! Per-transaction settings (`schema`, `synchronous_commit`, the lane wait) are
//! applied with `SET LOCAL` inside the transaction they govern, in the same round
//! trip as `BEGIN`, so a transaction-pooling proxy never carries them to another
//! session. Server TCP keepalive GUCs use session `SET` piggybacked on the open and
//! reopen messages (`schema.rs`, `reopen.rs`) and `SET LOCAL` on lane `BEGIN`.
use crate::backend::error::BackendError;
use crate::{PostgresSelection, SynchronousCommit};

/// The checked settings of one PostgreSQL Store selection.
#[derive(Clone, Debug)]
pub(crate) struct Settings {
    pub(crate) schema: String,
    pub(crate) synchronous_commit: SynchronousCommit,
    pub(crate) lock_timeout_ms: u32,
    pub(crate) reader_idle_check_ms: u32,
    /// Session `SET`s for the server's TCP keepalive GUCs, appended to
    /// messages already sent (or empty when URL/conninfo opts out).
    pub(crate) keepalive: &'static str,
    /// `SET LOCAL` twin of `keepalive` for the lane's `BEGIN` batch.
    pub(crate) keepalive_local: &'static str,
}

const KEEPALIVE_SET: &str = "SET tcp_keepalives_idle = 10; SET tcp_keepalives_interval = 3; SET tcp_keepalives_count = 3; SET tcp_user_timeout = 30000; ";
pub(crate) const KEEPALIVE_SET_COUNT: usize = 4;
const KEEPALIVE_SET_LOCAL: &str = "; SET LOCAL tcp_keepalives_idle = 10; SET LOCAL tcp_keepalives_interval = 3; SET LOCAL tcp_keepalives_count = 3; SET LOCAL tcp_user_timeout = 30000";

fn scan_val(s: &str, kw: bool) -> (String, &str) {
    let body = s.strip_prefix('\'').filter(|_| kw).unwrap_or(s);
    let (q, mut it, mut out) = (body.len() != s.len(), body.chars(), String::new());
    while let Some(c) = it.next() {
        if c == '\\' {
            out.extend(it.next());
        } else if (q && c == '\'') || (!q && c.is_whitespace()) {
            return (out, it.as_str());
        } else {
            out.push(c);
        }
    }
    (out, "")
}

fn unpercent(s: &str) -> String {
    let hex = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    let (b, mut o, mut i) = (s.as_bytes(), Vec::new(), 0);
    while i < b.len() {
        let pair = (b[i] == b'%').then(|| b.get(i + 1..i + 3)).flatten();
        let dec = pair.and_then(|p| Some(hex(p[0])? * 16 + hex(p[1])?));
        o.push(dec.unwrap_or(b[i]));
        i += if dec.is_some() { 3 } else { 1 };
    }
    String::from_utf8_lossy(&o).to_ascii_lowercase()
}

// `keepalives*` are driver keys; `tcp_keepalives_*` are server GUCs set via `options`.
fn ka_guc(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n == "tcp_user_timeout" || n.starts_with("keepalives") || n.starts_with("tcp_keepalives_")
}

fn opts_has_ka(opts: &str) -> bool {
    let (mut s, mut pc, mut hit) = (opts.trim_start(), false, false);
    while !s.is_empty() {
        let (w, next) = scan_val(s, false);
        let b = w.strip_prefix("-c").or_else(|| w.strip_prefix("--"));
        let a = pc.then_some(w.as_str()).or(b);
        let g = a.and_then(|v| v.split_once('=')).map_or("", |p| p.0);
        hit |= ka_guc(&g.replace('-', "_"));
        pc = w == "-c";
        s = next.trim_start();
    }
    hit
}

/// Whether a URL (`postgres://`/`postgresql://`) or keyword conninfo sets a
/// keepalive parameter key or an `options` GUC (`-c`/`--` assignment of
/// `tcp_user_timeout` or `tcp_keepalives_*`, unescaped per libpq and
/// `pg_split_opts`). Values merely naming a GUC never opt out. A URL skips
/// credentials before its first `@` and takes the query after the first `?`
/// after that (no `#` fragment cut), split on `&`, matching the driver.
pub(crate) fn has_keepalive_param(url: &str) -> bool {
    let ka = |k: &str, v: &str| ka_guc(k) || (k == "options" && opts_has_ka(v));
    if url.starts_with("postgres://") || url.starts_with("postgresql://") {
        let rest = url.split_once('@').map_or(url, |x| x.1);
        let q = rest.split_once('?').map_or("", |x| x.1);
        return q.split('&').any(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            ka(&unpercent(k), &unpercent(v))
        });
    }
    let (mut s, mut hit) = (url.trim_start(), false);
    while !s.is_empty() {
        let stop = |c: char| c.is_whitespace() || c == '=';
        let end = s.find(stop).unwrap_or(s.len());
        let (key, after) = (&s[..end], s[end..].trim_start());
        if let Some(rest) = after.strip_prefix('=').filter(|_| !key.is_empty()) {
            let (val, next) = scan_val(rest.trim_start(), true);
            hit |= ka(&key.to_ascii_lowercase(), &val);
            s = next.trim_start();
        } else {
            break;
        }
    }
    hit
}

impl Settings {
    pub(crate) fn new(selection: &PostgresSelection) -> Result<Self, BackendError> {
        let schema = &selection.schema;
        let valid = !schema.is_empty()
            && schema.len() <= 63
            && schema
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
            && !schema.as_bytes()[0].is_ascii_digit()
            && !schema.starts_with("pg_");
        if !valid {
            return Err(BackendError::Integrity);
        }
        let custom = has_keepalive_param(&selection.url);
        Ok(Self {
            schema: schema.clone(),
            synchronous_commit: selection.synchronous_commit,
            lock_timeout_ms: selection.lock_timeout_ms,
            reader_idle_check_ms: selection.reader_idle_check_ms,
            keepalive: if custom { "" } else { KEEPALIVE_SET },
            keepalive_local: if custom { "" } else { KEEPALIVE_SET_LOCAL },
        })
    }

    /// One read snapshot: every statement of the transaction sees one state.
    pub(crate) fn read_begin(&self) -> String {
        format!(
            "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY; SET LOCAL search_path TO {}",
            self.schema
        )
    }

    /// [`Self::read_begin`] bounded by `lock_timeout`, for a reopen's
    /// prepares (#862): parsing a statement locks the tables it names, so an
    /// operator lock refuses the prepare `Busy` instead of holding the reopen.
    pub(crate) fn bounded_read_begin(&self) -> String {
        format!(
            "{}; SET LOCAL lock_timeout TO {}",
            self.read_begin(),
            self.lock_timeout_ms
        )
    }

    /// A write: READ COMMITTED, never SERIALIZABLE. With `lane`, it first
    /// waits for the Store's lane row, so writes of every process run one at
    /// a time; a write nested in this thread's held lane already owns it.
    pub(crate) fn write_begin(&self, lane: bool) -> String {
        let mut sql = format!(
            "BEGIN ISOLATION LEVEL READ COMMITTED; SET LOCAL search_path TO {}; \
             SET LOCAL synchronous_commit TO {}",
            self.schema,
            self.synchronous_commit.setting()
        );
        if lane {
            sql.push_str(&self.lane_lock());
        }
        sql
    }

    /// A writable repeatable-read snapshot that does **not** wait for the
    /// publication lane. The mark reads every history, locator and pack row
    /// from one fixed snapshot and writes only `kept_node`; publications into
    /// other tables never overlap it, and a second mark is the only writer
    /// contending for its rows.
    ///
    /// The server's JIT compiler is off for this transaction. The planner's
    /// estimate for the history closure crosses the JIT threshold on any
    /// Store, and compiling it then costs hundreds of milliseconds for a
    /// statement that runs in about ten.
    pub(crate) fn snapshot_begin(&self) -> String {
        format!(
            "BEGIN ISOLATION LEVEL REPEATABLE READ; SET LOCAL search_path TO {}; \
             SET LOCAL synchronous_commit TO {}; SET LOCAL jit TO off",
            self.schema,
            self.synchronous_commit.setting()
        )
    }

    /// A publication: like `write_begin(false)` with the lane's
    /// `lock_timeout`; the body takes the lane row itself, after its pack
    /// bodies are sent, with [`Self::lane_row`]. A mount's GC registration
    /// (`Mode::Admit`) begins the same way and never takes the lane row.
    ///
    /// Its statements run by one plan for any values, made once per
    /// connection: the rows statement took 6 to 8 ms to plan at each Commit
    /// and under 1 ms to run. Each id in it reaches its table by one probe of
    /// a key (`OFFSET 0`), so that plan suits every size of a request. It
    /// must suit every size of the Store too: a connection that made it while
    /// a table had few rows would scan that table for each id once it has
    /// grown, so sequential scans are off. A join of the ids could still read
    /// the whole table through its index, so one that is sent here carries
    /// the condition of the reads ([`super::prepare`]).
    ///
    /// The server's JIT compiler is off for this transaction, as for the
    /// mark: the rows statement's plans were estimated above
    /// `jit_above_cost`, and compiling took ~200 ms for a statement that runs
    /// in a few (#342: 13 of a relink's 53 registrations, 2.6 s).
    pub(crate) fn publish_begin(&self) -> String {
        format!(
            "{}; SET LOCAL lock_timeout TO {}; SET LOCAL jit TO off; \
             SET LOCAL plan_cache_mode TO force_generic_plan; \
             SET LOCAL enable_seqscan TO off",
            self.write_begin(false),
            self.lock_timeout_ms
        )
    }

    /// The statements that wait for and lock the Store's lane row and
    /// exclusive Store advisory key, then pass the lane barrier.
    pub(crate) fn lane_row(schema: &str) -> String {
        let (sl_class, sl_key) = store_lane_key(schema);
        format!(
            "SELECT 1 FROM store_lane WHERE id = 1 FOR UPDATE; SELECT pg_advisory_xact_lock({sl_class}, {sl_key}); {}",
            lane_barrier(schema)
        )
    }

    /// #389 stage F / round-2 D: per-Branch advisory transaction lock taken
    /// after the pack writes and before the head check and the rows, avoiding tuple-lock
    /// convoys and Store-wide barrier serialization.
    pub(crate) fn branch_lane_row(schema: &str, branch: &[u8]) -> String {
        let (sl_class, sl_key) = store_lane_key(schema);
        let (br_class, br_key) = branch_key(schema, branch);
        format!("SELECT pg_advisory_xact_lock_shared({sl_class}, {sl_key}); SELECT pg_advisory_xact_lock({br_class}, {br_key})")
    }

    /// Held per-Branch lane for `publish_lane_unmoved` / race-fallback merges:
    /// holds the Store advisory key shared and the Branch advisory key
    /// exclusively so a hot Branch never stalls other Branches (#389 round-2 D/N3).
    pub(crate) fn branch_lane_begin(&self, branch: &[u8]) -> String {
        let (sl_class, sl_key) = store_lane_key(&self.schema);
        let (br_class, br_key) = branch_key(&self.schema, branch);
        format!(
            "BEGIN ISOLATION LEVEL READ COMMITTED; SET LOCAL search_path TO {}{}; SET LOCAL lock_timeout TO {}; SELECT pg_advisory_xact_lock_shared({sl_class}, {sl_key}); SELECT pg_advisory_xact_lock({br_class}, {br_key})",
            self.schema, self.keepalive_local, self.lock_timeout_ms
        )
    }

    /// Appended to the `BEGIN` of a write nested in this thread's held lane:
    /// the barrier key, held shared until the transaction ends, so a new lane
    /// holder's barrier waits for this write (see [`lane_barrier`]).
    pub(crate) fn in_lane(&self) -> String {
        let (class, key) = barrier_key(&self.schema);
        // A nested write can meet an independent digest writer even while
        // this thread holds the lane. Bound the wait in the same BEGIN batch.
        format!(
            "; SET LOCAL lock_timeout TO {}; SELECT pg_advisory_xact_lock_shared({class}, {key})",
            self.lock_timeout_ms
        )
    }

    /// The held publication lane: one open transaction owning the lane row.
    pub(crate) fn lane_begin(&self) -> String {
        let lock = self.lane_lock();
        format!(
            "BEGIN ISOLATION LEVEL READ COMMITTED; SET LOCAL search_path TO {}{}{}",
            self.schema, self.keepalive_local, lock
        )
    }

    fn lane_lock(&self) -> String {
        format!(
            "; SET LOCAL lock_timeout TO {}; {}",
            self.lock_timeout_ms,
            Self::lane_row(&self.schema)
        )
    }
}

/// The two-key advisory lock of one Store's lane barrier (finding #10): a
/// fixed class and a stable hash of the schema name. The two-key form is a
/// separate key space from the one-key GC advisory keys; two schemas whose
/// hashes collide only share a barrier, which can make one wait, never pass.
pub(crate) fn barrier_key(schema: &str) -> (i32, i32) {
    // FNV-1a, 32 bits: stable across processes, builds and machines.
    let hash = schema.bytes().fold(0x811c_9dc5_u32, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
    });
    (0x4c46_4c4e, hash as i32)
}

/// Two-key advisory lock for Store-wide exclusive vs shared lane coordination
/// (`"LFSL"`), separate from `barrier_key` and GC's one-key advisory space.
pub(crate) fn store_lane_key(schema: &str) -> (i32, i32) {
    let hash = schema.bytes().fold(0x811c_9dc5_u32, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
    });
    (0x4c46_534c, hash as i32)
}

/// Two-key advisory lock for one Branch (`"LFBR"`), serializing head checks,
/// merges, and advances on that Branch without tuple-lock convoys.
pub(crate) fn branch_key(schema: &str, branch: &[u8]) -> (i32, i32) {
    let hash = schema
        .bytes()
        .chain(std::iter::once(0u8))
        .chain(branch.iter().copied())
        .fold(0x811c_9dc5_u32, |hash, byte| {
            (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
        });
    (0x4c46_4252, hash as i32)
}

/// Run by every writer right after it locks the lane row, under the same
/// `lock_timeout`. Writes nested in a held lane commit on the session
/// connection while the row lock lives in the lane connection's transaction;
/// if that connection dies (an idle-in-transaction timeout, a keepalive or an
/// administrator), the row is free while such a write may still be running.
/// Each nested write holds the barrier key shared for its whole transaction
/// and checks before `COMMIT` that its lane transaction is still open; a new
/// holder takes the key exclusively and lets it go at once, so it waits for
/// any nested write of the previous holder still in flight before it reads
/// anything. Together they keep the head check and the `object_location`
/// existence probe exact without a unique key or a second database.
///
/// The take and the release are one statement (the subquery is an
/// optimization fence, so the lock is taken first): as two statements, an
/// error between them left the key held at session level, which `ROLLBACK`
/// does not end, on a connection that is then reused, and every later nested
/// write's shared key waited for it forever (#776 P6).
fn lane_barrier(schema: &str) -> String {
    let (class, key) = barrier_key(schema);
    format!(
        "SELECT pg_advisory_unlock({class}, {key}) \
           FROM (SELECT pg_advisory_lock({class}, {key}) OFFSET 0) AS barrier"
    )
}

/// Appended to the `ROLLBACK` of a transaction that may have run
/// [`lane_barrier`]: a statement cancelled after its lock and before its
/// release leaves the key held at session level, and no barrier is ever held
/// past its own statement, so a granted exclusive barrier of this backend is
/// such a leftover and is released. It matches nothing otherwise.
pub(crate) fn barrier_leftover(schema: &str) -> String {
    let (class, key) = barrier_key(schema);
    let unsigned = |value: i32| u32::from_ne_bytes(value.to_ne_bytes());
    format!(
        "; SELECT pg_advisory_unlock({class}, {key}) FROM pg_locks \
          WHERE locktype = 'advisory' AND pid = pg_backend_pid() AND granted \
            AND mode = 'ExclusiveLock' AND objsubid = 2 \
            AND classid = {} AND objid = {}",
        unsigned(class),
        unsigned(key)
    )
}
