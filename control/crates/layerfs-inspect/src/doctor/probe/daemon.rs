//! The daemon probe (layerfs-project#227 §2.3, from `sandbox/channel.rs`):
//! one bounded, authenticated control session with daemon
//! `<sandbox>/<store>` (its saved keys in the Sandbox folder's
//! `daemon/<store>/control.json`): connect, Noise handshake, Hello, 5 s; no
//! pool, lease or reconnect, and nothing is sent again. The Hello answers
//! its phase and its Store session (D11).
//!
//! - `daemon.ended` (notice): no daemon of its Store is recorded in its
//!   Sandbox's folder (its home records one, its Sandbox's side none: it
//!   ended and was forgotten), or, in the host environment, its recorded
//!   daemon does not answer: its keys are gone or unreadable, nothing
//!   listens on its endpoint, it refuses the saved identities or another
//!   daemon answers (one-root §3.4a: a daemon is alive only while it
//!   answers on its recorded endpoint; it ended itself idle, crashed or
//!   was killed). Neither is a fault: its Workspaces are closed (records
//!   removed, overlays discarded) and a daemon of this build replaces it at
//!   its Store's next mount. A host daemon whose session does not complete
//!   in the doctor's time stays `not_checked`.
//! - `daemon.answer` (error): its keys are missing or malformed, nothing
//!   listens on its endpoint, it refuses the saved identities, or another
//!   daemon answers than the one its Sandbox started. A connect, handshake
//!   or Hello that does not complete is `not_checked` (`timeout` or `lost`):
//!   a full admission queue and a lost transport look the same here.
//! - `daemon.phase`: a warning while its Store is not installed yet or
//!   being installed; an error when its startup failed and is retained.
//! - `daemon.store_session` (error): its Store session is `Quarantined`,
//!   `Uncertain` or `Stale`. `Unknown` (an older daemon), `NotOpen` and
//!   `Open` are not findings by themselves.
//! - `daemon.login` (warning, [`login`]): it is fine by itself, but it was
//!   started before `store connect` last changed its PostgreSQL Store's
//!   address or login, so it may still dial the earlier one
//!   (Ephemeral-AI-Lab/layerfs#1277). Told from two records of the home,
//!   the Store's `dial_revision` and the Sandbox's entry of the daemon:
//!   nothing is asked, and neither address nor login is read.
//!
//! `daemon.ended` needs no remedy (the doctor neither starts a daemon nor
//! closes a Workspace). No remedy is proven for any of the others (§2.4):
//! removing the Sandbox is not
//! proven to clear one, and for a failed Store session it leaves a mount
//! holder (Ephemeral-AI-Lab/layerfs#748).
//!
//! The Workspace probe lists through the same session ([`open`]). A daemon
//! of a Sandbox whose calls run in a worker is probed inside that worker,
//! by one `doctor.sandbox` request scoped to it (`remote::node`).
use super::Probe;
use crate::doctor::remedy::{Remedy, Safety, Step};
use crate::doctor::verdict::{Reason, Status, Verdict};
use layerfs_home::names::WorkspaceName;
use layerfs_home::secret::keys;
use layerfs_protocol::daemon::StoreSession;
use layerfs_protocol::daemon::{DaemonPhase, DaemonStatus, HelloRequest, Reply, Request};
use layerfs_protocol::duplex::{initiate_observed, ChannelError};
use layerfs_protocol::sdk::SdkValue;
use layerfs_sandbox::record::SandboxRecord;
use layerfs_sandbox::route::daemon::channel::exchange::Control;
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::path::Path;
use std::sync::mpsc;
use std::time::Instant;

/// `daemon.ended`.
pub const ENDED: &str = "daemon.ended";
/// `daemon.answer`.
pub const ANSWER: &str = "daemon.answer";
/// `daemon.phase`.
pub const PHASE: &str = "daemon.phase";
/// `daemon.store_session`.
pub const SESSION: &str = "daemon.store_session";
/// Proven remedy for a confirmed-dead local daemon whose Workspaces remain.
pub const RECLAIM_WORKSPACES: &str = "daemon.answer.reclaim_workspaces";

