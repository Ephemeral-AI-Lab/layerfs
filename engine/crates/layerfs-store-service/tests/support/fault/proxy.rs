//! A TCP proxy between a Store's PostgreSQL sessions and the server that
//! counts every message the server sends while armed and can inject one
//! fault at message `N`:
//!
//! * [`Fault::Drop`]: message `N` and everything after it are discarded and
//!   both sockets of that connection are shut: the server sees its client
//!   vanish, the client sees the connection end without the reply.
//! * [`Fault::HoldKill`]: from message `N` on, that connection's replies are
//!   held (the server keeps running whatever the client already sent), the
//!   backend is terminated with `pg_terminate_backend` from a separate,
//!   direct connection, and once it is gone (bounded) the held bytes are
//!   delivered in order, followed by whatever the server sent before it
//!   closed: a network delay that outlives the backend.
//! * [`Fault::HoldKillOther`]: as `HoldKill`, but the backend terminated is
//!   that of the other connection this window saw first (for a Commit: the
//!   lane connection while the writer works inside the lane).
//! * [`Fault::Pause`]: from message `N` on, that connection's replies are
//!   held until the test calls [`FaultProxy::release`] (or 30 s pass), then
//!   delivered in order: the client is stopped at a chosen point while the
//!   test acts on the server from elsewhere.
//!
//! [`FaultProxy::cut`] ends one connection's client side on demand, while
//! its backend is still working on what it was sent, and
//! [`FaultProxy::refuse`] closes new connections as a stopped server would.
//!
//! Messages are the protocol's own (type byte and length); the startup of
//! a connection opened while armed counts too, except the steps of a
//! password login: a server that trusts its clients sends none, so a flight
//! has the same messages on both. The backend's pid comes from its
//! `BackendKeyData`. Nothing here is product code; the proxy listens on
//! 127.0.0.1 only.
//!
//! Each accepted connection dials the server on a thread of its own: an
//! upstream connect that fails ends only that connection (its client sees
//! it end, as with a server that cannot be reached), and one that hangs
//! holds no other dial; the proxy keeps accepting.
/// Which cases a run takes: a fault proxy's sweeps take turns over their steps.
#[allow(dead_code)]
#[path = "../../../../../../core/crates/layerfs-storage/tests/support/turn.rs"]
pub mod turn;
#[allow(unused_imports)]
pub use turn::this_turn;

use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Fault {
    Drop,
    HoldKill,
    HoldKillOther,
    Pause,
}

/// Where the armed fault fired.
#[derive(Clone, Debug)]
pub struct Fired {
    pub at: u64,
    pub connection: usize,
    pub kind: char,
    pub pid: Option<i32>,
    /// HoldKill: whether the backend was seen gone within the bound.
    pub killed: Option<bool>,
    /// The faulted connection's messages delivered to the client from the
    /// fault on (held, then passed through): the type byte, and for an
    /// `ErrorResponse` its SQLSTATE (`E22012`). Empty after a `Drop`.
    pub delivered: Vec<String>,
}

/// What one armed window saw.
#[derive(Clone, Debug, Default)]
pub struct Window {
    /// Server messages counted.
    pub seen: u64,
    /// Per counted message: its connection and type byte.
    pub log: Vec<(usize, char)>,
    /// Per counted `ErrorResponse`: its position in `log`, its connection
    /// and `E` with its SQLSTATE (`E22012`).
    pub errors: Vec<(u64, usize, String)>,
    pub fired: Option<Fired>,
}

#[derive(Default)]
struct State {
    armed: bool,
    target: Option<(u64, Fault)>,
    window: Window,
    pids: Vec<Option<i32>>,
    /// The client socket of each connection, and whether it was cut
    /// ([`FaultProxy::cut`]).
    clients: Vec<Option<TcpStream>>,
    cut: Vec<bool>,
    released: bool,
    /// While set, every new connection is closed at once ([`FaultProxy::refuse`]).
    refusing: bool,
    /// Set for good: the new connections still answered before one logs in
    /// and then hears nothing ([`FaultProxy::silent`]).
    silent: Option<u32>,
    /// Counts a reply's consecutive rows as one message ([`FaultProxy::rows_as_one`]).
    rows_as_one: bool,
    /// Optional per-round-trip latency injected on `ReadyForQuery` (`Z`) and
    /// `Authentication` (`R`) replies to simulate remote PostgreSQL RTT (#274).
    rtt: Duration,
}

