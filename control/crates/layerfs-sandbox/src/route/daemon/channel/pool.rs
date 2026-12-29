//! A Sandbox's control connections (#352 F-017).
//!
//! The daemon serves each authenticated connection on its own worker, so
//! concurrent callers need separate connections: one shared connection made
//! every call wait for the one before it, a 1 ms read behind a whole Commit. A
//! Sandbox keeps up to [`CONNECTIONS`] connections and opens one only when
//! every open one is busy. Each exchange runs whole on one connection, sent
//! once. A connection whose exchange failed, or whose channel an application
//! fence (`daemon::fence`) shut down, is quarantined by its `Control` and is
//! closed rather than reused; the failed call is never sent again.
//! When the daemon admits no more connections, the Sandbox keeps the ones it
//! has and callers take turns on them, each waiting at most [`LEND_WAIT`]
//! before it is refused `Busy`. That lower limit holds for [`RECOVER`]; then
//! the limit is [`CONNECTIONS`] again, so a long-lived process is not held
//! to a spike's limit, and a refused open lowers it once more. Opening a
//! connection is not an attempt of any operation: nothing is sent before
//! the connection is ready. The daemon's reserved slot, which it gives a
//! connection when every ordinary one is taken and closes after one request,
//! is no connection of a pool: its Hello says so ([`DaemonPhase::Recovery`]),
//! it is given back at once and the open counts as refused.
use crate::internal::Control;
use crate::route::daemon::channel::fence::Fence;
use layerfs_home::reply::outcome::{failed, refused};
use layerfs_protocol::daemon::{DaemonPhase, DaemonStatus, HelloRequest, Reply, Request};
use layerfs_protocol::duplex::{
    admission::{AdmissionNotice, AdmissionReason},
    initiate_observed, ChannelError,
};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::net::SocketAddr;
use std::ops::{Deref, DerefMut};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

/// Most control connections one process keeps to one Sandbox. A Sandbox this
/// binding creates admits [`crate::lifecycle::serve::DAEMON_CONNECTIONS`]; the rest
/// stay for other processes.
pub const CONNECTIONS: usize = 6;

/// How to open another connection to the same daemon instance.
#[derive(Clone)]
pub struct Dial {
    pub endpoint: SocketAddr,
    pub secret: [u8; 32],
    pub peer: [u8; 32],
    pub instance: [u8; 32],
}

/// How long a look at whether a recorded daemon answers waits, in all:
/// connecting, the handshake and its Hello, once (one-root §3.4a).
pub const ANSWER_WAIT: Duration = Duration::from_secs(5);

/// What a daemon's recorded endpoint answered one Hello (one-root §3.4a):
/// a daemon is gone only on a definitive answer, never for want of one.
#[derive(Debug)]
pub enum Heard {
    /// It answered as the recorded daemon: its Hello (any phase), an
    /// admission notice before the handshake, or a refusal of Hello other
    /// than for its incarnation (`None`: it is full, still starting or
    /// refusing for now, and alive).
    Answered(Option<Box<DaemonStatus>>),
    /// It completed the handshake with the recorded keys and answered in a
    /// form this build cannot read: alive, a daemon of another build.
    Unreadable,
    /// A definitive answer that the recorded daemon is not there: nothing
    /// listens on its endpoint (the connection was refused, or its address
    /// is gone), or another daemon answers there: it fails the handshake
    /// with the recorded keys, or refuses or answers Hello as another
    /// incarnation than recorded. Gone, with what was observed.
    Gone(String),
    /// No definitive answer: connecting, the handshake or the Hello did not
    /// complete inside the wait, or the connection closed before a Hello
    /// answered. A slow or saturated daemon looks like this, so it is busy,
    /// never gone; with what was observed.
    Busy(String),
}

