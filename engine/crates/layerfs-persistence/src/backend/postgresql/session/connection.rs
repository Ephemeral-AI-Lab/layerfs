//! One PostgreSQL connection per session, with TLS and counted work.
use super::{profile::Settings, rows};
use crate::backend::postgresql::server::status::PostgresStatusError;
use crate::backend::{admission::Admission, error::BackendError};
use crate::{PostgresSelection, SqlWork};
use layerfs_storage::StoragePolicy;
use postgres::{Client, NoTls, SimpleQueryMessage, SimpleQueryRow, Statement};
use postgres_native_tls::MakeTlsConnector;
use std::{
    collections::{HashMap, HashSet},
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    str::FromStr,
    sync::{
        atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering},
        Arc, Condvar, Mutex, OnceLock,
    },
    time::{Duration, Instant},
};
use tokio_postgres::{
    config::{Host, LoadBalanceHosts, SslMode},
    Config,
};

/// Prepared statements kept per connection before the cache is cleared.
const STATEMENT_CACHE: usize = 256;

pub(crate) struct State {
    pub(crate) client: super::driver::Driver,
    statements: HashMap<String, Statement>,
    pub(crate) quarantined: bool,
    pub(crate) work: SqlWork,
    /// The backend of the current connection as the open's check (or a
    /// reopen's) read it: its pid and, when the role may see it, its start
    /// (microseconds since the epoch), which together name it even if the
    /// pid is reused. `None` until a check read it.
    pub(crate) backend: Option<(i64, Option<i64>)>,
    /// The backends of connections a quarantine closed and nobody has yet
    /// seen gone: a lost reply's resolution ends each before the lane pass
    /// (`Session::pass_lane`), and a reopen first (`Session::reopen`).
    pub(crate) lost: Vec<LostBackend>,
    /// Ordinary connections closed so far: the epoch of the current one. A
    /// turn pinned to an epoch (`Session::ready_pinned`) runs only on the
    /// connection that epoch names, so keys taken there are still held.
    pub(crate) closed: u64,
}

/// The backend of a connection a quarantine closed, until it is seen gone.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct LostBackend {
    /// Its pid and start as [`State::backend`] held them.
    pub(crate) backend: (i64, Option<i64>),
    /// The backend this session's session locks named while that connection
    /// served (`Session::backend_pid`), stamped when a reopen resets it;
    /// `None` while it is still the session's own.
    pub(crate) noted: Option<i64>,
}

impl State {
    pub(super) fn diagnostic(client: super::driver::Driver) -> Self {
        Self {
            client,
            statements: HashMap::new(),
            quarantined: false,
            work: SqlWork {
                connects: 1,
                ..SqlWork::default()
            },
            backend: None,
            lost: Vec::new(),
            closed: 0,
        }
    }

    /// Quarantines the session after an uncertain outcome. An ordinary
    /// connection is closed (finding #3), so the server ends its backend.
    /// Kept open, that backend stayed until this process exited: a
    /// transaction the server aborted with an error has already released its
    /// row locks, but session advisory keys survive any abort, and an
    /// uncertain outcome that left the transaction live (a lost reply, or a
    /// body error classed uncertain) kept every row lock, a write's
    /// `store_lane` row included, so every other writer met `Busy` after its
    /// lock wait. Closing ends all of it. Nothing is replayed and the outcome
    /// stays unknown. The closed backend is recorded in [`State::lost`] until
    /// it is proven gone. A session that does not reopen refuses every later
    /// call before it reaches a connection, and the caller opens a new
    /// session; one that does (the Store service's writer and readers) opens
    /// one new connection at its next call (`session/reopen.rs`). GC intent rows are not
    /// touched: an intent's owner stays live by its recorded process, not by
    /// this connection. A diagnostic driver keeps its connection: it is
    /// read-only, holds no lane, and its deadline and cancellation outcome
    /// are still read.
    pub(crate) fn quarantine(&mut self) {
        self.quarantined = true;
        if matches!(self.client, super::driver::Driver::Ordinary(_)) {
            // Its backend may still be finishing what it was sent. One no
            // check read (an open's own check failing) serves nothing more.
            self.closed += 1;
            if let Some(backend) = self.backend.take() {
                self.lost.push(LostBackend {
                    backend,
                    noted: None,
                });
            }
            // Close first: a cached statement holds only a weak reference to
            // the client, so once it is closed dropping the cache queues no
            // `Close` for a silent server to leave unanswered.
            let _ = std::mem::replace(&mut self.client, super::driver::Driver::Closed).close();
            self.statements.clear();
        }
    }

    /// One prepared statement for `sql`, prepared once per connection.
    pub(crate) fn statement(&mut self, sql: &str) -> Result<Statement, super::driver::Error> {
        if let Some(statement) = self.statements.get(sql) {
            return Ok(statement.clone());
        }
        self.work.prepares += 1;
        self.work.round_trips += 1;
        let statement = self.client.prepare(sql)?;
        if self.statements.len() >= STATEMENT_CACHE {
            self.statements.clear();
        }
        self.statements.insert(sql.to_owned(), statement.clone());
        Ok(statement)
    }

