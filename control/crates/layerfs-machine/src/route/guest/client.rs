//! The caller's side: one request per connection, sent once.
use super::frame::{frame_bytes, read_frame, receive, write_frame, MAX_FRAME, MAX_HELLO};
use super::hello::Hello;
use super::observation::{ReadCause, ReadFailure};
use layerfs_home::reply::outcome::{refused, Outcome, FIX, NEXT, NEXT_FIELDS};
use layerfs_home::reply::values::take_field;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

/// How the caller reaches a machine's worker (from `machine/<name>/worker.json`).
#[derive(Clone, PartialEq, Eq)]
pub struct Endpoint {
    /// The loopback address on the caller's host.
    pub address: SocketAddr,
    /// The worker's secret.
    pub secret: String,
}

/// The secret is never shown.
impl std::fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Endpoint")
            .field("address", &self.address)
            .field("secret", &"<redacted>")
            .finish()
    }
}

const CONNECT: Duration = Duration::from_secs(10);

/// How long one send waits for each of its steps ([`send_within`]): a call
/// that must answer in a known time whatever its worker does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Budget {
    /// The connection.
    pub connect: Duration,
    /// The worker's whole answer to the secret.
    pub hello: Duration,
    /// The whole answer, from when the request is sent.
    pub answer: Duration,
}

/// A stream read until `end`, however many reads that takes; with no end,
/// as the stream is set.
struct Until<'a> {
    stream: &'a TcpStream,
    end: Option<Instant>,
}

impl Read for Until<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if let Some(end) = self.end {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(std::io::ErrorKind::TimedOut.into());
            }
            self.stream.set_read_timeout(Some(left))?;
        }
        let mut stream = self.stream;
        stream.read(buffer)
    }
}

/// How long the caller waits for the worker to answer its secret.
/// `LAYERFS_TEST_WORKER_HELLO_MS` (hidden, for tests only) shortens it, to
/// 1 s at least: a start replaces a worker that does not answer in time.
pub const HELLO_WAIT: Duration = Duration::from_secs(10);

/// How long a ping waits for its answer. Other operations wait for theirs
/// as long as they run (a command, a move): the worker has answered the
/// secret by then, so it is serving. `LAYERFS_TEST_WORKER_PING_MS` (hidden,
/// for tests only) shortens it.
pub const PING_WAIT: Duration = Duration::from_secs(10);

/// [`HELLO_WAIT`], or what a test shortens it to.
fn hello_wait() -> Duration {
    crate::test_wait("LAYERFS_TEST_WORKER_HELLO_MS", HELLO_WAIT).max(Duration::from_secs(1))
}

/// Runs one host operation `op` in the worker. Events the worker sends
/// (progress, command output) go to `events`. A request too large is
/// `TooLarge` and a worker that cannot be reached or does not answer its
/// secret in [`HELLO_WAIT`] is `Unavailable`, and so is one of another
/// build ([`super::Hello::mismatch`]); a wrong secret is the worker's
/// refusal (`Denied`). In each, the request was not sent. A
/// connection lost after the request was sent is `Unknown`: the operation
/// may have run, and nothing is resent.
pub fn call(
    endpoint: &Endpoint,
    op: &str,
    args: SdkValue,
    events: &mut dyn FnMut(SdkValue),
) -> Outcome {
    attempt(endpoint, op, args, events).unwrap_or_else(|Unreached(refusal)| Err(refusal))
}

/// Like [`call`], distinguishing a failure before dispatch. Keep the
/// request alive so a large attachment needs no second buffer.
pub fn attempt(
    endpoint: &Endpoint,
    op: &str,
    args: SdkValue,
    events: &mut dyn FnMut(SdkValue),
) -> Result<Outcome, Unreached> {
    let value = envelope(op, args);
    let (prefix, tail) = match super::frame::encode(&value, true) {
        Ok(parts) => parts,
        Err(error) => return Ok(Err(error)),
    };
    let mut events = |event| {
        events(event);
        Ok(())
    };
    if tail.is_empty() {
        drop(value);
        return send(endpoint, op, &prefix, &mut events, None);
    }
    send_parts(endpoint, op, (&prefix, tail), &mut events, None)
}