/// What a failed connect to a recorded endpoint (a TCP address) says: a
/// refused connection is nothing listening ([`Heard::Gone`]). Anything
/// else is no definitive answer ([`Heard::Busy`]): a timeout, an
/// unreachable host or network, and `AddrNotAvailable`, which is this
/// side's own port exhaustion; a Gone answer closes the daemon's
/// Workspaces and deletes their overlays, so it is never guessed. Public
/// for its test (`tests/daemon/connect_heard.rs`).
pub fn connect_heard(error: &std::io::Error) -> Heard {
    match error.kind() {
        std::io::ErrorKind::ConnectionRefused => {
            Heard::Gone(format!("nothing listens on its endpoint ({error})"))
        }
        _ => Heard::Busy(format!("connecting did not complete ({error})")),
    }
}

/// What a failed handshake with the recorded keys says: one the peer
/// answered with bytes that do not authenticate as the recorded daemon is
/// another daemon or process there ([`Heard::Gone`]), and so is a refused
/// connection; a timeout or a connection closed before it completed is no
/// answer ([`Heard::Busy`]).
fn handshake_heard(error: &ChannelError) -> Heard {
    match error {
        ChannelError::Noise(_) | ChannelError::Invalid(_) => Heard::Gone(format!(
            "what answers on its endpoint is not the recorded daemon: the handshake with its recorded keys failed ({error})"
        )),
        ChannelError::Io(io) if io.kind() == std::io::ErrorKind::ConnectionRefused => {
            Heard::Gone(format!("nothing listens on its endpoint ({io})"))
        }
        _ => Heard::Busy(format!("the handshake did not complete ({error})")),
    }
}

/// How long a process waits for the daemon to admit its first connection
/// while other processes hold every admitted one (the same bound as the
/// project's discovery lock).
pub const ADMISSION_WAIT: Duration = Duration::from_secs(60);

/// How long a call waits for one of this process's connections to come free
/// once every one is lent (#508). Control replies have no deadline, so behind
/// calls that never end an unbounded wait would last forever while holding
/// the caller's discovery turn. The wait is readiness: nothing is attempted
/// before it ends, and its `Busy` refusal is not retried.
pub const LEND_WAIT: Duration = ADMISSION_WAIT;

/// How long a limit lowered by a refused open holds before the limit is
/// [`CONNECTIONS`] again: at most one more open is tried in each such
/// period while the daemon stays full.
pub const RECOVER: Duration = Duration::from_secs(2);

/// Whether a Hello exchange got no readable answer from this build's
/// protocol.
fn hello_unreadable(cause: &crate::route::daemon::channel::internal::ControlCause) -> bool {
    use crate::route::daemon::channel::internal::ControlCause;
    match cause {
        ControlCause::Protocol(_) => true,
        ControlCause::Channel(ChannelError::Io(io)) => {
            io.kind() == std::io::ErrorKind::UnexpectedEof
        }
        _ => false,
    }
}

/// A Hello with no readable answer names another build's control protocol.
fn hello_failed(
    failure: Box<crate::route::daemon::channel::exchange::ControlFailure>,
) -> SdkRefusal {
    if hello_unreadable(&failure.cause) {
        crate::route::daemon::refusal::unreadable_hello()
    } else {
        failed(failure)
    }
}