pub struct FaultProxy {
    pub port: u16,
    shared: Arc<Mutex<State>>,
}

/// The proxy's connection string for the server `url` names.
pub fn proxied_url(url: &str, port: u16) -> (String, SocketAddr) {
    let config = layerfs_persistence::PostgresConfig::from_str(url).unwrap();
    let host = match &config.get_hosts()[0] {
        layerfs_persistence::PostgresHost::Tcp(host) => host.clone(),
        _ => panic!("the test server must be reached over TCP"),
    };
    let upstream = (
        host.as_str(),
        config.get_ports().first().copied().unwrap_or(5432),
    )
        .to_socket_addrs()
        .unwrap()
        .next()
        .unwrap();
    let mut proxied = format!(
        "host=127.0.0.1 port={port} user={} dbname={} sslmode=disable",
        config.get_user().unwrap(),
        config.get_dbname().unwrap_or(config.get_user().unwrap()),
    );
    if let Some(password) = config.get_password() {
        proxied.push_str(&format!(
            " password={}",
            String::from_utf8(password.to_vec()).unwrap()
        ));
    }
    (proxied, upstream)
}

impl FaultProxy {
    /// Starts a proxy to the server `url` names; returns it and the URL to
    /// dial through it. `admin` is the direct URL the killer connects with.
    pub fn start(url: &str) -> (Self, String) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (proxied, upstream) = proxied_url(url, port);
        let shared: Arc<Mutex<State>> = Arc::default();
        let state = shared.clone();
        let admin = url.to_owned();
        std::thread::spawn(move || {
            for client in listener.incoming() {
                let Ok(client) = client else { return };
                if state.lock().unwrap().refusing {
                    // A server that is down: the dial reaches no server.
                    let _ = client.shutdown(Shutdown::Both);
                    continue;
                }
                // The connection's index is taken here, in accept order, as
                // `pids()` and `HoldKillOther`'s "seen first" read it.
                let connection = {
                    let mut state = state.lock().unwrap();
                    state.pids.push(None);
                    state.clients.push(client.try_clone().ok());
                    state.cut.push(false);
                    state.pids.len() - 1
                };
                let state = state.clone();
                let admin = admin.clone();
                std::thread::spawn(move || {
                    // No bound of the proxy's own: the client's dial limit
                    // decides, as when it reaches the server directly.
                    let Ok(server) = TcpStream::connect(upstream) else {
                        // As a server that cannot be reached: the client sees
                        // its connection end; its index keeps no backend.
                        let _ = client.shutdown(Shutdown::Both);
                        state.lock().unwrap().clients[connection] = None;
                        return;
                    };
                    let _ = client.set_nodelay(true);
                    let _ = server.set_nodelay(true);
                    let (up_from, up_to) =
                        (client.try_clone().unwrap(), server.try_clone().unwrap());
                    std::thread::spawn(move || forward(up_from, up_to));
                    back(server, client, state.clone(), connection, &admin);
                    // Keep the stable index and PID for the trace, but release
                    // the socket used by cut() even on an injected early return.
                    state.lock().unwrap().clients[connection] = None;
                });
            }
        });
        (Self { port, shared }, proxied)
    }

    /// Starts counting from zero; `target` fires once at its message.
    pub fn arm(&self, target: Option<(u64, Fault)>) {
        let mut state = self.shared.lock().unwrap();
        state.armed = true;
        state.target = target;
        state.window = Window::default();
        state.released = false;
    }

    /// From now on a reply's consecutive data rows count as one message: for
    /// a flight that reads a set whose size varies from run to run by a row.
    #[allow(dead_code)]
    pub fn rows_as_one(&self) {
        self.shared.lock().unwrap().rows_as_one = true;
    }

    /// Waits (bounded) until the armed fault fired.
    pub fn wait_fired(&self, limit: Duration) -> bool {
        let until = Instant::now() + limit;
        while Instant::now() < until {
            if self.shared.lock().unwrap().window.fired.is_some() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        false
    }

    /// Lets a [`Fault::Pause`] deliver what it holds.
    pub fn release(&self) {
        self.shared.lock().unwrap().released = true;
    }

    /// Stops counting; what the window saw.
    pub fn disarm(&self) -> Window {
        let mut state = self.shared.lock().unwrap();
        state.armed = false;
        state.target = None;
        state.released = true;
        std::mem::take(&mut state.window)
    }

    /// Ends the client side of the connection whose backend is `pid`, as a
    /// partition the client noticed first: the client sees its connection
    /// end without the replies, while the server's side stays open, its
    /// replies are read and discarded (its writes succeed) and it gets an
    /// orderly end only after the bytes it was already sent, which it runs.
    /// False when no connection has that backend.
    pub fn cut(&self, pid: i32) -> bool {
        let mut state = self.shared.lock().unwrap();
        let Some(connection) = state.pids.iter().position(|p| *p == Some(pid)) else {
            return false;
        };
        state.cut[connection] = true;
        match &state.clients[connection] {
            Some(client) => client.shutdown(Shutdown::Both).is_ok(),
            None => false,
        }
    }

    /// While `down`, every new connection is closed as soon as it is
    /// accepted, as a stopped server's would be refused; connections
    /// already made are untouched.
    pub fn refuse(&self, down: bool) {
        self.shared.lock().unwrap().refusing = down;
    }

    /// From now on every new connection, after the first `spared`, logs in and
    /// then hears nothing of what the server answers; connections already made
    /// are untouched.
    #[allow(dead_code)]
    pub fn silent(&self, spared: u32) {
        self.shared.lock().unwrap().silent = Some(spared);
    }

    /// Sets an optional per-round-trip delay injected on server replies
    /// (`ReadyForQuery` / `Authentication`) to measure remote-latency scaling
    /// (e.g. +2 ms or +10 ms RTT, #274). Zero disables the delay.
    #[allow(dead_code)]
    pub fn set_rtt(&self, rtt: Duration) {
        self.shared.lock().unwrap().rtt = rtt;
    }

    /// Backend pids of the proxied connections, in the order the proxy
    /// accepted them: `None` until a backend's `BackendKeyData` passes, and
    /// for good when the connection's upstream connect failed.
    pub fn pids(&self) -> Vec<Option<i32>> {
        self.shared.lock().unwrap().pids.clone()
    }
}