    /// One prepared statement for each of `sqls`, in order. Those not yet
    /// prepared on this connection are prepared in one flight (one round
    /// trip, however many), each counted in `prepares`; every reply is
    /// collected, and the first failure is returned once the others are
    /// cached. A prepare the client never sent (unencodable, or after one
    /// that was) fails definitely ([`super::driver::Error::unsent`]). With
    /// `begin`, it is sent before the prepares and `COMMIT` after them in the
    /// same flight: a read transaction whose `SET LOCAL search_path` resolves
    /// the unqualified names of the texts, counted as one read transaction
    /// when it is sent; its `begin` or `COMMIT` failing fails the call.
    pub(crate) fn statements_in(
        &mut self,
        sqls: &[&str],
        begin: Option<&str>,
    ) -> Result<Vec<Statement>, super::driver::Error> {
        // Resolve cached statements first: inserting may clear the cache.
        let mut found: Vec<Option<Statement>> = sqls
            .iter()
            .map(|sql| self.statements.get(*sql).cloned())
            .collect();
        let mut seen = HashSet::new();
        let missing: Vec<&str> = sqls
            .iter()
            .zip(&found)
            .filter(|(sql, cached)| cached.is_none() && seen.insert(**sql))
            .map(|(sql, _)| *sql)
            .collect();
        if missing.is_empty() {
            return Ok(found.into_iter().flatten().collect());
        }
        self.work.prepares += missing.len() as u64;
        self.work.round_trips += 1;
        let answered = self.client.prepare_all(&missing, begin)?;
        if begin.is_some() {
            self.work.transactions += 1;
            self.work.commits += u64::from(answered.around.is_ok());
        }
        answered.around?;
        let (sent, replies) = (answered.sent, answered.statements);
        let mut prepared = HashMap::with_capacity(missing.len());
        let mut failed = None;
        for (index, (sql, reply)) in missing.into_iter().zip(replies).enumerate() {
            // A prepare never sent lost no reply: its failure is definite.
            let reply = reply.map_err(|e| if index < sent { e } else { e.unsent() });
            match reply {
                Ok(statement) => {
                    if self.statements.len() >= STATEMENT_CACHE {
                        self.statements.clear();
                    }
                    self.statements.insert(sql.to_owned(), statement.clone());
                    prepared.insert(sql, statement);
                }
                Err(e) => {
                    failed.get_or_insert(e);
                }
            }
        }
        if let Some(e) = failed {
            return Err(e);
        }
        for (sql, slot) in sqls.iter().zip(&mut found) {
            if slot.is_none() {
                *slot = prepared.get(sql).cloned();
            }
        }
        found
            .into_iter()
            .map(|statement| statement.ok_or(super::driver::Error::Unsent))
            .collect()
    }
}

impl Drop for State {
    /// Closes an ordinary connection in order (`Terminate`), as the
    /// synchronous client did when it was dropped.
    fn drop(&mut self) {
        let _ = std::mem::replace(&mut self.client, super::driver::Driver::Closed).close();
    }
}

/// The process's one TLS connector (#63): building one loads the system's
/// trust roots, so every connection shares it. `None` when it could not be
/// built; every connection that may negotiate TLS is then refused as before.
/// A connection string with `sslmode=disable` never builds it (#96): the
/// driver never negotiates TLS for one, and on Linux the build costs a
/// process about 40-70 ms (`postgresql_first_open`).
fn tls() -> Result<MakeTlsConnector, BackendError> {
    static TLS: OnceLock<Option<MakeTlsConnector>> = OnceLock::new();
    TLS.get_or_init(|| {
        native_tls::TlsConnector::new()
            .ok()
            .map(MakeTlsConnector::new)
    })
    .clone()
    .ok_or(BackendError::Integrity)
}

/// Connects new clients for this session's selection; TLS follows the
/// connection string's `sslmode` exactly as given (the driver's default is
/// `prefer`, which costs one SSLRequest round trip on a server without TLS);
/// nothing here changes it.
#[derive(Clone)]
pub(crate) struct Connector {
    config: Config,
    /// `None` for `sslmode=disable`, which never uses TLS.
    tls: Option<MakeTlsConnector>,
}

/// Whether `config` names more than one server or enables host load balancing:
/// a writer's session and its lane connection dial independently, so a host
/// list can put them on different servers (#812).
fn is_multihost(config: &Config) -> bool {
    config.get_hosts().len() > 1
        || config.get_hostaddrs().len() > 1
        || config.get_ports().len() > 1
        || config.get_load_balance_hosts() != LoadBalanceHosts::Disable
}

