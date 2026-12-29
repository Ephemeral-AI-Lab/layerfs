//! One observational hello and ping on a socket with an absolute deadline.
use super::{
    super::{frame_bytes, read_frame_within, Endpoint, Hello, MAX_HELLO},
    client::{refusal_of, request},
};
use layerfs_home::reply::outcome::{refused, Outcome};
use layerfs_home::reply::values::take_field;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::time::{Duration, Instant};

/// Allowlisted observational worker requests; ordinary host operations are excluded.
#[derive(Clone, Copy)]
pub enum DiagnosticOperation {
    /// Fixed-root sandbox daemon observation.
    Sandbox,
    /// Fixed-root SQLite integrity observation.
    Store,
    /// The machine's Sandbox network (`machine.network`).
    Network,
    /// A read of a Store's live project list.
    ProjectList,
    /// A PostgreSQL reachability observation from this worker.
    StoreReach,
}
/// An authenticated diagnostic connection; nothing is automatically retried.
pub struct DiagnosticWorker {
    stream: DeadlineStream,
    /// Authenticated protocol and bundle identity, checked before a ping.
    pub hello: Hello,
}

/// Connects and authenticates without refreshing records or starting a worker.
/// Every read/write, including a trickling frame, is bounded by `deadline`.
pub fn diagnostic_connect(
    endpoint: &Endpoint,
    deadline: Instant,
) -> Result<DiagnosticWorker, SdkRefusal> {
    if !endpoint.address.ip().is_loopback()
        || endpoint.address.port() == 0
        || endpoint.secret.is_empty()
    {
        return Err(refused(
            "InvalidInput",
            "worker endpoint must have a loopback address, nonzero port and secret",
        ));
    }
    let duration = remaining(deadline).map_err(io_refusal)?;
    let socket = TcpStream::connect_timeout(&endpoint.address, duration).map_err(io_refusal)?;
    let _ = socket.set_nodelay(true);
    let mut stream = DeadlineStream {
        socket,
        deadline: Some(deadline),
    };
    let secret = frame_bytes(&SdkValue::map([(
        "secret",
        SdkValue::text(&endpoint.secret),
    )]))?;
    if secret.len() > MAX_HELLO + 4 {
        return Err(refused(
            "InvalidInput",
            "worker secret exceeds hello frame limit",
        ));
    }
    stream.write_all(&secret).map_err(io_refusal)?;
    let frame = read_frame_within(&mut stream, MAX_HELLO)?
        .ok_or_else(|| refused("Unavailable", "worker closed before authenticating"))?;
    if let Some(value) = frame.get("refused") {
        return Err(refusal_of(value));
    }
    if frame.get("ready") != Some(&SdkValue::Bool(true)) {
        return Err(refused("Failed", "worker did not return a ready hello"));
    }
    Ok(DiagnosticWorker {
        hello: Hello::of(&frame),
        stream,
    })
}

impl DiagnosticWorker {
    /// Store-only response observation: a full audit has no invented total deadline.
    /// Connect/authentication have already used the finite greeting deadline.
    pub fn diagnose_store(
        mut self,
        args: SdkValue,
        response_deadline: Option<Instant>,
        events: &mut dyn FnMut(SdkValue) -> Result<(), SdkRefusal>,
    ) -> Outcome {
        self.stream.deadline = response_deadline;
        self.diagnose(DiagnosticOperation::Store, args, events)
    }

    /// Runs one full SQLite audit, with a one-byte cancellation request on
    /// the already authenticated connection. The read half stays available
    /// for the partial report.
    pub fn verify_store(
        mut self,
        args: SdkValue,
        cancelled: &AtomicBool,
        events: &mut dyn FnMut(SdkValue) -> Result<(), SdkRefusal>,
    ) -> Outcome {
        self.stream.deadline = None;
        self.diagnose_inner(DiagnosticOperation::Store, args, Some(cancelled), events)
    }
    /// Sends one allowlisted observational request with bounded event/result frames.
    /// A lost answer after attempting send remains Unknown, with no replay.
    pub fn diagnose(
        self,
        operation: DiagnosticOperation,
        args: SdkValue,
        events: &mut dyn FnMut(SdkValue) -> Result<(), SdkRefusal>,
    ) -> Outcome {
        self.diagnose_inner(operation, args, None, events)
    }