/// The exact refusal for a failed open that never reached the Hello reply,
/// typed from the channel error rather than from refusal message text (#547
/// slice 6). Nothing was attempted, so every one is safe to retry; they name
/// different observable causes.
fn opening_refusal(error: ChannelError) -> SdkRefusal {
    match error {
        // The daemon closed the connection before the handshake completed and
        // sent no notice: the reason it did not admit this call is unknown, so
        // the refusal says what was observed, never a guess at "no vacant
        // slot" (#547 slice 6).
        ChannelError::Io(io) if io.kind() == std::io::ErrorKind::UnexpectedEof => SdkRefusal {
            code: "Unknown".to_owned(),
            message: "the Sandbox's daemon closed the connection before it was admitted; the reason is unknown and the call was not admitted. Retrying is safe"
                .to_owned(),
            detail: SdkValue::map([
                ("observed", SdkValue::text("UnexpectedEof")),
                ("retryable", SdkValue::Bool(true)),
                ("retry_after", SdkValue::Int(500)),
            ]),
        },
        // Dialing the daemon directly, its handshake write can meet the closed
        // socket first: the connection itself failed, not admission.
        ChannelError::Io(io)
            if matches!(
                io.kind(),
                std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::BrokenPipe
            ) =>
        {
            let kind = io.kind().to_string();
            SdkRefusal {
                code: "Unavailable".to_owned(),
                message: format!(
                    "the connection to the Sandbox's daemon failed before it was admitted ({kind}); nothing was attempted. Retrying is safe"
                ),
                detail: SdkValue::map([
                    ("observed", SdkValue::text(kind)),
                    ("retryable", SdkValue::Bool(true)),
                    ("retry_after", SdkValue::Int(500)),
                ]),
            }
        }
        other => failed(other),
    }
}

/// The exact refusal for a decoded advisory capacity notice: it names the
/// resource, the vacant slots and how long to wait (#540, #547 slice 6).
fn notice_refusal(notice: AdmissionNotice) -> SdkRefusal {
    match notice.reason {
        AdmissionReason::NoPoolSlot => SdkRefusal {
            code: "Capacity".to_owned(),
            message: format!(
                "the Sandbox's daemon has no vacant control slot: {} pool slot(s) and {} reserved slot(s) are vacant, with {} retained failure record(s). The call was not admitted; retrying is safe",
                notice.pool_vacant, notice.reserved_vacant, notice.retained
            ),
            detail: SdkValue::map([
                ("resource", SdkValue::text("daemon_control_slot")),
                ("retained", SdkValue::Int(i64::from(notice.retained))),
                ("pool_vacant", SdkValue::Int(i64::from(notice.pool_vacant))),
                (
                    "reserved_vacant",
                    SdkValue::Int(i64::from(notice.reserved_vacant)),
                ),
                ("retryable", SdkValue::Bool(true)),
                // An idle pool slot becomes reclaimable after the daemon's
                // `idle_ttl`, so retry after that, not sooner.
                (
                    "retry_after",
                    SdkValue::Int(i64::from(crate::lifecycle::serve::IDLE_TTL_MS)),
                ),
                ("admission", SdkValue::text(notice.reason.as_str())),
            ]),
        },
        AdmissionReason::Starting => SdkRefusal {
            code: "Unavailable".to_owned(),
            message: "the Sandbox's daemon is still starting and admits no control connection yet. The call was not admitted; retrying is safe"
                .to_owned(),
            detail: SdkValue::map([
                ("resource", SdkValue::Null),
                ("retained", SdkValue::Null),
                ("retryable", SdkValue::Bool(true)),
                ("retry_after", SdkValue::Int(500)),
                ("admission", SdkValue::text("starting")),
            ]),
        },
        // A newer daemon's reason this client does not know: report what was
        // observed, never guess (#547 slice 6 version skew).
        other => SdkRefusal {
            code: "Unknown".to_owned(),
            message: format!(
                "the Sandbox's daemon refused admission with a reason this client does not know ({}); the call was not admitted. Retrying is safe",
                other.as_str()
            ),
            detail: SdkValue::map([
                ("observed", SdkValue::text(other.as_str())),
                ("retryable", SdkValue::Bool(true)),
                ("retry_after", SdkValue::Int(500)),
            ]),
        },
    }
}