impl Connector {
    pub(crate) fn new(selection: &PostgresSelection, writable: bool) -> Result<Self, BackendError> {
        let mut config = Config::from_str(&selection.url).map_err(|_| BackendError::Integrity)?;
        if writable && is_multihost(&config) {
            return Err(BackendError::MultiHost);
        }
        if config.get_hostaddrs().is_empty() {
            if let [Host::Tcp(host)] = config.get_hosts() {
                if host.eq_ignore_ascii_case("localhost") {
                    let name = host.clone();
                    config.host(&name);
                    config.hostaddr(IpAddr::V4(Ipv4Addr::LOCALHOST));
                    config.hostaddr(IpAddr::V6(Ipv6Addr::LOCALHOST));
                }
            }
        }
        let tls = match config.get_ssl_mode() {
            SslMode::Disable => None,
            _ => Some(tls()?),
        };
        Ok(Self { config, tls })
    }
    /// One new client, made within [`HANDSHAKE`] (the URL's
    /// `connect_timeout` when it sets one): the driver bounds only the
    /// socket, so a server that accepts it and then says nothing (paused or
    /// stopped behind a live port) would hold the call forever. The dial
    /// runs on its own thread; past the limit the call answers
    /// [`Dial::Silent`] and the thread, left with no one to answer, ends
    /// when the server answers or the socket closes. One attempt, no retry.
    pub(crate) fn connect_raw(&self) -> Result<Client, Dial> {
        let limit = self.limit();
        let config = postgres::Config::from(self.config.clone());
        let tls = self.tls.clone();
        let (answer, answered) = std::sync::mpsc::sync_channel(1);
        let dial = move || {
            let _ = answer.send(match tls {
                Some(tls) => config.connect(tls),
                None => config.connect(NoTls),
            });
        };
        let thread = std::thread::Builder::new().name("layerfs-pg-dial".to_owned());
        thread
            .spawn(dial)
            .map_err(|_| Dial::Silent(Duration::ZERO))?;
        match answered.recv_timeout(limit) {
            Ok(made) => made.map_err(Dial::Driver),
            Err(_) => Err(Dial::Silent(limit)),
        }
    }
    /// The dial limit: the URL's `connect_timeout`, else [`HANDSHAKE`].
    fn limit(&self) -> Duration {
        self.config
            .get_connect_timeout()
            .copied()
            .unwrap_or(HANDSHAKE)
    }
    /// Sends `token`'s cancel request with this connector's TLS: a new
    /// connection, no login, no reply awaited beyond its close.
    pub(crate) fn cancel(&self, token: &postgres::CancelToken) -> Result<(), postgres::Error> {
        match &self.tls {
            Some(tls) => token.cancel_query(tls.clone()),
            None => token.cancel_query(NoTls),
        }
    }
    /// One new client that runs `sql` and answers its one row, all of it
    /// (dial, login and statement) within [`Self::limit`]: a proxy that
    /// accepts the login and then queues the statement (a paused PgBouncer,
    /// or a session pool with no free server) is `Closed` at the limit
    /// instead of holding the call. It runs on its own thread as
    /// [`Self::connect_raw`] does, and the client closes before it answers.
    /// Records a successful dial before waiting for the query's reply.
    /// One attempt, no retry.
    fn one_row(&self, sql: &'static str, work: &LaneWork) -> Result<postgres::Row, BackendError> {
        let limit = self.limit();
        let config = postgres::Config::from(self.config.clone());
        let tls = self.tls.clone();
        let (answer, answered) = std::sync::mpsc::sync_channel(1);
        let (connected, dial_report) = std::sync::mpsc::sync_channel(1);
        let run = move || {
            let started = Instant::now();
            let dialled = match tls {
                Some(tls) => config.connect(tls),
                None => config.connect(NoTls),
            };
            if dialled.is_ok() {
                let _ = connected.send(started.elapsed().as_nanos() as u64);
            }
            let row = dialled
                .map_err(|error| Dial::Driver(error).refused())
                .and_then(|mut client| {
                    client
                        .query_one(sql, &[])
                        .map_err(|error| rows::error(&error))
                });
            let _ = answer.send(row);
        };
        let thread = std::thread::Builder::new().name("layerfs-pg-probe".to_owned());
        thread.spawn(run).map_err(|_| BackendError::Closed)?;
        let reply = answered.recv_timeout(limit);
        if let Ok(connect_ns) = dial_report.try_recv() {
            work.add_probe(connect_ns);
        }
        reply.map_err(|_| BackendError::Closed)?
    }
    /// One new synchronous client (the lane, recovery and status reads).
    pub(crate) fn connect(&self) -> Result<Client, BackendError> {
        self.connect_raw().map_err(Dial::refused)
    }
    /// One new ordinary session connection, within the same limit, dialed
    /// on its own runtime instead of a thread.
    pub(crate) fn connect_ordinary(&self) -> Result<super::driver::Ordinary, BackendError> {
        super::driver::Ordinary::connect(&self.config, self.tls.as_ref(), self.limit())
            .map_err(Dial::refused)
    }
    /// One new client for a status read: a refused login or a database that
    /// does not exist is `Denied`, anything else `Unreachable`, each with
    /// the step the doctor's connection check gives it. An error the server
    /// sent is said in the server's words (the driver's own text says only
    /// `db error`).
    pub(crate) fn connect_status(&self) -> Result<Client, PostgresStatusError> {
        use crate::diagnostic::ConnectionStep;
        self.connect_raw().map_err(|dial| match dial {
            Dial::Driver(error) => {
                let why = match error.as_db_error() {
                    Some(db) => db.message().to_owned(),
                    None => error.to_string(),
                };
                match ConnectionStep::of_refused_connection(error.code().map(|c| c.code())) {
                    ConnectionStep::Transport => {
                        PostgresStatusError::Unreachable(ConnectionStep::Transport, why)
                    }
                    step => PostgresStatusError::Denied(step, why),
                }
            }
            Dial::Silent(_) => {
                PostgresStatusError::Unreachable(ConnectionStep::Transport, dial.to_string())
            }
        })
    }
}

/// How long a new connection may take to be made and logged in when its
/// URL sets no `connect_timeout`, and the diagnostic driver's admission
/// limit: half a Store doctor's 10 s budget, so a silent server fails its
/// check with time left to say so (the worker's diagnostic connect has 5 s
/// too).
pub const HANDSHAKE: Duration = Duration::from_secs(5);

/// Why [`Connector::connect_raw`] made no client.
pub(crate) enum Dial {
    /// The driver's own error: the socket refused, or the server answered
    /// with an error.
    Driver(postgres::Error),
    /// No answer within the limit (zero: the dial could not be started).
    Silent(Duration),
}

impl Dial {
    /// The refusal of a dial: no session exists, so no work can have
    /// started: the server refused it with an error, or no connection was
    /// made.
    fn refused(self) -> BackendError {
        match self {
            Self::Driver(e) => match e.code().map(|c| rows::sqlstate(c.code())) {
                Some(BackendError::Unknown) => BackendError::Rejected,
                Some(other) => other,
                None => BackendError::Closed,
            },
            Self::Silent(_) => BackendError::Closed,
        }
    }
}