/// Client to server: plain bytes.
fn forward(mut from: TcpStream, mut to: TcpStream) {
    let mut buffer = vec![0u8; 1 << 16];
    loop {
        let read = match from.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(read) => read,
        };
        if to.write_all(&buffer[..read]).is_err() {
            break;
        }
    }
    let _ = to.shutdown(Shutdown::Write);
}

/// Server to client, message by message.
fn back(
    mut server: TcpStream,
    mut client: TcpStream,
    shared: Arc<Mutex<State>>,
    connection: usize,
    admin: &str,
) {
    let mut buffer = vec![0u8; 1 << 16];
    let mut pending: Vec<u8> = Vec::new();
    let mut passthrough = false;
    let silent = match &mut shared.lock().unwrap().silent {
        Some(0) => true,
        Some(spared) => {
            *spared -= 1;
            false
        }
        None => false,
    };
    let mut logged_in = false;
    // Bytes delivered from the fault on, not yet a whole message.
    let mut tail: Vec<u8> = Vec::new();
    loop {
        let read = match server.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(read) => read,
        };
        if shared.lock().unwrap().cut[connection] || (silent && logged_in) {
            continue;
        }
        logged_in |= buffer[..read].ends_with(b"Z\0\0\0\x05I");
        if passthrough {
            delivered(&shared, &mut tail, &buffer[..read]);
            if client.write_all(&buffer[..read]).is_err() {
                break;
            }
            continue;
        }
        pending.extend_from_slice(&buffer[..read]);
        let mut offset = 0;
        let mut fault = None;
        let mut rtt_turns: u32 = 0;
        while pending.len() - offset >= 5 {
            let kind = pending[offset];
            let length =
                u32::from_be_bytes(pending[offset + 1..offset + 5].try_into().unwrap()) as usize;
            if pending.len() - offset < 1 + length {
                break;
            }
            let mut state = shared.lock().unwrap();
            if kind == b'K' && length >= 12 {
                let pid = i32::from_be_bytes(pending[offset + 5..offset + 9].try_into().unwrap());
                state.pids[connection] = Some(pid);
            }
            let more_rows = state.rows_as_one
                && kind == b'D'
                && state.window.log.last() == Some(&(connection, 'D'));
            if state.armed && !more_rows && !login_step(&pending[offset..offset + 1 + length]) {
                let at = state.window.seen;
                state.window.seen += 1;
                state.window.log.push((connection, kind as char));
                if kind == b'E' {
                    let code = error_kind(&pending[offset + 5..offset + 1 + length]);
                    state.window.errors.push((at, connection, code));
                }
                if let Some((target, chosen)) = state.target {
                    if target == at && state.window.fired.is_none() {
                        state.window.fired = Some(Fired {
                            at,
                            connection,
                            kind: kind as char,
                            pid: state.pids[connection],
                            killed: None,
                            delivered: Vec::new(),
                        });
                        fault = Some(chosen);
                        break;
                    }
                }
            }
            if matches!(kind, b'Z' | b'R') {
                rtt_turns = rtt_turns.saturating_add(1);
            }
            drop(state);
            offset += 1 + length;
        }
        if rtt_turns > 0 {
            let rtt = shared.lock().unwrap().rtt;
            if !rtt.is_zero() {
                std::thread::sleep(rtt * rtt_turns);
            }
        }
        if client.write_all(&pending[..offset]).is_err() {
            break;
        }
        pending.drain(..offset);
        match fault {
            None => {}
            Some(Fault::Drop) => {
                let _ = server.shutdown(Shutdown::Both);
                let _ = client.shutdown(Shutdown::Both);
                return;
            }
            Some(Fault::Pause) => {
                let until = Instant::now() + Duration::from_secs(30);
                while !shared.lock().unwrap().released && Instant::now() < until {
                    std::thread::sleep(Duration::from_millis(1));
                }
                delivered(&shared, &mut tail, &pending);
                if client.write_all(&pending).is_err() {
                    break;
                }
                pending.clear();
                passthrough = true;
            }
            Some(hold @ (Fault::HoldKill | Fault::HoldKillOther)) => {
                let pid = {
                    let state = shared.lock().unwrap();
                    if hold == Fault::HoldKill {
                        state.pids[connection]
                    } else {
                        state
                            .window
                            .log
                            .iter()
                            .map(|(c, _)| *c)
                            .find(|c| *c != connection)
                            .and_then(|other| state.pids[other])
                    }
                };
                // Held inside a connection's startup: its BackendKeyData is
                // among (or right behind) the held messages.
                let pid = match pid {
                    Some(pid) => Some(pid),
                    None if hold == Fault::HoldKill => {
                        let until = Instant::now() + Duration::from_secs(5);
                        let _ = server.set_read_timeout(Some(Duration::from_millis(50)));
                        loop {
                            if let Some(pid) = backend_pid(&pending) {
                                break Some(pid);
                            }
                            if Instant::now() >= until {
                                break None;
                            }
                            match server.read(&mut buffer) {
                                Ok(0) => break None,
                                Ok(read) => pending.extend_from_slice(&buffer[..read]),
                                Err(_) => {}
                            }
                        }
                    }
                    None => None,
                };
                let _ = server.set_read_timeout(None);
                if let Some(pid) = pid {
                    shared.lock().unwrap().pids[connection] = Some(pid);
                }
                if let Some(fired) = &mut shared.lock().unwrap().window.fired {
                    fired.pid = pid;
                }
                let killed = pid.map(|pid| kill(admin, pid));
                if let Some(fired) = &mut shared.lock().unwrap().window.fired {
                    fired.killed = killed;
                }
                delivered(&shared, &mut tail, &pending);
                if client.write_all(&pending).is_err() {
                    break;
                }
                pending.clear();
                passthrough = true;
            }
        }
    }
    let _ = client.shutdown(Shutdown::Write);
}