/// The refusal of an open the daemon answered on its reserved slot: every
/// ordinary one is taken. Only Hello was sent, so nothing was attempted. An
/// admission notice's refusal names the resource and its counts, which
/// `sandbox.get` reads as a daemon that does not answer; this one answered,
/// so neither is named.
fn reserved_refusal() -> SdkRefusal {
    SdkRefusal {
        code: "Capacity".to_owned(),
        message: "the Sandbox's daemon has no vacant control slot: other calls hold every ordinary one. The call was not admitted; retrying is safe"
            .to_owned(),
        detail: SdkValue::map([
            ("retryable", SdkValue::Bool(true)),
            (
                "retry_after",
                SdkValue::Int(i64::from(crate::lifecycle::serve::IDLE_TTL_MS)),
            ),
            (
                "admission",
                SdkValue::text(AdmissionReason::NoPoolSlot.as_str()),
            ),
        ]),
    }
}

/// Whether this refusal says nothing was attempted and a later open may
/// succeed. Only these exact refusals are retried.
fn retryable(refusal: &SdkRefusal) -> bool {
    matches!(
        refusal.code.as_str(),
        "Capacity" | "Unavailable" | "Unknown"
    ) && refusal.detail.get_bool("retryable")
}

impl Dial {
    /// The first connection a process opens to a Sandbox. While the daemon
    /// refuses admission, waits for one to be released, up to `wait`,
    /// instead of failing the caller's operation with a bare
    /// `UnexpectedEof`: [`ADMISSION_WAIT`] for an operation, a read's short
    /// bound ([`crate::status::capacity::WAIT`]) for a read, so a daemon that
    /// refuses every connection answers a reader in that time. Its final
    /// refusal names what the client actually observed: no vacant control
    /// slot, or a failed connection (#540).
    pub fn open_waiting(&self, wait: Duration) -> Result<Control, SdkRefusal> {
        self.open_admitted(wait)
    }

    /// [`Dial::open_within`], with the fence that ends this connection at
    /// the same deadline: connecting, the handshake and its Hello must finish
    /// inside that time, and a daemon that trickles any of them is shut down
    /// at `deadline` rather than kept waiting. The connection keeps those I/O
    /// waits for the one bounded call made on it. Nothing is retried and no
    /// admission wait applies: a daemon that refuses or does not answer is
    /// reported as it came. The daemon's reserved slot will do for that one
    /// call when it is of the recovery set, as the capacity read is.
    pub fn open_within(&self, within: Duration) -> Result<(Control, Fence), SdkRefusal> {
        let deadline = Instant::now() + within;
        let remaining = || {
            deadline
                .saturating_duration_since(Instant::now())
                .max(Duration::from_millis(1))
        };
        let stream =
            std::net::TcpStream::connect_timeout(&self.endpoint, remaining()).map_err(failed)?;
        stream.set_read_timeout(Some(remaining())).map_err(failed)?;
        stream
            .set_write_timeout(Some(remaining()))
            .map_err(failed)?;
        // armed before the handshake: a trickling far side cannot outlive the
        // deadline this open promised, and neither can the one call made on it.
        // A fence the OS refuses ends the open with nothing sent.
        let fence = Fence::on(stream.try_clone().map_err(failed)?, deadline).map_err(|error| {
            refused(
                "Unavailable",
                format!(
                    "the Sandbox's daemon connection could not be fenced ({error}); nothing was sent"
                ),
            )
        })?;
        let connection = match initiate_observed(stream, &self.secret, self.peer).result {
            Ok(connection) => connection,
            Err(ChannelError::Admission(notice)) => return Err(notice_refusal(notice)),
            Err(error) => return Err(opening_refusal(error)),
        };
        // the waits stay: the caller makes exactly one call and drops it
        let mut control = Control::new(connection);
        let hello = control
            .call(Request::Hello(HelloRequest {
                expected_instance: Some(self.instance),
                wait_for_store: false,
            }))
            .map_err(hello_failed)?;
        match hello {
            Reply::Hello(status)
                if status.instance == self.instance
                    && matches!(
                        status.phase,
                        DaemonPhase::ControlReady | DaemonPhase::Recovery
                    ) =>
            {
                Ok((control, fence))
            }
            _ => Err(refused("StaleSandbox", "saved daemon is not ControlReady")),
        }
    }