impl std::fmt::Display for Dial {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Driver(error) => error.fmt(f),
            Self::Silent(limit) if limit.is_zero() => f.write_str("the dial could not be started"),
            Self::Silent(limit) => write!(
                f,
                "the server did not answer within {} s (connect and login)",
                limit.as_secs_f64()
            ),
        }
    }
}

pub(crate) struct Session {
    pub(crate) admission: Admission,
    pub(crate) state: Mutex<State>,
    /// The connection that holds the publication lane, opened on first use.
    pub(crate) lane: Mutex<Option<crate::backend::postgresql::lane::LaneConnection>>,
    pub(crate) writable: bool,
    /// An ordinary session can send paired immutable requests on its one
    /// connection. The diagnostic client uses a separate execution driver.
    pub(crate) paired_immutable_reads: bool,
    pub(crate) settings: Settings,
    /// The server's version and the Store's frozen policy, read by the
    /// open's check (`schema::check`); unset on a session that only reads a
    /// binding.
    pub(crate) server_version: OnceLock<String>,
    pub(crate) policy: OnceLock<StoragePolicy>,
    pub(crate) connector: Connector,
    /// The lane connection's work, counted outside `state` because the lane
    /// is held and released without the session state's lock.
    pub(crate) lane_work: LaneWork,
    /// The one backend a session advisory lock may be held on (spec §5.2 item
    /// 34); `0` until the first lock statement names it. A transaction-pooling
    /// proxy changes it between transactions, which is `Unsupported` for
    /// mounts and compaction.
    pub(crate) backend_pid: AtomicI64,
    /// The `catalog_incarnation` this session opened at (spec §5.2, §10); the
    /// generation fence in [`super::transaction::Session::run_as`] compares
    /// every write transaction against it. `0` until an open's check set it,
    /// which keeps the check's own pre-open reads unfenced. Shared with
    /// `admission_peer` so compaction advances both sessions' fence atomically.
    pub(crate) incarnation: Arc<AtomicU64>,
    /// Pack rows chain locates returned (#758, `metadata::chains`).
    pub(crate) chain_packs: Mutex<super::super::metadata::chains::ChainPacks>,
    /// The intents this session registered and still holds advisory keys
    /// for, each with the keys it took (the key and whether it is shared). A
    /// release unlocks an op's keys only when it takes the op from here, so a
    /// repeated release, or a release of a row another session registered,
    /// never drops a key level a live mount of this session holds
    /// (PostgreSQL counts advisory locks per session), and a release whose
    /// row is already gone still unlocks them.
    /// Every change to it happens inside a writer turn, as does a reopen's
    /// read of it, so the two never interleave (`session/reopen.rs`).
    pub(crate) held_ops: Mutex<HashMap<[u8; 16], Vec<SessionKey>>>,
    /// Whether a quarantined session opens a new connection at its next
    /// top-level call (`Session::reopen`); the Store service enables it on
    /// its writer and readers.
    pub(crate) reopens: AtomicBool,
    /// Whether the mount admission peer's mount statements were prepared
    /// (`prepare_mount_writes`), so a reopen prepares them again.
    pub(crate) mount_writes: AtomicBool,
    /// Whether the writer's Commit head read was prepared
    /// (`prepare_mount_writes`, `mount::commit_texts`), so a reopen prepares
    /// it again.
    pub(crate) commit_reads: AtomicBool,
    /// Whether the writer's create statements were prepared
    /// (`prepare_sdk_writes`, #818 W4), so a reopen prepares them again.
    pub(crate) sdk_writes: AtomicBool,
    /// Mount intents whose admission ended with an unknown outcome: the
    /// next reopen deletes each one's row once, by its op id.
    pub(crate) orphans: Mutex<Vec<[u8; 16]>>,
    /// This session's identity in a call's reopen budget (`reopen::one_call`):
    /// unique in the process, never reused, unlike its address.
    pub(crate) identity: u64,
    /// Separate writable session dedicated to Workspace mount snapshots,
    /// registration and release (#862 Option C), opened lazily on
    /// `prepare_mount_writes` or first mount admission so mounts never queue
    /// behind an unrelated publication write in the writer's in-process FIFO.
    pub(crate) admission_peer: Mutex<Option<Arc<Session>>>,
    /// Deferred #813 transaction-pooler probe `(opened_pid, nonce)` checked
    /// by `open_mount_peer` in its initial `read_backend` query (#274 WS5C).
    pub(crate) pending_pooler_probe: Mutex<Option<(i64, String)>>,
    /// Whether `Session::close` has been called, refusing lazy peer creation.
    pub(crate) closed: AtomicBool,
    /// Bounded pool of parallel upload/staging connections (#389 stage E),
    /// bypassing the daemon's FIFO writer turn for lock-free pack & locator
    /// writes.
    pub(crate) upload_pool: UploadPool,
    /// Per-Branch local mutexes so concurrent Commits to the same Branch
    /// inside one daemon stay ordered instead of racing on `upload_pool`.
    pub(crate) branch_turns: Mutex<HashMap<Vec<u8>, Arc<Mutex<()>>>>,
}

/// Bounded pool of lazily-opened ordinary connections for parallel uploads
/// outside the single FIFO writer turn (#389 stage E).
/// Small fixed cap on parallel upload connections per writable Session
/// (#389 round-4: <= 4 so ~10 daemons stay well below default max_connections=100).
const UPLOAD_POOL_MAX_CONNS: usize = 4;
const UPLOAD_IDLE_TTL: std::time::Duration = std::time::Duration::from_secs(10);
const UPLOAD_REAPER_POLL: std::time::Duration = std::time::Duration::from_secs(3);

pub(crate) struct UploadPool {
    max_conns: usize,
    shared: Arc<UploadPoolShared>,
}

