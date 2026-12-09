//! The daemon probe (layerfs-project#227 §2.3, from `sandbox/channel.rs`):
//! one bounded, authenticated control session with daemon
//! `<sandbox>/<store>` (its saved keys in the Sandbox folder's
//! `daemon/<store>/control.json`): connect, Noise handshake, Hello, 5 s; no
//! pool, lease or reconnect, and nothing is sent again. The Hello answers
//! its phase and its Store session (D11).
//!
//! - `daemon.ended` (notice, warning), before anything is dialled: no
//!   daemon of its Store is recorded in its Sandbox's folder (its home
//!   records one, its Sandbox's side none: it ended and was forgotten),
//!   it ended itself after idling (its recorded process is gone and its
//!   log holds the idle marker, `built_ins::ended`), or, in the host
//!   environment, it was lost (`built_ins::lost`: its process is proven
//!   gone without that marker). None of these is a fault: the next mount
//!   of its Store starts a daemon (reclaiming a lost one first). A notice
//!   while no Workspace record of its Store is left, a warning naming
//!   them while some are: each holds the Store until its `workspace
//!   unmount` forgets it.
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
//!
//! `daemon.ended` needs no remedy (the doctor neither starts a daemon nor
//! forgets a Workspace). No remedy is proven for any of the others (§2.4):
//! removing the Sandbox is not
//! proven to clear one, and for a failed Store session it leaves a mount
//! holder (Ephemeral-AI-Lab/layerfs#748).
//!
//! The Workspace probe lists through the same session ([`open`]). A daemon
//! of a Sandbox whose calls run in a worker is probed inside that worker,
//! by one `doctor.sandbox` request scoped to it (`remote::node`).
use super::Probe;
use crate::doctor::verdict::{Reason, Status, Verdict};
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
/// for a Sandbox whose calls run here, inside the worker otherwise.
pub fn local(probe: &Probe<'_>) -> Verdict {
    let (verdict, session) = check(probe);
    if let Some(session) = session {
        session.end();
    }
    verdict
}

/// The daemon's verdict from this side and, when it answered Hello, its
/// open session (which the caller ends).
pub(crate) fn check(probe: &Probe<'_>) -> (Verdict, Option<Session>) {
    let Some((sandbox, store)) = probe.node.id.parts() else {
        return (lost("its name is not <sandbox>/<store>"), None);
    };
    if let Some(verdict) = ended(probe.home, sandbox, store) {
        return (verdict, None);
    }
    match open(probe.home, sandbox, store, probe.deadline) {
        Ok(session) => (judge(store, &session.status), Some(session)),
        Err(verdict) => (*verdict, None),
    }
}

/// `daemon.ended` for Sandbox `sandbox`'s daemon of Store `store` under
/// `home` (the module's doc), or `None` when nothing proves it gone (its
/// probe dials it).
fn ended(home: &Path, sandbox: &str, store: &str) -> Option<Verdict> {
    use layerfs_sandbox::record::{built_ins, discovery};
    let record = SandboxRecord::read(home, sandbox).ok()??;
    let folder = record.dir(home);
    let (cause, said) = if !discovery::daemon_dir(&folder, store).exists() {
        (
            "none_recorded",
            format!("no daemon of Store {store} is recorded in its Sandbox, so none runs there"),
        )
    } else if built_ins::ended(&folder, store) {
        (
            "ended_idle",
            "its daemon ended itself after idling".to_owned(),
        )
    } else if built_ins::is_host(sandbox) && built_ins::lost(&folder, store) {
        (
            "lost",
            "its daemon's process is gone and it did not end itself (it was lost)".to_owned(),
        )
    } else {
        return None;
    };
    let names: Vec<String> = (discovery::workspaces(&folder).ok()?.into_iter())
        .filter(|(_, workspace)| workspace.store() == Some(store))
        .map(|(_, workspace)| {
            let handle = workspace.name().or(workspace.id()).unwrap_or_default();
            format!("{sandbox}:{handle}")
        })
        .collect();
    let next = match cause {
        "lost" => format!("the next mount of Store {store} reclaims it and starts one"),
        _ => format!("the next mount of Store {store} starts one"),
    };
    let evidence = SdkValue::map([
        ("store", SdkValue::text(store)),
        ("cause", SdkValue::text(cause)),
        ("workspaces_recorded", SdkValue::Int(names.len() as i64)),
    ]);
    let no_fix = "nothing needs fixing: the doctor neither starts a daemon nor forgets a Workspace";
    if names.is_empty() {
        return Some(
            Verdict::found(Status::Notice, ENDED, format!("{said}; {next}"))
                .evidence(evidence)
                .no_fix(no_fix),
        );
    }
    let message = format!(
        "{said}; the record(s) of {} still hold Store {store} until `layerfs workspace unmount` \
         forgets them (`--discard` when their overlays keep changes), and {next}",
        names.join(", ")
    );
    Some(
        Verdict::found(Status::Warning, ENDED, message)
            .evidence(evidence)
            .no_fix(no_fix),
    )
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
        DaemonPhase::ControlReady => {}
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

/// The word of a daemon phase.
pub fn phase_word(phase: DaemonPhase) -> &'static str {
    match phase {
        DaemonPhase::InstallPending => "not_installed",
        DaemonPhase::Installing => "installing",
        DaemonPhase::Retained => "retained",
        DaemonPhase::ControlReady => "ready",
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
            return Err(Box::new(silent(
                "its daemon does not answer: nothing listens on its saved endpoint",
                cause("connection_refused"),
            )))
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