    /// One recovery operation, outside the pool. End an ordinary session
    /// under the same fence. A reserved peer already closes after the reply.
    pub fn recovery<T>(
        &self,
        within: Duration,
        call: impl FnOnce(&mut Control) -> T,
    ) -> Result<T, SdkRefusal> {
        let (mut control, _fence) = self.open_within(within)?;
        let result = call(&mut control);
        end_session(control);
        Ok(result)
    }

    /// One look at whether the daemon answers on its endpoint (one-root
    /// §3.4a): connecting, the handshake and one Hello naming its recorded
    /// incarnation, all inside `within`, nothing retried and no process
    /// looked at. The connection's session is ended after it (a dropped
    /// one is retained by the daemon as a connection failure,
    /// layerfs-project#181).
    pub fn hello_once(&self, within: Duration) -> Heard {
        let (heard, kept) = self.hello_kept(within);
        if let Some(control) = kept {
            end_session(control);
        }
        heard
    }

    /// [`Dial::hello_once`], with the connection kept when the daemon
    /// answered Hello ready (`ControlReady`): its I/O waits cleared, it is a
    /// pool's first connection, so a reopen takes no second control slot. One
    /// on the reserved slot (`Recovery`) is ended: the daemon answers, and a
    /// connection for the calls that follow is still to be waited for.
    pub fn hello_kept(&self, within: Duration) -> (Heard, Option<Control>) {
        let deadline = Instant::now() + within;
        let remaining = || {
            deadline
                .saturating_duration_since(Instant::now())
                .max(Duration::from_millis(1))
        };
        let stream = match std::net::TcpStream::connect_timeout(&self.endpoint, remaining()) {
            Ok(stream) => stream,
            Err(error) => return (connect_heard(&error), None),
        };
        let timed = stream.set_read_timeout(Some(remaining()));
        let timed = timed.and_then(|()| stream.set_write_timeout(Some(remaining())));
        if let Err(error) = timed {
            return (Heard::Busy(format!("connecting: {error}")), None);
        }
        let fence = stream
            .try_clone()
            .ok()
            .and_then(|clone| Fence::on(clone, deadline).ok());
        let connection = match initiate_observed(stream, &self.secret, self.peer).result {
            Ok(connection) => connection,
            Err(ChannelError::Admission(_)) => return (Heard::Answered(None), None),
            Err(error) => return (handshake_heard(&error), None),
        };
        let mut control = Control::new(connection);
        let hello = control.call(Request::Hello(HelloRequest {
            expected_instance: Some(self.instance),
            wait_for_store: false,
        }));
        let heard = match hello {
            Ok(Reply::Hello(status)) if status.instance != self.instance => {
                Heard::Gone("another incarnation than the recorded one answers Hello".to_owned())
            }
            Ok(Reply::Hello(status)) => {
                let ready = status.phase == DaemonPhase::ControlReady;
                let heard = Heard::Answered(Some(Box::new(status)));
                drop(fence);
                if ready && control.clear_io_waits().is_ok() {
                    return (heard, Some(control));
                }
                // its session ended inside the same waits
                end_session(control);
                return (heard, None);
            }
            // the daemon refuses a Hello naming another incarnation than
            // its own `Invalid`: another daemon took the recorded keys' place
            Ok(Reply::Refused(refusal))
                if refusal.code == layerfs_protocol::daemon::ControlCode::Invalid =>
            {
                Heard::Gone(format!(
                    "it refused the recorded incarnation ({})",
                    refusal.detail
                ))
            }
            // full, still installing, or refusing for now: alive
            Ok(Reply::Refused(_)) => Heard::Answered(None),
            // a reply this build reads, but not to Hello
            Ok(_) => Heard::Unreadable,
            // a Hello answered for another incarnation fails correlation
            Err(failure)
                if matches!(
                    &failure.received,
                    Some(answer) if matches!(&answer.reply,
                        Reply::Hello(status) if status.instance != self.instance)
                ) =>
            {
                Heard::Gone("another incarnation than the recorded one answers Hello".to_owned())
            }
            Err(failure) if hello_unreadable(&failure.cause) => Heard::Unreadable,
            // its time ran out, or the connection closed before an answer
            Err(failure) => Heard::Busy(format!("no answer to Hello ({:?})", failure.cause)),
        };
        end_session(control);
        drop(fence);
        (heard, None)
    }