struct UploadPoolShared {
    inner: Mutex<UploadPoolInner>,
    available: Condvar,
}

#[derive(Default)]
struct UploadPoolInner {
    idle: Vec<(State, std::time::Instant)>,
    total: usize,
    closed: bool,
    reaper_started: bool,
}

impl UploadPoolInner {
    fn reap_stale(&mut self, now: std::time::Instant) -> Vec<State> {
        let mut stale = Vec::new();
        let mut kept = Vec::with_capacity(self.idle.len());
        for (state, returned_at) in self.idle.drain(..) {
            if state.quarantined
                || state.client.is_closed()
                || now.saturating_duration_since(returned_at) >= UPLOAD_IDLE_TTL
            {
                self.total = self.total.saturating_sub(1);
                stale.push(state);
            } else {
                kept.push((state, returned_at));
            }
        }
        self.idle = kept;
        stale
    }
}

impl UploadPool {
    pub(crate) fn new(writable: bool) -> Self {
        let max_conns = if !writable { 0 } else { UPLOAD_POOL_MAX_CONNS };
        Self {
            max_conns,
            shared: Arc::new(UploadPoolShared {
                inner: Mutex::new(UploadPoolInner::default()),
                available: Condvar::new(),
            }),
        }
    }

    pub(crate) fn enabled(&self) -> bool {
        self.max_conns > 0
    }

    fn ensure_reaper_started(&self, guard: &mut UploadPoolInner) {
        if guard.reaper_started || guard.closed {
            return;
        }
        guard.reaper_started = true;
        let shared = Arc::clone(&self.shared);
        let _ = std::thread::Builder::new()
            .name("layerfs-pg-upload-reaper".to_owned())
            .spawn(move || loop {
                let stale = {
                    let Ok(g) = shared.inner.lock() else {
                        return;
                    };
                    if g.closed {
                        return;
                    }
                    let (mut g, _) = match shared.available.wait_timeout(g, UPLOAD_REAPER_POLL) {
                        Ok(pair) => pair,
                        Err(_) => return,
                    };
                    if g.closed {
                        return;
                    }
                    g.reap_stale(std::time::Instant::now())
                };
                drop(stale);
            });
    }

    pub(crate) fn checkout(&self, connector: &Connector, timeout_ms: u64) -> Result<UploadGuard<'_>, BackendError> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms.max(100));
        let mut guard = self.shared.inner.lock().map_err(|_| BackendError::Unknown)?;
        loop {
            if guard.closed {
                return Err(BackendError::Closed);
            }
            let now = std::time::Instant::now();
            let stale = guard.reap_stale(now);
            if let Some((state, _)) = guard.idle.pop() {
                drop(guard);
                drop(stale);
                return Ok(UploadGuard {
                    pool: self,
                    state: Some(state),
                });
            }
            drop(stale);
            if guard.total < self.max_conns {
                self.ensure_reaper_started(&mut guard);
                guard.total += 1;
                drop(guard);
                match connector.connect_ordinary() {
                    Ok(ordinary) => {
                        let mut driver = super::driver::Driver::Ordinary(ordinary);
                        let backend = driver
                            .prepare("SELECT pg_backend_pid()::bigint, (SELECT (EXTRACT(EPOCH FROM backend_start) * 1000000)::bigint FROM pg_stat_activity WHERE pid = pg_backend_pid())")
                            .and_then(|stmt| driver.query(&stmt, &[]))
                            .ok()
                            .and_then(|rows| {
                                let row = rows.first()?;
                                let pid: i64 = row.try_get(0).ok()?;
                                let start: Option<i64> = row.try_get(1).ok()?;
                                Some((pid, start))
                            });
                        // Refuse pooled execution if backend_start is unavailable (e.g. transaction pooler)
                        // so we never risk terminating another client's backend on a lost reply.
                        if backend.and_then(|(_, s)| s).is_none() {
                            if let Ok(mut g) = self.shared.inner.lock() {
                                g.total = g.total.saturating_sub(1);
                                self.shared.available.notify_one();
                            }
                            let _ = driver.close();
                            return Err(BackendError::Busy);
                        }
                        return Ok(UploadGuard {
                            pool: self,
                            state: Some(State {
                                client: driver,
                                statements: HashMap::new(),
                                quarantined: false,
                                work: SqlWork {
                                    connects: 1,
                                    ..SqlWork::default()
                                },
                                backend,
                                lost: Vec::new(),
                                closed: 0,
                            }),
                        });
                    }
                    Err(e) => {
                        if let Ok(mut g) = self.shared.inner.lock() {
                            g.total = g.total.saturating_sub(1);
                            self.shared.available.notify_one();
                        }
                        return Err(e);
                    }
                }
            }
            let Some(rem) = deadline.checked_duration_since(std::time::Instant::now()) else {
                return Err(BackendError::Busy);
            };
            let (next, res) = self
                .shared
                .available
                .wait_timeout(guard, rem)
                .map_err(|_| BackendError::Unknown)?;
            guard = next;
            if res.timed_out() && guard.idle.is_empty() && guard.total >= self.max_conns {
                return Err(BackendError::Busy);
            }
        }
    }

    fn checkin(&self, state: State) {
        let mut to_drop = Vec::new();
        if let Ok(mut guard) = self.shared.inner.lock() {
            let now = std::time::Instant::now();
            to_drop.extend(guard.reap_stale(now));
            if !guard.closed && !state.quarantined && !state.client.is_closed() {
                guard.idle.push((state, now));
            } else {
                guard.total = guard.total.saturating_sub(1);
                to_drop.push(state);
            }
            self.shared.available.notify_one();
        }
        drop(to_drop);
    }

    fn release_slot(&self) {
        if let Ok(mut guard) = self.shared.inner.lock() {
            guard.total = guard.total.saturating_sub(1);
            self.shared.available.notify_one();
        }
    }

    pub(crate) fn close_all(&self) {
        if let Ok(mut guard) = self.shared.inner.lock() {
            guard.closed = true;
            let drained: Vec<State> = guard.idle.drain(..).map(|(s, _)| s).collect();
            guard.total = guard.total.saturating_sub(drained.len());
            self.shared.available.notify_all();
            drop(guard);
            drop(drained);
        }
    }
}