/// `daemon.login`.
pub const LOGIN: &str = "daemon.login";

/// Why no remedy is given for a daemon that does not answer or whose
/// startup failed.
const NO_FIX: &str =
    "no proven remedy: removing the Sandbox (`sandbox remove`) is not proven to clear it";
/// Why none is given for a failed Store session.
const NO_FIX_SESSION: &str = "no call reopens a daemon's Store session; removing the Sandbox \
                              leaves its mount holder (Ephemeral-AI-Lab/layerfs#748)";

/// The probe of `daemon:<sandbox>/<store>`: asked of its Sandbox's worker
/// when the Sandbox's calls run in one (`remote::node`), else [`local`].
pub fn probe(probe: &Probe<'_>) -> Verdict {
    match super::remote::node(probe) {
        Some(verdict) => verdict,
        None => local(probe),
    }
}

/// The probe of `daemon:<sandbox>/<store>` from this side's records: here
/// for a Sandbox whose calls run here.
pub fn local(probe: &Probe<'_>) -> Verdict {
    let (verdict, session) = check(probe);
    if let Some(session) = session {
        session.end();
    }
    verdict
}

/// The probe of `daemon:<sandbox>/<store>` inside a worker (`doctor.sandbox`
/// carries no remedies on the wire).
pub(crate) fn in_worker(probe: &Probe<'_>) -> Verdict {
    let (verdict, session) = check_with(probe, false);
    if let Some(session) = session {
        session.end();
    }
    verdict
}

/// The daemon's verdict from this side and, when it answered Hello, its
/// open session (which the caller ends).
pub(crate) fn check(probe: &Probe<'_>) -> (Verdict, Option<Session>) {
    check_with(probe, true)
}

/// [`check`], emitting a proven dead-daemon Workspace remedy only when
/// `emit_remedy` is true (never inside `doctor.sandbox` wire answers).
pub(crate) fn check_with(probe: &Probe<'_>, emit_remedy: bool) -> (Verdict, Option<Session>) {
    let Some((sandbox, store)) = probe.node.id.parts() else {
        return (lost("its name is not <sandbox>/<store>"), None);
    };
    if let Some(verdict) = none_recorded(probe.home, sandbox, store) {
        return (verdict, None);
    }
    match open_with(
        probe.home,
        sandbox,
        store,
        probe.deadline,
        emit_remedy && !is_host(sandbox),
    ) {
        Ok(session) => (judge(store, &session.status), Some(session)),
        // a host daemon that does not answer has ended (one-root §3.4a)
        Err(verdict) if is_host(sandbox) && verdict.check == Some(ANSWER) => {
            let said = verdict
                .message
                .as_deref()
                .unwrap_or("its daemon does not answer");
            let cause = (verdict.evidence.get_text("cause"))
                .unwrap_or("does_not_answer")
                .to_owned();
            (ended(store, said, &cause), None)
        }
        Err(verdict) => (*verdict, None),
    }
}

/// Whether `sandbox` is the built-in host environment's.
fn is_host(sandbox: &str) -> bool {
    layerfs_sandbox::record::built_ins::is_host(sandbox)
}

/// The words of `daemon.ended`'s consequence (one-root §3.4a).
pub const ENDED_WORDS: &str =
    "ended: its Workspaces are closed and it is replaced at the next mount";

/// `daemon.ended` for Store `store`'s daemon, `said` why, its evidence
/// `cause`.
fn ended(store: &str, said: &str, cause: &str) -> Verdict {
    let evidence = SdkValue::map([
        ("store", SdkValue::text(store)),
        ("cause", SdkValue::text(cause)),
    ]);
    Verdict::found(Status::Notice, ENDED, format!("{said}; {ENDED_WORDS}"))
        .evidence(evidence)
        .no_fix("nothing needs fixing: the doctor neither starts a daemon nor closes a Workspace")
}