    /// [`Dial::open_waiting`], waiting at most `wait`.
    fn open_admitted(&self, wait: Duration) -> Result<Control, SdkRefusal> {
        let started = Instant::now();
        let mut pause = Duration::from_millis(20);
        loop {
            match self.open() {
                Err(refusal) => {
                    if retryable(&refusal) && started.elapsed() < wait {
                        std::thread::sleep(pause);
                        pause = (pause * 2).min(Duration::from_millis(500));
                        continue;
                    }
                    // The refusal is already typed and exact (#547 slice 6).
                    return Err(refusal);
                }
                other => return other,
            }
        }
    }

    /// One authenticated connection, checked to reach the same daemon.
    pub fn open(&self) -> Result<Control, SdkRefusal> {
        let stream = std::net::TcpStream::connect_timeout(&self.endpoint, Duration::from_secs(10))
            .map_err(failed)?;
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .map_err(failed)?;
        stream
            .set_write_timeout(Some(Duration::from_secs(10)))
            .map_err(failed)?;
        let connection = match initiate_observed(stream, &self.secret, self.peer).result {
            Ok(connection) => connection,
            Err(ChannelError::Admission(notice)) => return Err(notice_refusal(notice)),
            Err(error) => return Err(opening_refusal(error)),
        };
        connection.clear_io_waits().map_err(failed)?;
        let mut control = Control::new(connection);
        match control
            .call(Request::Hello(HelloRequest {
                expected_instance: Some(self.instance),
                wait_for_store: false,
            }))
            .map_err(hello_failed)?
        {
            Reply::Hello(status) if status.phase == DaemonPhase::ControlReady => Ok(control),
            Reply::Hello(status) if status.phase == DaemonPhase::Recovery => {
                end_session(control);
                Err(reserved_refusal())
            }
            _ => Err(refused("StaleSandbox", "saved daemon is not ControlReady")),
        }
    }
}

struct Pool {
    idle: Vec<Control>,
    /// Connections open, idle or lent.
    open: usize,
    /// Most connections this Sandbox keeps: [`CONNECTIONS`], or fewer once
    /// the daemon admitted no more, until [`RECOVER`] after `lowered`.
    limit: usize,
    /// When a refused open last lowered `limit`.
    lowered: Option<Instant>,
}

impl Pool {
    /// The limit back at [`CONNECTIONS`] once [`RECOVER`] has passed since
    /// it was lowered; how long until then, while it holds.
    fn recover(&mut self) -> Option<Duration> {
        let left = RECOVER.checked_sub(self.lowered?.elapsed());
        if left.is_none() {
            self.limit = CONNECTIONS;
            self.lowered = None;
        }
        left
    }
}

/// A Sandbox's connections.
pub struct Controls {
    pool: Mutex<Pool>,
    freed: Condvar,
    dial: Dial,
}

/// One connection lent for one call's exchanges.
pub struct Lease<'a> {
    controls: &'a Controls,
    control: Option<Control>,
}

/// Ends `control`'s session when it is whole, sent once and not waited
/// for again; its I/O waits (or a caller's fence) bound it.
fn end_session(mut control: Control) {
    if !control.is_failed() {
        let _ = control.call(Request::EndSession);
    }
}