/// Panic-safe RAII checkout guard for [`UploadPool`].
pub(crate) struct UploadGuard<'a> {
    pool: &'a UploadPool,
    state: Option<State>,
}

impl UploadGuard<'_> {
    pub(crate) fn state_mut(&mut self) -> &mut State {
        self.state.as_mut().expect("upload guard holds state")
    }
}

impl Drop for UploadGuard<'_> {
    fn drop(&mut self) {
        match self.state.take() {
            Some(state) => self.pool.checkin(state),
            None => self.pool.release_slot(),
        }
    }
}

/// One session advisory key a registered intent holds: the key, and whether
/// it was taken shared.
pub(crate) type SessionKey = (i64, bool);

/// Connections opened and round trips made outside the session state lock
/// (the publication-lane connection and short-lived pooler probes).
#[derive(Default)]
pub(crate) struct LaneWork {
    pub(crate) connects: AtomicU64,
    pub(crate) connect_ns: AtomicU64,
    pub(crate) probe_connects: AtomicU64,
    pub(crate) round_trips: AtomicU64,
}

impl LaneWork {
    pub(crate) fn add(&self, connects: u64, round_trips: u64) {
        self.connects.fetch_add(connects, Ordering::Relaxed);
        self.round_trips.fetch_add(round_trips, Ordering::Relaxed);
    }

    pub(crate) fn add_connect_ns(&self, connect_ns: u64) {
        self.connect_ns.fetch_add(connect_ns, Ordering::Relaxed);
    }

    pub(crate) fn add_probe(&self, connect_ns: u64) {
        self.probe_connects.fetch_add(1, Ordering::Relaxed);
        self.connect_ns.fetch_add(connect_ns, Ordering::Relaxed);
    }
}