/// `daemon.ended` when Sandbox `sandbox` (under `home`) records no daemon
/// of Store `store` in its folder, before anything is dialled; `None` when
/// it does, or its record cannot be read (its probe dials it).
fn none_recorded(home: &Path, sandbox: &str, store: &str) -> Option<Verdict> {
    let record = SandboxRecord::read(home, sandbox).ok()??;
    let folder = layerfs_sandbox::record::discovery::daemon_dir(&record.dir(home), store);
    if folder.exists() {
        return None;
    }
    let said = format!("no daemon of Store {store} is recorded in its Sandbox, so none runs there");
    Some(ended(store, &said, "none_recorded"))
}

/// The verdict on a daemon that answered Hello with `status`.
pub fn judge(store: &str, status: &DaemonStatus) -> Verdict {
    let facts = || {
        SdkValue::map([
            ("store", SdkValue::text(store)),
            ("phase", SdkValue::text(phase_word(status.phase))),
            (
                "session",
                SdkValue::text(session_word(status.store_session)),
            ),
        ])
    };
    match status.phase {
        DaemonPhase::ControlReady | DaemonPhase::Recovery => {}
        DaemonPhase::Retained => {
            return Verdict::found(
                Status::Error,
                PHASE,
                "its daemon's startup failed and is kept as it ended",
            )
            .evidence(facts())
            .no_fix(NO_FIX)
        }
        DaemonPhase::InstallPending | DaemonPhase::Installing => {
            let step = match status.phase {
                DaemonPhase::Installing => "its Store is being installed",
                _ => "its Store is not installed yet",
            };
            return Verdict::found(
                Status::Warning,
                PHASE,
                format!("its daemon is still starting ({step})"),
            )
            .evidence(facts())
            .no_fix("it finishes starting by itself; the doctor neither starts nor waits for it");
        }
    }
    let why = match status.store_session {
        StoreSession::Quarantined => {
            "its Store session is quarantined after an outcome it could not settle"
        }
        StoreSession::Uncertain => "a Store write's outcome is unknown and its custody is retained",
        StoreSession::Stale => "its Store's history no longer matches its session (StaleStore)",
        StoreSession::Unknown | StoreSession::NotOpen | StoreSession::Open => return Verdict::ok(),
    };
    Verdict::found(Status::Error, SESSION, why)
        .evidence(facts())
        .no_fix(NO_FIX_SESSION)
}

/// `verdict` of `daemon:<sandbox>/<store>`, or `daemon.login` when it is `ok`
/// and the home's records say that the daemon was started before `store
/// connect` last changed its Store's address or login. A Store never changed
/// so, and one this side does not record (a worker's root), says nothing.
pub fn login(home: &Path, id: &crate::node::kind::Id, verdict: Verdict) -> Verdict {
    if verdict.status != Status::Ok {
        return verdict;
    }
    match started_before(home, id) {
        Some(found) => found,
        None => verdict,
    }
}

fn started_before(home: &Path, id: &crate::node::kind::Id) -> Option<Verdict> {
    let (sandbox, store) = id.parts()?;
    let record = layerfs_store::admin::record::store::StoreRecord::read(home, store).ok()??;
    let now = record.dial_revision()?;
    let entry = SandboxRecord::read(home, sandbox).ok()??.daemon_of(store)?;
    if entry.dials() == Some(now) {
        return None;
    }
    let message = format!(
        "its daemon was started before `store connect` last changed the address or login of Store {store}, so it may still dial the earlier one: Commits and unmounts of its Workspaces fail once that no longer works, and the Store's next mount there replaces it only once it holds none"
    );
    let verdict = Verdict::found(Status::Warning, LOGIN, message)
        .evidence(SdkValue::map([("store", SdkValue::text(store))]))
        .no_fix("the next mount of the Store in this Sandbox settles it: a daemon that dials the present address and login is kept, any other is replaced once it holds no Workspace; the doctor neither ends a daemon nor closes a Workspace");
    Some(verdict)
}