/// A window's `log` as text for a sweep's output: the messages in order,
/// each run of one connection's after its number (`0:TDCZ 1:CZ`).
#[allow(dead_code)]
pub fn flight(log: &[(usize, char)]) -> String {
    let mut text = String::new();
    let mut last = None;
    for (connection, kind) in log {
        if last.replace(*connection) != Some(*connection) {
            text.push_str(&format!(" {connection}:"));
        }
        text.push(*kind);
    }
    text.trim_start().to_owned()
}

/// Positions relative to a clean raced commit. The first error is the fused
/// refusal. The following CommandComplete and ReadyForQuery end that attempt.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug)]
pub struct Raced {
    pub refusal: u64,
    pub fused_end: u64,
    messages: u64,
}

#[allow(dead_code)]
impl Raced {
    pub fn from_log(log: &[(usize, char)]) -> Self {
        let refusal = log
            .iter()
            .position(|(_, kind)| *kind == 'E')
            .expect("the fused attempt's race refusal");
        let end = refusal
            + log[refusal..]
                .iter()
                .position(|(_, kind)| *kind == 'C')
                .expect("the fused COMMIT's answer")
            + 1;
        assert_eq!(log[end].1, 'Z', "the fused message's last reply");
        Self {
            refusal: refusal as u64,
            fused_end: end as u64,
            messages: log.len() as u64,
        }
    }