impl Session {
    /// Returns the per-Branch mutex keeping same-Branch Commits ordered inside
    /// one daemon even when `upload_pool` runs different Branches in parallel.
    pub(crate) fn branch_turn(&self, branch: &[u8]) -> Arc<Mutex<()>> {
        let mut map = self
            .branch_turns
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if map.len() > 64 {
            map.retain(|k, v| Arc::strong_count(v) > 1 || k.as_slice() == branch);
        }
        Arc::clone(
            map.entry(branch.to_vec())
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }
    pub(crate) fn connect_diagnostic_admitted(
        selection: &PostgresSelection,
        deadline: Option<Instant>,
        admission: Instant,
        resolver: &mut crate::diagnostic::Resolver<'_>,
        cancelled: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<Self, BackendError> {
        let settings = Settings::new(selection)?;
        let connector = Connector::new(selection, false)?;
        let started = Instant::now();
        let client = super::driver::Driver::diagnostic_admitted(
            selection, deadline, admission, resolver, cancelled,
        )
        .map_err(|error| error.backend())?;
        let mut state = State::diagnostic(client);
        state.work.connect_ns = started.elapsed().as_nanos() as u64;
        Ok(Self {
            admission: Admission::default(),
            state: Mutex::new(state),
            lane: Mutex::new(None),
            writable: false,
            paired_immutable_reads: false,
            settings,
            server_version: OnceLock::new(),
            policy: OnceLock::new(),
            connector,
            lane_work: LaneWork::default(),
            backend_pid: AtomicI64::new(0),
            incarnation: Arc::new(AtomicU64::new(0)),
            chain_packs: Mutex::default(),
            held_ops: Mutex::default(),
            reopens: AtomicBool::new(false),
            mount_writes: AtomicBool::new(false),
            commit_reads: AtomicBool::new(false),
            sdk_writes: AtomicBool::new(false),
            orphans: Mutex::default(),
            identity: super::reopen::identity(),
            admission_peer: Mutex::new(None),
            pending_pooler_probe: Mutex::new(None),
            closed: AtomicBool::new(false),
            upload_pool: UploadPool::new(false),
            branch_turns: Mutex::new(HashMap::new()),
        })
    }
    pub(crate) fn connect(
        selection: &PostgresSelection,
        writable: bool,
    ) -> Result<Self, BackendError> {
        let settings = Settings::new(selection)?;
        let connector = Connector::new(selection, writable)?;
        let started = Instant::now();
        let client = connector.connect_ordinary()?;
        let connect_ns = started.elapsed().as_nanos() as u64;
        Ok(Self {
            admission: Admission::default(),
            state: Mutex::new(State {
                client: super::driver::Driver::Ordinary(client),
                statements: HashMap::new(),
                quarantined: false,
                // The connection; the open's check reads the server version.
                work: SqlWork {
                    connects: 1,
                    connect_ns,
                    ..SqlWork::default()
                },
                backend: None,
                lost: Vec::new(),
                closed: 0,
            }),
            lane: Mutex::new(None),
            writable,
            paired_immutable_reads: true,
            settings,
            server_version: OnceLock::new(),
            policy: OnceLock::new(),
            connector,
            lane_work: LaneWork::default(),
            backend_pid: AtomicI64::new(0),
            incarnation: Arc::new(AtomicU64::new(0)),
            chain_packs: Mutex::default(),
            held_ops: Mutex::default(),
            reopens: AtomicBool::new(false),
            mount_writes: AtomicBool::new(false),
            commit_reads: AtomicBool::new(false),
            sdk_writes: AtomicBool::new(false),
            orphans: Mutex::default(),
            identity: super::reopen::identity(),
            admission_peer: Mutex::new(None),
            pending_pooler_probe: Mutex::new(None),
            closed: AtomicBool::new(false),
            upload_pool: UploadPool::new(writable),
            branch_turns: Mutex::new(HashMap::new()),
        })
    }

    /// One unprepared simple-query string, in one round trip: its rows, one
    /// list per statement in order. Used only by an open's check, before
    /// the session serves anything; a failure leaves the session unusable
    /// (it is dropped), so nothing here rolls back. Counted as one statement,
    /// as a script is (`Transaction::batch`); `transaction` says whether it
    /// was one.
    pub(crate) fn simple(
        &self,
        sql: &str,
        transaction: bool,
    ) -> Result<Vec<Vec<SimpleQueryRow>>, BackendError> {
        let start = Instant::now();
        let mut state = self.state.lock().map_err(|_| BackendError::Unknown)?;
        let result = state.client.simple_query(sql);
        let elapsed = start.elapsed().as_nanos() as u64;
        let work = &mut state.work;
        work.statements += 1;
        work.round_trips += 1;
        work.statement_ns += elapsed;
        let messages = result.map_err(|e| e.backend())?;
        let mut groups = Vec::new();
        let mut rows = Vec::new();
        for message in messages {
            match message {
                SimpleQueryMessage::Row(row) => rows.push(row),
                SimpleQueryMessage::CommandComplete(_) => groups.push(std::mem::take(&mut rows)),
                _ => {}
            }
        }
        let work = &mut state.work;
        work.returned_rows += groups.iter().map(|g| g.len() as u64).sum::<u64>();
        work.returned_bytes += groups
            .iter()
            .flat_map(|g| g.iter())
            .map(rows::simple_row_bytes)
            .sum::<u64>();
        if transaction {
            work.transactions += 1;
            work.commits += 1;
            work.transaction_ns += elapsed;
        } else {
            work.read_snapshots += 1;
        }
        Ok(groups)
    }

    /// Notes that this session holds `keys` for registered op `op`. Returns
    /// the keys an earlier registration of the same op still held, which the
    /// caller unlocks so the op keeps one level of each key. Called inside
    /// the writer turn whose connection holds `keys`.
    pub(crate) fn hold_op(&self, op: [u8; 16], keys: Vec<SessionKey>) -> Option<Vec<SessionKey>> {
        self.held_ops
            .lock()
            .ok()
            .and_then(|mut ops| ops.insert(op, keys))
    }

    /// Takes `op` from the ops this session holds keys for, with its keys:
    /// `Some` only the first time, and only when this session registered it.
    /// Called inside a writer turn.
    pub(crate) fn take_op(&self, op: &[u8; 16]) -> Option<Vec<SessionKey>> {
        self.held_ops.lock().ok().and_then(|mut ops| ops.remove(op))
    }

    /// Records the backend that took a session advisory lock (seeded from the
    /// open check's backend for writable sessions). Every later lock/unlock
    /// statement must run on the same backend. `false` means the connection is
    /// transaction-pooled and cannot hold the lock across transactions (spec
    /// §5.2 item 34, #813).
    pub(crate) fn note_backend(&self, pid: i64) -> bool {
        if pid <= 0 {
            return false;
        }
        match self
            .backend_pid
            .compare_exchange(0, pid, Ordering::SeqCst, Ordering::SeqCst)
        {
            Ok(_) => true,
            Err(current) => current == pid,
        }
    }

    /// Sets a session-scoped probe token on this primary connection and runs
    /// [`Self::probe_transaction_pooler`] before any schema DDL runs (used by
    /// `PostgresHandles::create` so a transaction pooler is refused before
    /// anything is written, #813).
    pub(crate) fn probe_before_create(&self) -> Result<(), BackendError> {
        let nonce = super::attempt::nonce();
        let sql = format!(
            "SELECT pg_backend_pid()::bigint, set_config('layerfs.session_probe','{nonce}',false)"
        );
        let groups = self.simple(&sql, false)?;
        let opened_pid: i64 = groups
            .first()
            .and_then(|rows| rows.first())
            .and_then(|row| row.get(0))
            .and_then(|value| value.parse().ok())
            .ok_or(BackendError::Integrity)?;
        self.probe_transaction_pooler(opened_pid, &nonce)
    }

    /// Verifies that a writable session is not behind a transaction- or
    /// statement-pooling proxy (#813). The open check wrote `nonce` into the
    /// session-scoped setting `layerfs.session_probe` on the primary
    /// connection, which is now open and idle. A second short-lived connection
    /// ([`Connector::one_row`], bounded) reads `pg_backend_pid()` and that
    /// setting: direct PostgreSQL and session-mode poolers always bind two
    /// simultaneously open connections to distinct server backends, so a
    /// probe that lands on the primary's backend (`pid == opened_pid` or the
    /// setting equals `nonce`) is a transaction pooler, refused as
    /// [`BackendError::TransactionPooled`]. Best effort: a pooler that hands
    /// the probe another idle backend (round robin, or a busy primary
    /// backend) passes here; the expected-pid guards on every session lock
    /// and unlock statement then refuse it at the first mount or admission.
    pub(crate) fn probe_transaction_pooler(
        &self,
        opened_pid: i64,
        nonce: &str,
    ) -> Result<(), BackendError> {
        let row = self.connector.one_row(
            "SELECT pg_backend_pid()::bigint, current_setting('layerfs.session_probe', true)",
            &self.lane_work,
        )?;
        let probe_pid: i64 = row.try_get(0).map_err(|_| BackendError::Integrity)?;
        let probe_value: Option<String> = row.try_get(1).map_err(|_| BackendError::Integrity)?;
        if probe_pid == opened_pid || probe_value.as_deref() == Some(nonce) {
            return Err(BackendError::TransactionPooled);
        }
        Ok(())
    }

    /// Whether this session currently holds advisory keys for `op`.
    pub(crate) fn holds_op(&self, op: &[u8; 16]) -> bool {
        self.held_ops
            .lock()
            .ok()
            .is_some_and(|ops| ops.contains_key(op))
    }

    /// Closes this session's admission queue and any lazy mount admission peer.
    pub(crate) fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.upload_pool.close_all();
        self.admission.close();
        if let Some(peer) = self.mount_session_if_open() {
            peer.close();
        }
    }

    /// Returns the dedicated mount admission peer if already opened.
    pub(crate) fn mount_session_if_open(&self) -> Option<Arc<Session>> {
        self.admission_peer
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
    }

    /// Returns (opening lazily on first use) the dedicated writable session for
    /// Workspace mount snapshots, registration and release (#862 Option C).
    /// Never locks `self.admission` or `self.state`, so mounts cannot queue
    /// behind an active publication write on the main writer session.
    ///
    /// The connection is opened and checked with no lock held, so a slow
    /// connect never stalls the writer's calls that look for the peer
    /// (`mount_session_if_open`). Two first callers may both connect; the
    /// one that installs second drops its connection and uses the first.
    pub(crate) fn mount_session(&self) -> Result<Arc<Session>, BackendError> {
        if !self.writable {
            return Err(BackendError::ReadOnly);
        }
        if self.closed.load(Ordering::SeqCst) {
            return Err(BackendError::Closed);
        }
        if let Some(peer) = self.mount_session_if_open() {
            return Ok(peer);
        }
        let opened = self.open_mount_peer()?;
        let mut guard = self
            .admission_peer
            .lock()
            .map_err(|_| BackendError::Unknown)?;
        // Checked under the lock `close` takes after setting it, so a peer
        // is never installed after `close` looked for one.
        if self.closed.load(Ordering::SeqCst) {
            return Err(BackendError::Closed);
        }
        if let Some(peer) = guard.as_ref() {
            return Ok(peer.clone());
        }
        // `enable_reopen` may have run while the connection was opening.
        if self.reopens.load(Ordering::SeqCst) {
            opened.reopens.store(true, Ordering::SeqCst);
        }
        *guard = Some(opened.clone());
        Ok(opened)
    }

    /// One new mount admission peer: its connection and its backend read.
    fn open_mount_peer(&self) -> Result<Arc<Session>, BackendError> {
        let started = Instant::now();
        let client = self.connector.connect_ordinary()?;
        let connect_ns = started.elapsed().as_nanos() as u64;
        let peer = Arc::new(Session {
            admission: Admission::default(),
            state: Mutex::new(State {
                client: super::driver::Driver::Ordinary(client),
                statements: HashMap::new(),
                quarantined: false,
                work: SqlWork {
                    connects: 1,
                    connect_ns,
                    ..SqlWork::default()
                },
                backend: None,
                lost: Vec::new(),
                closed: 0,
            }),
            lane: Mutex::new(None),
            writable: true,
            paired_immutable_reads: true,
            settings: self.settings.clone(),
            server_version: OnceLock::new(),
            policy: OnceLock::new(),
            connector: self.connector.clone(),
            lane_work: LaneWork::default(),
            backend_pid: AtomicI64::new(0),
            incarnation: Arc::clone(&self.incarnation),
            chain_packs: Mutex::default(),
            held_ops: Mutex::default(),
            reopens: AtomicBool::new(self.reopens.load(Ordering::SeqCst)),
            mount_writes: AtomicBool::new(false),
            commit_reads: AtomicBool::new(false),
            sdk_writes: AtomicBool::new(false),
            orphans: Mutex::default(),
            identity: super::reopen::identity(),
            admission_peer: Mutex::new(None),
            pending_pooler_probe: Mutex::new(None),
            closed: AtomicBool::new(false),
            upload_pool: UploadPool::new(false),
            branch_turns: Mutex::new(HashMap::new()),
        });
        let probe = self
            .pending_pooler_probe
            .lock()
            .map_err(|_| BackendError::Unknown)?
            .take();
        {
            let mut state = peer.state.lock().map_err(|_| BackendError::Unknown)?;
            let checked = peer.read_backend_checked(
                &mut state,
                probe.as_ref().map(|(pid, nonce)| (*pid, nonce.as_str())),
            );
            if let Err(err) = checked {
                if let Some(p) = probe {
                    if let Ok(mut slot) = self.pending_pooler_probe.lock() {
                        *slot = Some(p);
                    }
                }
                return Err(err);
            }
        }
        Ok(peer)
    }

    pub(crate) fn diagnostics(&self) -> Result<SqlWork, BackendError> {
        let mut work = {
            let state = self.state.lock().map_err(|_| BackendError::Unknown)?;
            let mut work = state.work;
            work.connects += self.lane_work.connects.load(Ordering::Relaxed);
            work.connect_ns += self.lane_work.connect_ns.load(Ordering::Relaxed);
            work.probe_connects += self.lane_work.probe_connects.load(Ordering::Relaxed);
            work.round_trips += self.lane_work.round_trips.load(Ordering::Relaxed);
            work
        };
        if let Some(peer) = self.mount_session_if_open() {
            work.accumulate(&peer.diagnostics()?);
        }
        Ok(work)
    }
}
