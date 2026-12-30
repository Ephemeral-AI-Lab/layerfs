//! Bounded authenticated control-connection workers under one ordinary limit with one recovery slot.
use super::{
    accept::{self, Limited, PAUSE},
    slots::{recovery_request, SlotClass, SlotCounts, SlotTicket},
};
use crate::application::{Application, ApplicationError, ConnectionFailure};
use layerfs_protocol::{
    daemon::{Call, DaemonPhase, Reply, Request},
    duplex::{
        self as transport,
        admission::{self as admission_notice, AdmissionNotice, AdmissionReason},
    },
    initial_record::InitialRecord,
};
use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    sync::Arc,
    thread,
    time::Duration,
};

/// Bounded conversion of an admission count to the notice's one byte.
fn saturating(count: usize) -> u8 {
    u8::try_from(count).unwrap_or(u8::MAX)
}

/// Writes one advisory pre-handshake capacity notice and drains what the
/// caller may still send, so it reads the notice rather than a reset. Every
/// socket operation is bounded; failure is ignored (the socket ends anyway).
fn write_capacity_notice(stream: &mut TcpStream, notice: &AdmissionNotice) {
    let _ = stream.set_write_timeout(Some(Duration::from_millis(100)));
    let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
    if admission_notice::write(stream, notice).is_err() {
        return;
    }
    let mut sink = [0u8; 512];
    let _ = stream.read(&mut sink);
}

/// A synthetic failure for a worker that panicked: bounded, and released
/// through the same one-finish path as any other failure.
fn panic_failure(ticket: SlotTicket, payload: Box<dyn std::any::Any + Send>) -> ConnectionFailure {
    let message = payload
        .downcast_ref::<&str>()
        .map(|text| (*text).to_owned())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "non-string panic payload".to_owned());
    let mut message = format!("connection worker panicked: {message}");
    if message.len() > 512 {
        let mut end = 512;
        while !message.is_char_boundary(end) {
            end -= 1;
        }
        message.truncate(end);
        message.push('…');
    }
    ConnectionFailure {
        slot: ticket.index,
        received: None,
        original: None,
        cause: ApplicationError::Worker(message),
        fence_error: None,
        diagnostic_error: None,
    }
}

/// Owns one admission ticket. Exactly one `finish` happens: the explicit
/// call, or `Drop` during an unwind or a spawn failure.
struct SlotGuard {
    application: Arc<Application>,
    ticket: SlotTicket,
    done: bool,
}

impl SlotGuard {
    fn finish(&mut self, result: Result<(), ConnectionFailure>) {
        if self.done {
            return;
        }
        self.done = true;
        // The accept loop joins a previous worker after its slot is free.
        // Finish any potentially blocking logging before exposing the slot.
        if let Err(failure) = result {
            let _ = writeln!(std::io::stderr().lock(), "{failure:?}");
        }
        {
            let mut state = self.application.state.lock();
            state.slots.finish(self.ticket);
            self.application.changed.notify_all();
        }
    }
}

impl Drop for SlotGuard {
    fn drop(&mut self) {
        if !self.done {
            self.finish(Err(ConnectionFailure {
                slot: self.ticket.index,
                received: None,
                original: None,
                cause: ApplicationError::Worker("dropped before completion".to_owned()),
                fence_error: None,
                diagnostic_error: None,
            }));
        }
    }
}