    /// Fault entry, refusal, fallback and completion. Each sweep must also
    /// verify that the faulted run reached the selected prefix of this log.
    pub fn boundaries(self) -> Vec<u64> {
        assert!(
            self.fused_end + 1 < self.messages,
            "a fallback follows the race"
        );
        let mut points = vec![
            0,
            self.refusal.saturating_sub(1),
            self.refusal,
            self.fused_end - 1,
            self.fused_end,
            self.fused_end + 1,
            self.messages - 2,
            self.messages - 1,
        ];
        points.sort_unstable();
        points.dedup();
        points
    }
}

/// Full exercises loss on entry to the flight and at completion on every
/// participating connection, including the writer and the lane release.
/// Only used when the caller also checks the prefix against the clean log.
#[allow(dead_code)]
pub fn reply_edges(log: &[(usize, char)]) -> Vec<u64> {
    assert!(!log.is_empty(), "the clean flight sent messages");
    let mut seen = std::collections::BTreeSet::new();
    let mut points = Vec::new();
    for (index, (connection, _)) in log.iter().enumerate().rev() {
        if seen.insert(*connection) || index == 0 {
            points.push(index as u64);
        }
    }
    points.reverse();
    points
}

/// The messages of a clean window's `log` that a sweep faults: enough of
/// every reply that no outcome is missed, not every message.
///
/// A reply is what one connection receives up to its `ReadyForQuery`. The
/// client acts on a whole reply, so losing any part of it is one state:
/// after a [`Fault::Drop`] only its last message, an error, a login message
/// (`R`) and a prepared statement's description (each answers on its own)
/// are kept. A killed
/// backend's held bytes still arrive, so there the first message and the
/// one before the last are kept too. Checked against sweeps of every
/// message on 2026-12-26: `Drop`, 753 messages of four flights left out,
/// none with another outcome than the one kept for it; `HoldKill`, three
/// flights swept twice, no repeatable outcome left out.
///
/// This holds only where a faulted run sends what the clean one sent up to
/// the fault: a sweep that selects steps checks it ([`assert_reached`]).
/// `standalone/writer_reopen_sweep.rs` cannot, so Load keeps every message.
///
/// `LAYERFS_SWEEP_ALL=1` keeps every message: run it once when a flight's
/// messages change, with `LAYERFS_TEST_TURN=all` or on each turn ([`turn`]).
#[allow(dead_code)]
pub fn steps(log: &[(usize, char)], fault: Fault) -> Vec<u64> {
    if std::env::var_os("LAYERFS_SWEEP_ALL").is_some_and(|all| all == "1") {
        return (0..log.len() as u64).collect();
    }
    let mut kept = std::collections::BTreeSet::new();
    let mut open = std::collections::BTreeMap::<usize, Vec<usize>>::new();
    let mut keep = |reply: &[usize]| {
        let last = reply.len() - 1;
        kept.insert(reply[last] as u64);
        if fault != Fault::Drop {
            kept.insert(reply[0] as u64);
            kept.insert(reply[last.saturating_sub(1)] as u64);
        }
        for (at, &message) in reply.iter().enumerate() {
            let kind = log[message].1;
            if matches!(kind, 'E' | 'R') || (matches!(kind, 'T' | 'n') && at + 1 == last) {
                kept.insert(message as u64);
            }
        }
    };
    for (message, (connection, kind)) in log.iter().enumerate() {
        open.entry(*connection).or_default().push(message);
        if *kind == 'Z' {
            keep(&open.remove(connection).unwrap());
        }
    }
    open.values().for_each(|reply| keep(reply));
    kept.into_iter().collect()
}