/// Where a call's events go; refusing one ends the call ([`send`]).
pub type EventSink<'a> = dyn FnMut(SdkValue) -> Result<(), SdkRefusal> + 'a;

/// A worker that was not reached: the connection, the secret or the
/// worker's answer to it failed, and the request was not sent. Only this
/// may start a machine before the request is sent once (#535 R1).
#[derive(Debug)]
pub struct Unreached(pub SdkRefusal);

/// Request `{ op, args }` framed once, with the caller's home id, and
/// `trace_step: true` while this thread's steps are timed (the worker then
/// answers its own, `steps`); `TooLarge` past [`super::MAX_FRAME`].
pub fn request(op: &str, args: SdkValue) -> Result<Vec<u8>, SdkRefusal> {
    frame_bytes(&envelope(op, args))
}

fn envelope(op: &str, args: SdkValue) -> SdkValue {
    let mut request = SdkValue::map([("op", SdkValue::text(op)), ("args", args)]);
    // the caller's home id: the worker's root has none of its own (O33)
    if let Some(id) = layerfs_home::disk::guest::current_id() {
        request = layerfs_home::disk::with_field(request, "home_id", SdkValue::Text(id));
    }
    if layerfs_home::log::trace::stepping() {
        request = layerfs_home::disk::with_field(request, "trace_step", SdkValue::Bool(true));
    }
    request
}

/// Sends the framed `request` (for operation `op`) on one new connection:
/// the secret first, alone, then the request once. [`Unreached`] when
/// nothing was sent; otherwise the operation's outcome, `Unknown` when the
/// answer was lost after the request was sent. The answer is waited for at
/// most `answer_within`, or as long as the operation runs. An event that
/// `events` refuses (a caller that cannot keep up with the stream, such as
/// `project.export` whose local write failed) closes the connection, so the
/// worker stops at its next event; the outcome is that refusal.
pub fn send(
    endpoint: &Endpoint,
    op: &str,
    request: &[u8],
    events: &mut EventSink<'_>,
    answer_within: Option<Duration>,
) -> Result<Outcome, Unreached> {
    send_parts(endpoint, op, (request, &[]), events, answer_within)
}

fn send_parts(
    endpoint: &Endpoint,
    op: &str,
    request: (&[u8], &[u8]),
    events: &mut EventSink<'_>,
    answer_within: Option<Duration>,
) -> Result<Outcome, Unreached> {
    let started = Instant::now();
    layerfs_home::log::trace::step("route");
    let waits = Waits {
        connect: CONNECT,
        hello: hello_wait(),
        read: answer_within,
        answer: None,
    };
    let sent = send_once(endpoint, op, request, events, waits);
    let worker = endpoint.address.to_string();
    layerfs_home::log::trace::connection(&worker, op, sent.is_ok(), started);
    ordinary(sent)
}

type Observed = Result<Result<SdkValue, ReadFailure>, ReadFailure>;

fn ordinary(sent: Observed) -> Result<Outcome, Unreached> {
    sent.map(|answer| answer.map_err(|failure| failure.refusal))
        .map_err(|failure| Unreached(failure.refusal))
}

/// [`send`] within `budget`: the connection, the worker's whole answer to
/// the secret and the whole answer to the request each have their own
/// limit, and a send that makes no progress is cut at the answer's. For an
/// operation that sends no events and must answer in a known time
/// (layerfs-project#178's `inspect`). An answer that does not come in time
/// is `Unknown`, as any lost answer.
pub fn send_within(
    endpoint: &Endpoint,
    op: &str,
    request: &[u8],
    budget: Budget,
) -> Result<Outcome, Unreached> {
    ordinary(send_observed(endpoint, op, request, budget))
}