impl Application {
    /// Admits ordinary controls and one installer or recovery connection. An `accept` failure that leaves the
    /// listener usable is logged and passed over; only a fatal one returns.
    pub fn serve(self: &Arc<Self>, listener: TcpListener) -> Result<(), ApplicationError> {
        let mut limited = Limited::new();
        loop {
            let (mut stream, _) = match listener.accept() {
                Ok(accepted) => accepted,
                Err(error) => {
                    let Some(kind) = accept::passing(&error) else {
                        let _ = writeln!(
                            std::io::stderr().lock(),
                            "layerfs-daemon: {}",
                            accept::fatal(&error)
                        );
                        return Err(ApplicationError::Io(error));
                    };
                    if let Some(line) = limited.passed(kind, &error) {
                        let _ = writeln!(std::io::stderr().lock(), "layerfs-daemon: {line}");
                    }
                    // a pause, not a retry: nothing was received or is resent
                    thread::sleep(PAUSE);
                    continue;
                }
            };
            let ticket = {
                let mut state = self.state.lock();
                match state.slots.admit().or_else(|| state.slots.reserve()) {
                    Some(ticket) => ticket,
                    None => {
                        let counts = state.slots.counts();
                        let reason = if state.startup.phase != DaemonPhase::ControlReady {
                            AdmissionReason::starting()
                        } else {
                            AdmissionReason::no_pool_slot()
                        };
                        let notice = AdmissionNotice::new(
                            reason,
                            0,
                            saturating(counts.limit.saturating_sub(counts.open)),
                            0,
                        );
                        drop(state);
                        write_capacity_notice(&mut stream, &notice);
                        continue;
                    }
                }
            };
            let previous = {
                let mut state = self.state.lock();
                state.workers[ticket.index].take()
            };
            if previous.is_some_and(|worker| worker.join().is_err()) {
                let _ = writeln!(
                    std::io::stderr().lock(),
                    "layerfs-daemon: control worker of slot {} ended by a panic; its slot is free, serving continues",
                    ticket.index
                );
            }
            let application = self.clone();
            let guard = SlotGuard {
                application: self.clone(),
                ticket,
                done: false,
            };
            let worker = thread::Builder::new()
                .name(format!("layerfs-control-{}", ticket.index))
                .spawn(move || {
                    let mut guard = guard;
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        application.connection(stream, ticket, &mut guard)
                    }))
                    .unwrap_or_else(|payload| Err(panic_failure(ticket, payload)));
                    guard.finish(result);
                });
            if let Ok(worker) = worker {
                let mut state = self.state.lock();
                state.workers[ticket.index] = Some(worker);
            }
        }
    }

    fn connection(
        &self,
        stream: TcpStream,
        ticket: SlotTicket,
        guard: &mut SlotGuard,
    ) -> Result<(), ConnectionFailure> {
        let slot = ticket.index;
        let class = if slot == usize::from(self.setup.limits.connections) {
            SlotClass::Reserved
        } else {
            SlotClass::Pool
        };
        let timeout = Some(Duration::from_millis(u64::from(
            self.setup.limits.handshake_ms,
        )));
        let socket_failure = |cause| ConnectionFailure {
            slot,
            received: None,
            original: None,
            cause: ApplicationError::Io(cause),
            fence_error: None,
            diagnostic_error: None,
        };
        // One absolute fence also bounds trickling reads and repeated Hello.
        // Closing the socket never releases a still-executing worker's slot.
        // A handshake can straddle the transition to ControlReady.
        let mut fence = if class == SlotClass::Reserved {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            let socket = stream.try_clone().map_err(socket_failure)?;
            Some(transport::fence::Fence::on(socket, deadline).map_err(socket_failure)?)
        } else {
            None
        };
        stream.set_read_timeout(timeout).map_err(socket_failure)?;
        stream.set_write_timeout(timeout).map_err(socket_failure)?;
        // Keep one descriptor to clear admission I/O waits after the first owned request.
        #[cfg(not(windows))]
        let settings = stream.try_clone().map_err(socket_failure)?;
        let mut connection =
            transport::accept(stream, &self.setup.private_key, self.setup.control_peer).map_err(
                |cause| ConnectionFailure {
                    slot,
                    received: None,
                    original: None,
                    cause: ApplicationError::Channel(cause),
                    fence_error: None,
                    diagnostic_error: None,
                },
            )?;
        let mut first = true;
        loop {
            let request = {
                let bytes = match connection.receive.receive() {
                    Ok(bytes) => bytes,
                    Err(cause) => {
                        return Err(ConnectionFailure {
                            slot,
                            received: None,
                            original: None,
                            cause: ApplicationError::Channel(cause),
                            fence_error: None,
                            diagnostic_error: None,
                        })
                    }
                };
                match InitialRecord::decode(bytes) {
                    Ok(request) => request,
                    Err(cause) => {
                        let received = Some(bytes.to_vec());
                        // A client of another build is told so before the
                        // close; the decode failure stays this connection's.
                        if let Some(answer) = layerfs_protocol::daemon::version_refusal(bytes) {
                            let _ = connection.send.send(&answer);
                        }
                        let fence_error = connection.send.close().err();
                        return Err(ConnectionFailure {
                            slot,
                            received,
                            original: None,
                            cause: ApplicationError::Protocol(cause),
                            fence_error,
                            diagnostic_error: None,
                        });
                    }
                }
            };
            let initial = first;
            first = false;
            if initial {
                // Winsock can keep the handshake timeout on the two live
                // streams when a duplicate changes its own settings.
                #[cfg(windows)]
                if let Err(error) = connection.clear_io_waits() {
                    return Err(ConnectionFailure {
                        slot,
                        received: None,
                        original: Some(request),
                        cause: match error {
                            transport::ChannelError::Io(io) => ApplicationError::Io(io),
                            cause => ApplicationError::Channel(cause),
                        },
                        fence_error: None,
                        diagnostic_error: None,
                    });
                }
                #[cfg(not(windows))]
                if let Err(cause) = settings
                    .set_read_timeout(None)
                    .and_then(|()| settings.set_write_timeout(None))
                {
                    let mut failure = socket_failure(cause);
                    failure.original = Some(request);
                    return Err(failure);
                }
            }
            match request {
                InitialRecord::Install(manifest) => {
                    let original = manifest.clone();
                    if !self
                        .install(&mut connection, manifest, slot, fence.take())
                        .map_err(|mut failure| {
                            failure.original = Some(InitialRecord::Install(original));
                            failure
                        })?
                        || class == SlotClass::Reserved
                    {
                        return Ok(());
                    }
                }
                InitialRecord::Control(call) => {
                    let (outcome, diagnostic_error, telemetry) =
                        if matches!(call.request, Request::Observed { .. }) {
                            self.observed_control(&call, slot, class)
                        } else {
                            (self.control(&call, class), None, None)
                        };
                    let session_end =
                        matches!(call.request, Request::EndSession) && outcome.is_ok();
                    // A successful first Hello may be followed by one request.
                    // Refusals, repeated Hello and observed calls also close.
                    let done = class == SlotClass::Reserved
                        && !(initial
                            && matches!(call.request, Request::Hello(_))
                            && outcome.is_ok());
                    let ready = reported_ready(&outcome);
                    let committed = committed_token(&call.request);
                    let frees = frees_memory(&call.request);
                    let served = match crate::workspace::answer_call(
                        &mut connection,
                        call,
                        outcome,
                        telemetry,
                    ) {
                        Ok(served) if ready => {
                            self.reader_after_ready();
                            served
                        }
                        Ok(served) => served,
                        Err(cause) => {
                            if let Some(token) = committed {
                                self.reclaim_after_commit(token);
                            }
                            if frees {
                                self.quiet.note();
                            }
                            return Err(ConnectionFailure {
                                slot,
                                received: None,
                                original: None,
                                cause: ApplicationError::Control(cause),
                                fence_error: None,
                                diagnostic_error,
                            });
                        }
                    };
                    if let Some(token) = committed {
                        self.reclaim_after_commit(token);
                    }
                    if frees {
                        self.quiet.note();
                    }
                    if let Some(error) = diagnostic_error {
                        return Err(ConnectionFailure {
                            slot,
                            received: None,
                            original: None,
                            cause: ApplicationError::RetainedControl(Box::new(served)),
                            fence_error: connection.send.close().err(),
                            diagnostic_error: Some(error),
                        });
                    }
                    // A failed operation with unresolved custody is closed and
                    // logged rather than left open for further calls.
                    if let Err(cause) = &served.outcome {
                        if cause.uncertain() {
                            return Err(ConnectionFailure {
                                slot,
                                received: None,
                                original: None,
                                cause: ApplicationError::RetainedControl(Box::new(served)),
                                fence_error: connection.send.close().err(),
                                diagnostic_error: None,
                            });
                        }
                    }
                    if session_end {
                        connection
                            .receive
                            .wait_peer_end()
                            .map_err(|ending| ConnectionFailure {
                                slot,
                                received: ending.received.map(|byte| vec![byte]),
                                original: None,
                                cause: ApplicationError::SessionEnd {
                                    served: Box::new(served),
                                    ending,
                                },
                                fence_error: None,
                                diagnostic_error: None,
                            })?;
                        return Ok(());
                    }
                    drop(served);
                    if done {
                        // The peer takes the close for a free slot: an
                        // unmount revokes, then dials again to detach.
                        guard.finish(Ok(()));
                        return Ok(());
                    }
                }
            }
        }
    }

    fn control(
        &self,
        call: &Call,
        class: SlotClass,
    ) -> Result<crate::workspace::Success, crate::workspace::Failure> {
        self.control_operation(&call.request, class)
    }
    /// After the daemon reported ready (a `Hello` answered ControlReady was
    /// sent), opens one idle Store reader on a thread of its own, so the
    /// first mount takes it instead of connecting (#64, owner decision
    /// 2026-11-06). It never delays readiness, opens at most once per Store
    /// (later calls return at once) and only where readers are shared
    /// (PostgreSQL). A failure is written to the daemon's log and counted
    /// (`ReuseWork::prefill_failures`), never tried again.
    fn reader_after_ready(&self) {
        let state = self.state.lock();
        let Some(service) = state.startup.service.clone() else {
            return;
        };
        drop(state);
        let store = service.store.clone();
        let spawned = std::thread::Builder::new()
            .name("layerfs-idle-reader".into())
            .spawn(move || {
                if let Some(Err(error)) = store.prefill_reader() {
                    eprintln!(
                        "layerfs-daemon: idle Store reader after readiness not opened: {error}"
                    );
                }
            });
        if let Err(error) = spawned {
            eprintln!("layerfs-daemon: idle Store reader thread not started: {error}");
        }
    }

    /// After a Commit's answer: hands the overlay reclamation its releases
    /// left queued to the overlay's reclaim thread, so the connection reads
    /// its next call at once and no call waits for it (#679).
    fn reclaim_after_commit(&self, token: layerfs_protocol::daemon::WorkspaceToken) {
        let service = self.state.lock().startup.service.clone();
        if let Some(service) = service {
            service.reclaim_after_commit(token);
        }
    }

    pub(crate) fn control_operation(
        &self,
        request: &Request,
        class: SlotClass,
    ) -> Result<crate::workspace::Success, crate::workspace::Failure> {
        use crate::workspace::{Failure, Success};
        use layerfs_protocol::daemon::{ControlCode, DaemonPhase};
        if matches!(request, Request::EndSession) {
            return Ok(Success::reply(Reply::SessionEnded));
        }
        if let Request::Hello(request) = request {
            return self
                .hello(*request, class)
                .map(|status| Success::reply(Reply::Hello(status)));
        }
        let state = self.state.lock();
        if class == SlotClass::Reserved && state.startup.phase != DaemonPhase::ControlReady {
            return Err(Failure::Rejected(
                ControlCode::Capacity,
                "reserved installer slot",
            ));
        }
        let service = state.startup.service.clone();
        let phase = state.startup.phase;
        drop(state);
        // The recovery-class reserved slot (ControlReady) serves only the
        // recovery operation set; anything else is refused Capacity and the
        // connection is closed (#547 slice 3).
        if class == SlotClass::Reserved && !recovery_request(request) {
            return Err(Failure::Rejected(
                ControlCode::Capacity,
                "reserved recovery slot",
            ));
        }
        if let Request::Sdk(call) = request {
            if call.method == layerfs_protocol::daemon::OPERATION {
                return self
                    .connection_failures()
                    .map(|value| Success::reply(Reply::Sdk(value)));
            }
        }
        match service {
            Some(service) => {
                let outcome = service.execute_control(request);
                self.session.note(&outcome);
                outcome
            }
            None if phase == DaemonPhase::Retained => Err(Failure::Rejected(
                ControlCode::Unknown,
                "original Store startup custody retained",
            )),
            None => Err(Failure::Rejected(
                ControlCode::Busy,
                "Store control Service not ready",
            )),
        }
    }

    /// The daemon's control-capacity read model: `{ open, limit }`.
    fn connection_failures(
        &self,
    ) -> Result<layerfs_protocol::sdk::SdkValue, crate::workspace::Failure> {
        Ok(capacity_report(self.connection_slots()).to_sdk())
    }
}