/// Checks that a run faulted at message `n` of the `clean` flight sent the
/// same messages up to it, so `n` is the step that was selected.
#[allow(dead_code)]
pub fn assert_reached(clean: &[(usize, char)], run: &[(usize, char)], n: u64, label: &str) {
    let kinds = |log: &[(usize, char)]| -> String {
        (log.iter().take(n as usize + 1))
            .map(|(_, kind)| *kind)
            .collect()
    };
    assert_eq!(kinds(run), kinds(clean), "{label}: the clean flight");
}

/// `E` and the SQLSTATE of an `ErrorResponse` body (`E22012`).
fn error_kind(body: &[u8]) -> String {
    let mut kind = "E".to_owned();
    // Fields: a code byte and a C string each, then a zero byte.
    let mut field = 0;
    while field < body.len() && body[field] != 0 {
        let end = body[field + 1..]
            .iter()
            .position(|b| *b == 0)
            .map_or(body.len(), |n| field + 1 + n);
        if body[field] == b'C' {
            kind.push_str(&String::from_utf8_lossy(&body[field + 1..end]));
        }
        field = end + 1;
    }
    kind
}

/// Whether `message` is a step of a password login: an authentication
/// message other than `AuthenticationOk`. The server names its backend only
/// after the login, so a fault that holds a step may have none to end.
pub fn login_step(message: &[u8]) -> bool {
    message[0] == b'R' && message.get(5..9) != Some(&[0; 4])
}

/// Records the whole messages of `bytes` (after what `tail` kept of the
/// last read) in the fired fault's `delivered`.
fn delivered(shared: &Mutex<State>, tail: &mut Vec<u8>, bytes: &[u8]) {
    tail.extend_from_slice(bytes);
    let mut offset = 0;
    let mut kinds = Vec::new();
    while tail.len() - offset >= 5 {
        let length = u32::from_be_bytes(tail[offset + 1..offset + 5].try_into().unwrap()) as usize;
        if tail.len() - offset < 1 + length {
            break;
        }
        let body = &tail[offset + 5..offset + 1 + length];
        kinds.push(match tail[offset] {
            b'E' => error_kind(body),
            kind => (kind as char).to_string(),
        });
        offset += 1 + length;
    }
    tail.drain(..offset);
    if let Some(fired) = &mut shared.lock().unwrap().window.fired {
        fired.delivered.extend(kinds);
    }
}

/// The pid in the first complete `BackendKeyData` of `bytes`, a run of
/// whole or partial server messages.
fn backend_pid(bytes: &[u8]) -> Option<i32> {
    let mut offset = 0;
    while bytes.len() - offset >= 5 {
        let length = u32::from_be_bytes(bytes[offset + 1..offset + 5].try_into().unwrap()) as usize;
        if bytes.len() - offset < 1 + length {
            return None;
        }
        if bytes[offset] == b'K' && length >= 12 {
            return Some(i32::from_be_bytes(
                bytes[offset + 5..offset + 9].try_into().unwrap(),
            ));
        }
        offset += 1 + length;
    }
    None
}

/// Terminates backend `pid` from a direct connection and waits (bounded,
/// 10 s) until it is gone.
fn kill(admin: &str, pid: i32) -> bool {
    let Ok(mut client) = postgres::Client::connect(admin, postgres::NoTls) else {
        return false;
    };
    if client
        .query_one("SELECT pg_terminate_backend($1)", &[&pid])
        .is_err()
    {
        return false;
    }
    let until = Instant::now() + Duration::from_secs(10);
    while Instant::now() < until {
        let alive: i64 = match client.query_one(
            "SELECT count(*) FROM pg_stat_activity WHERE pid = $1",
            &[&pid],
        ) {
            Ok(row) => row.get(0),
            Err(_) => return false,
        };
        if alive == 0 {
            return true;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    false
}