/// One bounded read. An outer failure precedes the request and an inner
/// failure follows the send attempt. Both keep the observed cause.
pub fn send_observed(
    endpoint: &Endpoint,
    op: &str,
    request: &[u8],
    budget: Budget,
) -> Result<Result<SdkValue, ReadFailure>, ReadFailure> {
    let started = Instant::now();
    layerfs_home::log::trace::step("route");
    let waits = Waits {
        connect: budget.connect,
        hello: budget.hello,
        read: None,
        answer: Some(budget.answer),
    };
    let sent = send_once(endpoint, op, (request, &[]), &mut |_| Ok(()), waits);
    let worker = endpoint.address.to_string();
    layerfs_home::log::trace::connection(&worker, op, sent.is_ok(), started);
    sent
}

/// The waits of one send.
#[derive(Clone, Copy)]
struct Waits {
    connect: Duration,
    /// The whole hello.
    hello: Duration,
    /// Each read of the answer, when limited.
    read: Option<Duration>,
    /// The whole answer and each write of the request, when limited.
    answer: Option<Duration>,
}

fn send_once(
    endpoint: &Endpoint,
    op: &str,
    request: (&[u8], &[u8]),
    events: &mut EventSink<'_>,
    waits: Waits,
) -> Observed {
    let unavailable = |cause: ReadCause, why: &dyn std::fmt::Display| {
        cause.failure(refused(
            "Unavailable",
            format!(
                "the worker at {} does not answer: {why}; {op} was not sent",
                endpoint.address
            ),
        ))
    };
    let (stream, hello) =
        greet(endpoint, waits.connect, waits.hello).map_err(|refusal| match refusal {
            Greeting::Refused(refusal) => ReadCause::Refused.failure(refusal),
            Greeting::Unanswered(cause, why) => unavailable(cause, &why),
        })?;
    // a worker of another build is sent nothing
    if let Some(refusal) = hello.mismatch(&endpoint.address.to_string()) {
        return Err(ReadCause::Refused.failure(refusal));
    }
    stream
        .set_read_timeout(waits.read)
        .and_then(|()| stream.set_write_timeout(waits.answer))
        .map_err(|error| unavailable(ReadCause::io(&error), &error))?;
    let end = waits.answer.map(|wait| Instant::now() + wait);
    // from here the request may have reached the worker: nothing is resent
    Ok(answer(stream, op, request, events, end))
}

/// Why a worker did not answer its secret.
enum Greeting {
    /// It refused (a wrong secret: `Denied`) or answered no known frame.
    Refused(SdkRefusal),
    /// It could not be reached or did not answer in time ([`HELLO_WAIT`]).
    Unanswered(ReadCause, String),
}

/// One new connection to the worker, its secret sent alone and answered:
/// the open stream and what the worker said of itself. Nothing else is
/// sent. The connection waits at most `connect`, and the whole answer to
/// the secret at most `hello`.
fn greet(
    endpoint: &Endpoint,
    connect: Duration,
    hello: Duration,
) -> Result<(TcpStream, Hello), Greeting> {
    let unanswered =
        |error: std::io::Error| Greeting::Unanswered(ReadCause::io(&error), error.to_string());
    let mut stream = TcpStream::connect_timeout(&endpoint.address, connect).map_err(unanswered)?;
    layerfs_home::log::trace::step("connect");
    let _ = stream.set_nodelay(true);
    // the secret first, alone: the worker answers it before the request
    stream.set_write_timeout(Some(hello)).map_err(unanswered)?;
    let secret = SdkValue::map([("secret", SdkValue::text(&endpoint.secret))]);
    write_frame(&mut stream, &secret).map_err(unanswered)?;
    let mut answered = Until {
        stream: &stream,
        end: Some(Instant::now() + hello),
    };
    let frame = receive(&mut answered, MAX_HELLO);
    stream.set_write_timeout(None).map_err(unanswered)?;
    match frame {
        Ok(Some(frame)) if frame.get("ready").is_some() => {
            layerfs_home::log::trace::step("ready");
            let hello = Hello::of(&frame);
            Ok((stream, hello))
        }
        Ok(Some(frame)) => Err(Greeting::Refused(match frame.get("refused") {
            Some(refusal) => worker_refusal(refusal, &[]),
            None => refused(
                "Failed",
                "the worker answered its secret with no known frame",
            ),
        })),
        Ok(None) => Err(Greeting::Unanswered(
            ReadCause::Lost,
            "it closed the connection".to_owned(),
        )),
        Err(error) => Err(Greeting::Unanswered(
            ReadCause::frame(&error),
            error.into_refusal().message,
        )),
    }
}