impl Controls {
    /// Whether this Sandbox's daemon answers on its recorded endpoint (one
    /// look, one-root §3.4a), taking no new control slot when it can: an
    /// idle connection of the pool is asked Hello naming the recorded
    /// incarnation first (fenced at `within`) and goes back to the pool
    /// when it answers. One that does not (the daemon may have closed it)
    /// leaves the pool, and only a new connection's answer
    /// ([`Dial::hello_kept`]) decides; that connection, kept, joins the pool
    /// while it has room.
    pub fn answers(&self, within: Duration) -> Heard {
        let deadline = Instant::now() + within;
        let idle = self.held().idle.pop();
        if let Some(mut control) = idle {
            let fence = (control.close_handle().ok())
                .and_then(|handle| Fence::channel(handle, deadline).ok());
            // a fence the OS refused sends nothing on it
            let answered = fence.and_then(|fence| {
                let hello = control.call(Request::Hello(HelloRequest {
                    expected_instance: Some(self.dial.instance),
                    wait_for_store: false,
                }));
                drop(fence);
                match hello {
                    Ok(Reply::Hello(status)) if status.instance == self.dial.instance => {
                        Some(status)
                    }
                    _ => None,
                }
            });
            match answered {
                Some(status) if !control.is_failed() => {
                    self.held().idle.push(control);
                    self.freed.notify_one();
                    return Heard::Answered(Some(Box::new(status)));
                }
                _ => {
                    self.held().open -= 1;
                    self.freed.notify_all();
                    end_session(control);
                }
            }
        }
        let within = deadline
            .saturating_duration_since(Instant::now())
            .max(Duration::from_millis(1));
        let (heard, kept) = self.dial.hello_kept(within);
        if let Some(control) = kept {
            let mut pool = self.held();
            if pool.open < pool.limit {
                pool.open += 1;
                pool.idle.push(control);
                drop(pool);
                self.freed.notify_one();
            } else {
                drop(pool);
                end_session(control);
            }
        }
        heard
    }

    /// How this Sandbox's connections are opened.
    pub fn dial(&self) -> &Dial {
        &self.dial
    }

    /// A recovery-only reopen has no pooled connection. A reserved
    /// connection must never be put into the pool.
    pub fn new(first: impl Into<Option<Control>>, dial: Dial) -> Self {
        let first = first.into();
        Self {
            pool: Mutex::new(Pool {
                open: usize::from(first.is_some()),
                idle: first.into_iter().collect(),
                limit: CONNECTIONS,
                lowered: None,
            }),
            freed: Condvar::new(),
            dial,
        }
    }