    fn diagnose_inner(
        mut self,
        operation: DiagnosticOperation,
        args: SdkValue,
        cancelled: Option<&AtomicBool>,
        events: &mut dyn FnMut(SdkValue) -> Result<(), SdkRefusal>,
    ) -> Outcome {
        if let Some(refusal) = self.hello.mismatch(
            &self
                .stream
                .socket
                .peer_addr()
                .map_err(io_refusal)?
                .to_string(),
        ) {
            return Err(refusal);
        }
        let (op, maximum) = match operation {
            DiagnosticOperation::Sandbox => ("doctor.sandbox", 64 * 1024),
            DiagnosticOperation::Store => ("store.diagnose", 64 * 1024),
            DiagnosticOperation::Network => ("network.inspect", 64 * 1024),
            DiagnosticOperation::ProjectList => ("project.list", super::super::MAX_FRAME),
            DiagnosticOperation::StoreReach => ("store.reach", 64 * 1024),
        };
        let request = match operation {
            DiagnosticOperation::ProjectList | DiagnosticOperation::StoreReach => {
                request(op, args)?
            }
            _ => frame_bytes(&SdkValue::map([("op", SdkValue::text(op)), ("args", args)]))?,
        };
        let socket = cancelled
            .map(|_| self.stream.socket.try_clone())
            .transpose()
            .map_err(io_refusal)?;
        if request.len() > maximum {
            return Err(refused(
                "TooLarge",
                "diagnostic request exceeds bounded frame",
            ));
        }
        let unsent = |_| {
            refused(
                "Unknown",
                "diagnostic send failed after attempt; nothing resent",
            )
        };
        let Some((cancelled, socket)) = cancelled.zip(socket) else {
            self.stream.write_all(&request).map_err(unsent)?;
            return self.read_answer(maximum, events);
        };
        std::thread::scope(|scope| {
            let (done, ended) = mpsc::channel();
            // admitted before the request goes out, and waiting until it
            // did: a thread the OS refuses is the refusal, with nothing sent
            let (sent, started) = mpsc::channel();
            let watcher = std::thread::Builder::new()
                .name("layerfs-diag-cancel".into())
                .spawn_scoped(scope, move || {
                    cancel_request(socket, cancelled, started, ended)
                });
            let watcher = match watcher {
                Ok(watcher) => watcher,
                Err(error) => {
                    return Err(refused(
                        "Unavailable",
                        format!("the diagnostic's cancel watcher could not start ({error}); nothing was sent"),
                    ))
                }
            };
            let result = self
                .stream
                .write_all(&request)
                .map_err(unsent)
                .and_then(|()| {
                    let _ = sent.send(());
                    self.read_answer(1024 * 1024, events)
                });
            // a send that failed never signalled `sent`: dropping it ends the
            // watcher's wait for the request, or the join below waits forever
            drop(sent);
            drop(done);
            let _ = watcher.join();
            result
        })
    }

    fn read_answer(
        &mut self,
        maximum: usize,
        events: &mut dyn FnMut(SdkValue) -> Result<(), SdkRefusal>,
    ) -> Outcome {
        loop {
            let mut frame = read_frame_within(&mut self.stream, maximum)
                .map_err(|_| {
                    refused(
                        "Unknown",
                        "diagnostic answer was lost or invalid; nothing resent",
                    )
                })?
                .ok_or_else(|| refused("Unknown", "worker closed without diagnostic answer"))?;
            if let Some(value) = take_field(&mut frame, "event") {
                events(value)?;
                continue;
            }
            if let Some(value) = take_field(&mut frame, "value") {
                return Ok(value);
            }
            if let Some(value) = frame.get("refused") {
                return Err(refusal_of(value));
            }
            return Err(refused("Unknown", "worker returned no diagnostic result"));
        }
    }
    /// Sends only the existing read-only worker.ping request, after compatibility.
    pub fn ping(mut self) -> Outcome {
        if let Some(refusal) = self.hello.mismatch(
            &self
                .stream
                .socket
                .peer_addr()
                .map_err(io_refusal)?
                .to_string(),
        ) {
            return Err(refusal);
        }
        let request = frame_bytes(&SdkValue::map([
            ("op", SdkValue::text("worker.ping")),
            ("args", SdkValue::map([("capacity", SdkValue::Bool(true))])),
        ]))?;
        self.stream.write_all(&request).map_err(io_refusal)?;
        let mut frame = read_frame_within(&mut self.stream, MAX_HELLO)?
            .ok_or_else(|| refused("Unavailable", "worker closed without answering ping"))?;
        if let Some(value) = take_field(&mut frame, "value") {
            return Ok(value);
        }
        if let Some(value) = frame.get("refused") {
            return Err(refusal_of(value));
        }
        Err(refused("Failed", "worker returned no ping result"))
    }
}

fn cancel_request(
    mut socket: TcpStream,
    cancelled: &AtomicBool,
    started: mpsc::Receiver<()>,
    ended: mpsc::Receiver<()>,
) {
    // the request goes out first: until it did, or the send is given up
    // (`started` ends), nothing is written here
    if started.recv().is_err() {
        return;
    }
    loop {
        if cancelled.load(Ordering::Relaxed) {
            let _ = socket.set_write_timeout(Some(Duration::from_millis(20)));
            if socket.write_all(&[1]).is_err()
                || matches!(
                    ended.recv_timeout(Duration::from_millis(900)),
                    Err(mpsc::RecvTimeoutError::Timeout)
                )
            {
                let _ = socket.shutdown(Shutdown::Both);
            }
            return;
        }
        if !matches!(
            ended.recv_timeout(Duration::from_millis(20)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ) {
            return;
        }
    }
}

fn io_refusal(error: io::Error) -> SdkRefusal {
    refused(
        if matches!(
            error.kind(),
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
        ) {
            "Timeout"
        } else {
            "Unavailable"
        },
        format!("worker diagnostic connection: {error}"),
    )
}

fn remaining(deadline: Instant) -> io::Result<Duration> {
    let duration = deadline.saturating_duration_since(Instant::now());
    if duration.is_zero() {
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "diagnostic deadline exceeded",
        ))
    } else {
        Ok(duration)
    }
}

struct DeadlineStream {
    socket: TcpStream,
    deadline: Option<Instant>,
}
impl Read for DeadlineStream {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.socket
            .set_read_timeout(self.deadline.map(remaining).transpose()?)?;
        self.socket.read(bytes)
    }
}
impl Write for DeadlineStream {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.socket
            .set_write_timeout(self.deadline.map(remaining).transpose()?)?;
        self.socket.write(bytes)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.socket
            .set_write_timeout(self.deadline.map(remaining).transpose()?)?;
        self.socket.flush()
    }
}