/// What the worker at `endpoint` says of itself when it answers its secret
/// (its protocol and bundle), whatever build it is; the connection then
/// closes with no request. `Unavailable` when it does not answer, its
/// refusal (`Denied`) when it refuses the secret.
pub fn hello(endpoint: &Endpoint) -> Result<Hello, SdkRefusal> {
    hello_within(endpoint, hello_wait())
}

/// [`hello`], its answer waited for at most `wait`: what a live read asks,
/// which has a bound of its own to keep.
pub fn hello_within(endpoint: &Endpoint, wait: Duration) -> Result<Hello, SdkRefusal> {
    let started = Instant::now();
    let greeted = greet(endpoint, CONNECT.min(wait), wait);
    layerfs_home::log::trace::connection(&endpoint.address.to_string(), "hello", false, started);
    match greeted {
        Ok((_, hello)) => Ok(hello),
        Err(Greeting::Refused(refusal)) => Err(refusal),
        Err(Greeting::Unanswered(_, why)) => Err(refused(
            "Unavailable",
            format!("the worker at {} does not answer: {why}", endpoint.address),
        )),
    }
}

/// Writes the request and reads the events and the answer, all of it by
/// `end` when there is one.
fn answer(
    mut stream: TcpStream,
    op: &str,
    request: (&[u8], &[u8]),
    events: &mut EventSink<'_>,
    end: Option<Instant>,
) -> Result<SdkValue, ReadFailure> {
    stream
        .write_all(request.0)
        .and_then(|()| stream.write_all(request.1))
        .and_then(|()| stream.flush())
        .map_err(|error| {
            ReadCause::io(&error).failure(refused(
                "Unknown",
                format!("sending {op} to the worker failed part way ({error}); it was not resent"),
            ))
        })?;
    layerfs_home::log::trace::step("request");
    loop {
        let mut answered = Until {
            stream: &stream,
            end,
        };
        let mut frame = match receive(&mut answered, MAX_FRAME) {
            Ok(Some(frame)) => frame,
            Ok(None) => {
                return Err(ReadCause::Lost.failure(lost(op, "the worker closed the connection")))
            }
            Err(error) => {
                return Err(
                    ReadCause::frame(&error).failure(lost(op, &error.into_refusal().message))
                )
            }
        };
        if let Some(event) = take_field(&mut frame, "event") {
            if let Err(refusal) = events(event) {
                let _ = stream.shutdown(std::net::Shutdown::Both);
                return Err(ReadCause::Refused.failure(refusal));
            }
            continue;
        }
        // a worker's steps, when this call asked for them (`trace_step`)
        layerfs_home::log::trace::step("answer");
        if let Some(steps) = frame.get("steps") {
            layerfs_home::log::trace::steps_from(steps);
        }
        if let Some(value) = take_field(&mut frame, "value") {
            return Ok(value);
        } else if let Some(refusal) = frame.get("refused") {
            let refusal = worker_refusal(refusal, &[request.0, request.1]);
            return Err(ReadCause::Refused.failure(refusal));
        } else {
            return Err(ReadCause::Lost.failure(refused(
                "Failed",
                "the worker sent a frame of no known kind",
            )));
        }
    }
}