    /// A connection for one call.
    pub fn lend(&self) -> Result<Lease<'_>, SdkRefusal> {
        self.lend_within(LEND_WAIT)
    }

    /// [`Controls::lend`], waiting at most `wait` for admission and for an
    /// in-use connection. A caller that must not hold an operation intent
    /// while a daemon refuses connections (an explicit close) uses a short
    /// wait and reports the exact refusal (#540).
    pub fn lend_within(&self, wait: Duration) -> Result<Lease<'_>, SdkRefusal> {
        self.lend_admitted(wait, wait)
    }

    /// A connection for one read: it takes turns on this process's busy
    /// connections for the ordinary [`LEND_WAIT`], but a pool with no open
    /// connection (the daemon refused or ended every one) waits at most
    /// `admit` for the daemon to admit a new one, so a daemon that refuses
    /// every connection is reported to a reader in that time.
    pub fn lend_read(&self, admit: Duration) -> Result<Lease<'_>, SdkRefusal> {
        self.lend_admitted(LEND_WAIT, admit.min(LEND_WAIT))
    }

    /// [`Controls::lend_within`], waiting at most `admit` for the daemon to
    /// admit a pool's only connection.
    fn lend_admitted(&self, wait: Duration, admit: Duration) -> Result<Lease<'_>, SdkRefusal> {
        let started = Instant::now();
        // the pool is counts, a time and a list, each changed in one step, so
        // it is whole after a holder's panic: its guard is taken back
        // (layerfs-project#177), as `Lease`'s drop takes it
        let mut pool = self.held();
        loop {
            if let Some(control) = pool.idle.pop() {
                return Ok(self.lease(control));
            }
            let lowered = pool.recover();
            if pool.open < pool.limit {
                pool.open += 1;
                // the only connection: like a process's first, wait to be admitted
                let only = pool.open == 1;
                drop(pool);
                let opened = if only {
                    self.dial.open_admitted(admit)
                } else {
                    self.dial.open()
                };
                pool = self.held();
                match opened {
                    Ok(control) => return Ok(self.lease(control)),
                    Err(refusal) => {
                        pool.open -= 1;
                        if pool.open == 0 {
                            return Err(refusal);
                        }
                        // The daemon admits no more: take turns on the open
                        // ones until the limit recovers.
                        pool.limit = pool.open;
                        pool.lowered = Some(Instant::now());
                        continue;
                    }
                }
            }
            let remaining = wait.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return Err(refused(
                    "Busy",
                    format!(
                        "all {} of this process's connections to the Sandbox stayed in use for {}s; nothing was attempted",
                        pool.open,
                        wait.as_secs()
                    ),
                ));
            }
            // a lowered limit that recovers first ends the wait then
            let remaining = lowered.map_or(remaining, |left| remaining.min(left));
            pool = self
                .freed
                .wait_timeout(pool, remaining)
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .0;
        }
    }

    /// Ends the session of every connection that is idle now, for a process
    /// about to exit (layerfs-project#181): a pooled connection that is only
    /// dropped leaves the daemon reading a closed socket, which it logs and
    /// retains as a connection failure, one per process. Best effort, sent
    /// once: each idle connection is taken out of the pool, asked to end its
    /// session and closed, and every one is fenced at `deadline`, so a daemon
    /// that does not answer is dropped as it was before. A lent connection
    /// stays with its call, and a later call opens a connection again.
    /// Answers how many sessions the daemon ended.
    pub fn end_idle(&self, deadline: Instant) -> usize {
        let idle = {
            let mut pool = self.held();
            let idle = std::mem::take(&mut pool.idle);
            pool.open -= idle.len();
            idle
        };
        // the pool has room again: a waiting call may open its own
        self.freed.notify_all();
        let mut ended = 0;
        for mut control in idle {
            if control.is_failed() || Instant::now() >= deadline {
                continue;
            }
            // an idle connection has no I/O waits, so the fence is its bound
            let Ok(handle) = control.close_handle() else {
                continue;
            };
            // one that cannot be armed closes the connection unfenced, unsent
            let Ok(fence) = Fence::channel(handle, deadline) else {
                continue;
            };
            if matches!(control.call(Request::EndSession), Ok(Reply::SessionEnded)) {
                ended += 1;
            }
            drop(fence);
        }
        ended
    }

    fn held(&self) -> std::sync::MutexGuard<'_, Pool> {
        self.pool
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lease(&self, control: Control) -> Lease<'_> {
        Lease {
            controls: self,
            control: Some(control),
        }
    }
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        let Some(control) = self.control.take() else {
            return;
        };
        let mut pool = self.controls.held();
        // Quarantined when failed: its own failure or its channel's fence
        // ended it, and a later call may open another. It is closed after
        // the pool's lock is released.
        let failed = if control.is_failed() {
            pool.open -= 1;
            Some(control)
        } else {
            pool.idle.push(control);
            None
        };
        drop(pool);
        drop(failed);
        self.controls.freed.notify_one();
    }
}

impl Deref for Lease<'_> {
    type Target = Control;
    fn deref(&self) -> &Control {
        self.control.as_ref().expect("lent connection")
    }
}

impl DerefMut for Lease<'_> {
    fn deref_mut(&mut self) -> &mut Control {
        self.control.as_mut().expect("lent connection")
    }
}