/// The word of a daemon phase.
pub fn phase_word(phase: DaemonPhase) -> &'static str {
    match phase {
        DaemonPhase::InstallPending => "not_installed",
        DaemonPhase::Installing => "installing",
        DaemonPhase::Retained => "retained",
        DaemonPhase::ControlReady | DaemonPhase::Recovery => "ready",
    }
}

/// The word of a Store session.
pub fn session_word(session: StoreSession) -> &'static str {
    match session {
        StoreSession::Unknown => "unknown",
        StoreSession::NotOpen => "not_open",
        StoreSession::Open => "open",
        StoreSession::Quarantined => "quarantined",
        StoreSession::Uncertain => "uncertain",
        StoreSession::Stale => "stale",
    }
}

/// `not_checked`, reason `lost`, with `message`.
fn lost(message: &str) -> Verdict {
    unchecked(Reason::Lost, message)
}

/// `not_checked` for `reason` on `daemon.answer`, with `message`.
fn unchecked(reason: Reason, message: &str) -> Verdict {
    Verdict {
        message: Some(message.to_owned()),
        ..Verdict::unchecked(reason, Some(ANSWER))
    }
}

/// `daemon.answer` for `message`, with `evidence`.
fn silent(message: &str, evidence: SdkValue) -> Verdict {
    Verdict::found(Status::Error, ANSWER, message)
        .evidence(evidence)
        .no_fix(NO_FIX)
}

/// Evidence naming only the cause word of a finding.
fn cause(word: &str) -> SdkValue {
    SdkValue::map([("cause", SdkValue::text(word))])
}