pub(crate) fn refusal_of(refusal: &SdkValue) -> SdkRefusal {
    SdkRefusal {
        code: refusal.get_text("code").unwrap_or("Failed").to_owned(),
        message: refusal.get_text("message").unwrap_or("").to_owned(),
        detail: refusal.get("detail").cloned().unwrap_or_default(),
    }
}

/// [`refusal_of`] for a machine's worker. People and agents run a `fix` as
/// LayerFS's own, so one that came over the connection is kept only when it
/// is a line a worker gives for the framed `request`, on the Store or
/// Sandbox that names. Of the fields for the next call, those LayerFS gives
/// are kept.
pub(crate) fn worker_refusal(refusal: &SdkValue, request: &[&[u8]]) -> SdkRefusal {
    let mut refusal = refusal_of(refusal);
    let code = &refusal.code;
    if let SdkValue::Map(fields) = &mut refusal.detail {
        fields.retain_mut(|(key, value)| match (key.as_str(), value) {
            (FIX, SdkValue::Text(fix)) => given(fix, code, request).is_some(),
            (FIX, _) => false,
            (NEXT, SdkValue::Map(next)) => {
                next.retain(|(name, _)| NEXT_FIELDS.contains(&name.as_str()));
                true
            }
            (NEXT, _) => false,
            _ => true,
        });
    }
    refusal
}

/// `Some` when a worker that refuses `request` with `code` gives `fix`.
fn given(fix: &str, code: &str, request: &[&[u8]]) -> Option<()> {
    let words: Vec<&str> = fix.split(' ').collect();
    let (key, name) = match words[..] {
        ["layerfs", "home", "doctor"] => return Some(()),
        ["layerfs", "store", "get", name, "--with", "live"] => ("store", name),
        ["layerfs", "store", "upgrade" | "disconnect", name] if code == "OldStore" => {
            ("store", name)
        }
        ["layerfs", "store", "compact", name] => ("store", name),
        ["layerfs", "sandbox", "remove", name]
        | ["layerfs", "workspace", "list", "--sandbox", name] => ("sandbox", name),
        ["layerfs", "workspace", "unmount", handle] => {
            let (sandbox, name) = handle.split_once(':')?;
            plain(name).then_some(("sandbox", sandbox))?
        }
        _ => return None,
    };
    let sent = read_frame(&mut request.concat().as_slice()).ok()??;
    if words[2] == "compact" && sent.get_text("op") != Some("store.compact") {
        return None;
    }
    // a Store call has its arguments, and a Sandbox call its own, one below
    let args = sent.get("args")?;
    let mut places: Vec<&SdkValue> = vec![args];
    places.extend(args.get("args").into_iter().chain(args.get("more")));
    // a call on a Workspace may have the Store of its Sandbox there alone
    if let Some(SdkValue::List(others)) = args.get("others") {
        places.extend(others);
    }
    let named = places.iter().any(|at| at.get_text(key) == Some(name));
    (plain(name) && named).then_some(())
}

/// Whether a shell and a command line take `name` as it is.
fn plain(name: &str) -> bool {
    !name.starts_with('-')
        && !name.is_empty()
        && (name.chars()).all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
}

fn lost(op: &str, why: &str) -> SdkRefusal {
    refused(
        "Unknown",
        format!("{op}: the worker's answer was lost ({why}); it may have run, and was not resent"),
    )
}

/// Whether the worker answers its secret: `{ kind: "worker", version, pid }`.
/// Its answer is waited for at most [`PING_WAIT`].
pub fn ping(endpoint: &Endpoint) -> Outcome {
    let request = request("worker.ping", SdkValue::Null)?;
    send(
        endpoint,
        "worker.ping",
        &request,
        &mut |_| Ok(()),
        Some(crate::test_wait("LAYERFS_TEST_WORKER_PING_MS", PING_WAIT)),
    )
    .unwrap_or_else(|Unreached(refusal)| Err(refusal))
}