fn capacity_report(counts: SlotCounts) -> layerfs_protocol::daemon::CapacityModel {
    layerfs_protocol::daemon::CapacityModel {
        open: counts.open as i64,
        limit: counts.limit as i64,
    }
}

/// The Workspace of a Commit request, observed or not.
fn committed_token(request: &Request) -> Option<layerfs_protocol::daemon::WorkspaceToken> {
    match request {
        Request::Commit(control) | Request::CommitAttempt(control, _) => Some(control.token),
        #[cfg(windows)]
        Request::WindowsCommit(value) => Some(value.control.token),
        Request::Observed { request, .. } => committed_token(request),
        _ => None,
    }
}

/// Whether `request` is a Commit or an unmount, after which the daemon
/// process gives freed heap memory back once quiet (layerfs-project#352).
fn frees_memory(request: &Request) -> bool {
    match request {
        Request::Commit(_) | Request::CommitAttempt(_, _) | Request::DetachRevoked(_, _) => true,
        #[cfg(windows)]
        Request::WindowsCommit(_) => true,
        Request::Observed { request, .. } => frees_memory(request),
        _ => false,
    }
}

/// Whether `outcome` answers a `Hello` with the daemon ControlReady.
fn reported_ready(outcome: &Result<crate::workspace::Success, crate::workspace::Failure>) -> bool {
    matches!(outcome, Ok(success) if matches!(
        &success.reply,
        Reply::Hello(status) if status.phase == layerfs_protocol::daemon::DaemonPhase::ControlReady
    ))
}