/// A socket clone shuts the shared socket at an absolute deadline, a
/// trickling handshake or reply included. Drop cancels and joins it.
struct Fence {
    stop: mpsc::Sender<()>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Fence {
    fn new(socket: &TcpStream, deadline: Instant) -> std::io::Result<Self> {
        let socket = socket.try_clone()?;
        let (stop, wait) = mpsc::channel();
        // one the OS refuses is the error: nothing was sent to the daemon
        let thread = std::thread::Builder::new()
            .name("layerfs-doctor-fence".into())
            .spawn(move || {
                if matches!(
                    wait.recv_timeout(deadline.saturating_duration_since(Instant::now())),
                    Err(mpsc::RecvTimeoutError::Timeout)
                ) {
                    let _ = socket.shutdown(Shutdown::Both);
                }
            })?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for Fence {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// One authenticated control session with a daemon that answered Hello,
/// bounded by its deadline (its socket is shut then).
pub(crate) struct Session {
    control: Control,
    deadline: Instant,
    /// What its Hello answered.
    pub status: DaemonStatus,
    _fence: Fence,
}

impl Session {
    /// One call, sent once.
    pub(crate) fn call(&mut self, request: Request) -> Result<Reply, ()> {
        self.control.call(request).map_err(|_| ())
    }

    /// Whether its deadline has passed.
    pub(crate) fn expired(&self) -> bool {
        Instant::now() >= self.deadline
    }

    /// Ends this control conversation (never a Workspace) when it is still
    /// whole and in time; its acknowledgement is not waited for again.
    pub(crate) fn end(mut self) {
        if !self.control.is_failed() && !self.expired() {
            let _ = self.control.call(Request::EndSession);
        }
    }
}

/// The daemon keys of `<sandbox>/<store>`, read: its loopback endpoint,
/// the caller's secret, the daemon's public key and its instance.
struct Keys {
    endpoint: SocketAddr,
    secret: [u8; 32],
    peer: [u8; 32],
    instance: [u8; 32],
}

/// Reads the keys of Sandbox `sandbox`'s daemon of Store `store` under
/// `home`; the daemon's verdict when they cannot be used.
fn keys_of(home: &Path, sandbox: &str, store: &str) -> Result<Keys, Box<Verdict>> {
    let record = match SandboxRecord::read(home, sandbox) {
        Ok(Some(record)) => record,
        Ok(None) => return Err(Box::new(lost("its Sandbox has no record"))),
        Err(_) => return Err(Box::new(lost("its Sandbox's record cannot be read"))),
    };
    let folder = layerfs_sandbox::record::discovery::daemon_dir(&record.dir(home), store);
    let Ok(Some(saved)) = keys::daemon_keys(&folder) else {
        return Err(Box::new(silent(
            "its saved keys are missing or cannot be read",
            cause("missing_or_unreadable"),
        )));
    };
    let saved_endpoint = (saved.get_text("endpoint")).and_then(|s| s.parse::<SocketAddr>().ok());
    // behind a forward, its own entry's forward (records layout 4), else the
    // record's
    let forward = (record.daemon_of(store))
        .and_then(|entry| entry.forward().and_then(|f| f.address()))
        .or_else(|| (record.daemon()?.forward()?).address());
    let forwarded = record.daemon().and_then(|d| d.forward()).is_some();
    if forwarded && forward != saved_endpoint {
        return Err(Box::new(silent(
            "its saved endpoint is not its forward's",
            SdkValue::map([
                ("cause", SdkValue::text("endpoint_not_forwards")),
                (
                    "forward_address",
                    SdkValue::opt_text(forward.map(|a| a.to_string())),
                ),
                (
                    "saved_address",
                    SdkValue::opt_text(saved_endpoint.map(|a| a.to_string())),
                ),
            ]),
        )));
    }
    let endpoint = saved_endpoint.filter(|a| a.ip().is_loopback() && a.port() != 0);
    match (
        endpoint,
        keys::key::<32>(&saved, "secret"),
        keys::key::<32>(&saved, "peer"),
        keys::key::<32>(&saved, "instance"),
    ) {
        (Some(endpoint), Ok(secret), Ok(peer), Ok(instance)) => Ok(Keys {
            endpoint,
            secret,
            peer,
            instance,
        }),
        _ => {
            let readable = |key: &str| SdkValue::Bool(keys::key::<32>(&saved, key).is_ok());
            Err(Box::new(silent(
                "its saved endpoint or identities are malformed",
                SdkValue::map([
                    ("endpoint_ok", SdkValue::Bool(endpoint.is_some())),
                    ("secret_ok", readable("secret")),
                    ("peer_ok", readable("peer")),
                    ("instance_ok", readable("instance")),
                ]),
            )))
        }
    }
}

/// Opens one session with Sandbox `sandbox`'s daemon of Store `store`
/// under `home` that answers Hello by `deadline`; the daemon's verdict
/// when it does not.
pub(crate) fn open(
    home: &Path,
    sandbox: &str,
    store: &str,
    deadline: Instant,
) -> Result<Session, Box<Verdict>> {
    open_with(home, sandbox, store, deadline, true)
}

fn open_with(
    home: &Path,
    sandbox: &str,
    store: &str,
    deadline: Instant,
    emit_remedy: bool,
) -> Result<Session, Box<Verdict>> {
    let keys = keys_of(home, sandbox, store)?;
    let late = |what: &str| match Instant::now() >= deadline {
        true => unchecked(Reason::Timeout, &format!("its time ran out {what}")),
        false => lost(&format!("{what} did not complete")),
    };
    let duration = deadline.saturating_duration_since(Instant::now());
    if duration.is_zero() {
        return Err(Box::new(unchecked(
            Reason::Timeout,
            "its time ran out before its daemon was dialled",
        )));
    }
    let socket = match TcpStream::connect_timeout(&keys.endpoint, duration) {
        Ok(socket) => socket,
        // nothing listens there: an answer, not a lost one
        Err(error) if error.kind() == std::io::ErrorKind::ConnectionRefused => {
            return Err(Box::new(refused_answer(home, sandbox, store, emit_remedy)));
        }
        Err(_) => return Err(Box::new(late("while its daemon was dialled"))),
    };
    let Ok(fence) = Fence::new(&socket, deadline) else {
        return Err(Box::new(lost(
            "the doctor's own socket deadline could not be set",
        )));
    };
    let connection = match initiate_observed(socket, &keys.secret, keys.peer).result {
        Ok(connection) => connection,
        Err(ChannelError::Noise(_)) => {
            return Err(Box::new(silent(
                "its daemon refused the saved identities",
                cause("identities_refused"),
            )))
        }
        Err(_) => return Err(Box::new(late("the handshake with its daemon"))),
    };
    let mut control = Control::new(connection);
    // identity is observed so a restarted daemon is told apart; no startup
    // wait or lifecycle action is asked for
    let status = match control.call(Request::Hello(HelloRequest {
        expected_instance: None,
        wait_for_store: false,
    })) {
        Ok(Reply::Hello(status)) => status,
        Ok(Reply::Refused(_)) => return Err(Box::new(lost("its daemon refused to answer Hello"))),
        _ => return Err(Box::new(late("its daemon's Hello"))),
    };
    let session = Session {
        control,
        deadline,
        status,
        _fence: fence,
    };
    if session.status.instance != keys.instance {
        session.end();
        return Err(Box::new(silent(
            "another daemon answers than the one its Sandbox started",
            cause("instance_mismatch"),
        )));
    }
    Ok(session)
}

/// Verdict on `ConnectionRefused`: when `emit_remedy` is enabled and the local
/// daemon's recorded process is confirmed dead, attaches the proven forced
/// unmount remedy for its recorded Workspaces.
fn refused_answer(home: &Path, sandbox: &str, store: &str, emit_remedy: bool) -> Verdict {
    let fallback = || {
        silent(
            "its daemon does not answer: nothing listens on its saved endpoint",
            cause("connection_refused"),
        )
    };
    if !emit_remedy {
        return fallback();
    }
    let dir = super::workspace::folder(home, sandbox);
    if !layerfs_sandbox::lifecycle::dead_daemon::daemon_dead(&dir, store) {
        return fallback();
    }
    let workspaces: Vec<String> = super::workspace::recorded(&dir)
        .ok()
        .into_iter()
        .flatten()
        .filter(|one| one.store.as_deref() == Some(store))
        .map(|one| one.name)
        .collect();
    let handles: Vec<String> = workspaces
        .iter()
        .map(|name| format!("{sandbox}:{name}"))
        .collect();
    let evidence = SdkValue::map([
        ("cause", SdkValue::text("daemon_stopped")),
        (
            "workspaces",
            SdkValue::List(handles.iter().map(SdkValue::text).collect()),
        ),
    ]);
    if workspaces.is_empty() {
        return Verdict::found(
            Status::Error,
            ANSWER,
            "its daemon process has stopped (no Workspaces are recorded for it)",
        )
        .evidence(evidence)
        .no_fix(
            "no Workspaces are recorded for this stopped daemon; the next mount of its Store \
             reclaims its folder",
        );
    }
    if !workspaces
        .iter()
        .all(|name| WorkspaceName::parse(name).is_ok())
    {
        return Verdict::found(
            Status::Error,
            ANSWER,
            "its daemon process has stopped, and any uncommitted changes in its Workspace(s) \
             were lost",
        )
        .evidence(evidence)
        .no_fix(NO_FIX);
    }
    let listed = handles.join(", ");
    // Closing one Workspace of a gone daemon reclaims the daemon and all its
    // Workspaces together (one-root §3.4a), so one step suffices.
    let steps = vec![Step {
        call: "workspace.unmount",
        args: SdkValue::map([
            ("workspace", SdkValue::text(&handles[0])),
            ("discard", SdkValue::Bool(true)),
            ("force", SdkValue::Bool(true)),
        ]),
        safety: Safety::Destructive,
    }];
    let impact = format!(
        "any uncommitted changes in {listed} were lost when the daemon stopped; unmounting \
         detaches leftover mounts, cleans up their records and dead daemon folder, and ends \
         their Store mount holders"
    );
    let remedy = Remedy::proven(RECLAIM_WORKSPACES, steps, impact);
    Verdict::found(
        Status::Error,
        ANSWER,
        format!(
            "its daemon process has stopped, and any uncommitted changes in {listed} were lost"
        ),
    )
    .evidence(evidence)
    .remedy(remedy, NO_FIX)
}
