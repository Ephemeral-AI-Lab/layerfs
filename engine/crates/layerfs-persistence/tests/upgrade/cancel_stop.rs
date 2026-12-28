//! A stop of the PostgreSQL `store upgrade` conversion is not lost (#1712).
//!
//! The conversion is one message the server runs as one transaction. A cancel
//! request reaches a session that runs no statement as a no-op: PostgreSQL
//! ignores it, and the client is told nothing about it. The old cancel thread
//! sent one request, before the conversion was sent, so a stop that landed in
//! that window was spent with no effect and the call went on to `Upgraded` or
//! `Busy`.
//!
//! This test drives a stop during `convert` through a pass-through proxy that
//! holds the conversion's text for a fixed moment: the first cancel request
//! then reaches a session that runs no statement and is spent, which is
//! exactly the window the issue names. The fix repeats the request while the
//! conversion has not answered, so a later request reaches the server while
//! message 2 waits on the held lock (57014, `Stopped`), and the Store stays
//! at its old format. NOT_RUN without `LAYERFS_TEST_POSTGRES_URL`.
use crate::support;

use layerfs_persistence::upgrade::{upgrade_postgresql, UpgradeError, UpgradeRequest};
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use support::pg::fixture::{FixtureDb, SCHEMA};

/// The four bytes that mark a `CancelRequest` body (protocol code 80877102).
const CANCEL_CODE: [u8; 4] = [0x04, 0xD2, 0x16, 0x2E];
/// A `CancelRequest`'s length field: the message is the length field itself
/// (16) plus the code, the process id and the secret key.
const CANCEL_LENGTH: [u8; 4] = [0x00, 0x00, 0x00, 0x10];
/// A byte of message 2's `set_config('lock_timeout', ...)` line. No other
/// text on the upgrade's connection carries the word, so the proxy can tell
/// the conversion from the startup packet, message 1, and the cancel
/// requests.
const CONVERSION_MARK: &[u8] = b"lock_timeout";
/// How long the proxy holds the conversion's text. The stop's first request
/// is spent on the idle session during it, and the fix's repeated requests
/// (every [`CANCEL_RETRY_MS` in the code, 50 ms here) cover the moment the
/// server starts the statement: the conversion cannot answer before the hold
/// ends, so at least nine requests are sent while it does.
const CONVERSION_HOLD: Duration = Duration::from_millis(500);

/// A pass-through proxy that counts the `CancelRequest` packets (a 4-byte
/// length of 16 followed by the code `80877102`; a `CancelRequest` has no
/// type byte) the client sends on fresh connections, and holds the bytes
/// carrying [`CONVERSION_MARK`] for [`CONVERSION_HOLD`]. The upgrade's own
/// connection opens with a startup packet (a length-8 prefix, major version
/// 3), never the cancel code.
struct HeldProxy {
    port: u16,
    cancels: Arc<AtomicUsize>,
}

impl HeldProxy {
    /// A proxy on a fresh loopback port in front of `upstream`.
    fn start(upstream: SocketAddr) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let cancels = Arc::new(AtomicUsize::new(0));
        let accept_cancels = Arc::clone(&cancels);
        std::thread::spawn(move || {
            for client in listener.incoming() {
                let Ok(mut client) = client else { return };
                let cancels = Arc::clone(&accept_cancels);
                std::thread::spawn(move || {
                    let Ok(mut server) = TcpStream::connect(upstream) else {
                        let _ = client.shutdown(Shutdown::Both);
                        return;
                    };
                    let (from, to) = (client.try_clone().unwrap(), server.try_clone().unwrap());
                    std::thread::spawn(move || forward(from, to, cancels));
                    // Server to client: plain bytes, nothing to count or hold.
                    let mut buffer = vec![0u8; 1 << 16];
                    loop {
                        match server.read(&mut buffer) {
                            Ok(0) | Err(_) => break,
                            Ok(read) => {
                                if client.write_all(&buffer[..read]).is_err() {
                                    break;
                                }
                            }
                        }
                    }
                    let _ = client.shutdown(Shutdown::Write);
                });
            }
        });
        Self { port, cancels }
    }

    /// The `CancelRequest` packets counted so far.
    fn cancels(&self) -> usize {
        self.cancels.load(Ordering::SeqCst)
    }
}

/// Client to server: count whole `CancelRequest` packets and pass them at
/// once; hold the bytes carrying [`CONVERSION_MARK`] for
/// [`CONVERSION_HOLD`]; pass every other byte on. A held byte stream is an
/// incomplete message: the server runs no statement from it, which is the
/// point of the hold.
fn forward(mut from: TcpStream, mut to: TcpStream, cancels: Arc<AtomicUsize>) {
    let mut buffer = vec![0u8; 1 << 16];
    let mut unread: Vec<u8> = Vec::new();
    let mut counted_cancel = false;
    let mut held_conversion = false;
    loop {
        let read = match from.read(&mut buffer) {
            Ok(0) | Err(_) => {
                let _ = to.write_all(&unread);
                let _ = to.shutdown(Shutdown::Write);
                return;
            }
            Ok(read) => read,
        };
        unread.extend_from_slice(&buffer[..read]);
        if !counted_cancel
            && unread.len() >= 8
            && unread[..4] == CANCEL_LENGTH
            && unread[4..8] == CANCEL_CODE
        {
            counted_cancel = true;
            cancels.fetch_add(1, Ordering::SeqCst);
        }
        if !held_conversion
            && unread
                .windows(CONVERSION_MARK.len())
                .any(|window| window == CONVERSION_MARK)
        {
            // Hold from the first unread byte: the server must run no
            // statement while the stop's first request is spent on it.
            std::thread::sleep(CONVERSION_HOLD);
            held_conversion = true;
        }
        if to.write_all(&unread).is_err() {
            return;
        }
        unread.clear();
    }
}

/// The server `url` names, as one socket address.
fn upstream_of(url: &str) -> SocketAddr {
    let config = layerfs_persistence::PostgresConfig::from_str(url).unwrap();
    let host = match &config.get_hosts()[0] {
        layerfs_persistence::PostgresHost::Tcp(host) => host.clone(),
        other => panic!("the test server must be reached over TCP, not {other:?}"),
    };
    let port = config.get_ports().first().copied().unwrap_or(5432);
    (host.as_str(), port)
        .to_socket_addrs()
        .unwrap()
        .next()
        .unwrap()
}

/// The URL for the server `url` names, dialing through the proxy's `port`.
fn proxied_url(url: &str, port: u16) -> String {
    let config = layerfs_persistence::PostgresConfig::from_str(url).unwrap();
    let user = config.get_user().unwrap();
    let mut proxied = format!(
        "host=127.0.0.1 port={port} user={user} dbname={} sslmode=disable",
        config.get_dbname().unwrap_or(user),
    );
    if let Some(password) = config.get_password() {
        proxied.push_str(&format!(
            " password={}",
            String::from_utf8(password.to_vec()).unwrap()
        ));
    }
    proxied
}

#[test]
fn a_stop_during_convert_is_repeated_until_the_conversion_answers() {
    let Some(admin) = support::pg::url() else {
        return;
    };
    let db = FixtureDb::restore_from(&admin, "stop_convert", "postgresql/v6");
    // Another session holds a lock a conversion step needs: message 2 waits
    // on it (up to its 2 s lock timeout) instead of finishing, so the
    // repeated requests have a running statement to interrupt.
    let mut holder = db.client();
    holder
        .batch_execute("BEGIN; LOCK TABLE branch IN ACCESS EXCLUSIVE MODE")
        .unwrap();
    let proxy = HeldProxy::start(upstream_of(&db.url));
    let url = proxied_url(&db.url, proxy.port);

    // The stop lands as `convert` starts, before the server runs anything:
    // the proxy holds the conversion for [`CONVERSION_HOLD`], so the first
    // cancel request is spent on an idle session, as in the issue.
    let cancel = AtomicBool::new(false);
    let request = UpgradeRequest {
        cancel: &cancel,
        failpoint: None,
    };
    let started = Instant::now();
    let answer = upgrade_postgresql(&url, SCHEMA, &request, &mut |phase| {
        if phase == "convert" {
            cancel.store(true, Ordering::SeqCst);
        }
    });
    let elapsed = started.elapsed();
    let count = proxy.cancels();
    holder.batch_execute("ROLLBACK").unwrap();
    let version: i64 = db
        .client()
        .query_one("SELECT schema_version FROM history_meta", &[])
        .unwrap()
        .get(0);
    let error = answer.unwrap_err();
    assert!(
        matches!(error, UpgradeError::Stopped),
        "the stop was lost: {error:?} after {elapsed:?}, {count} cancel request(s)"
    );
    assert!(
        count >= 2,
        "only {count} cancel request(s): the first was spent on the idle \
         session and none repeated it (elapsed {elapsed:?})"
    );
    assert_eq!(version, 6, "the Store changed under a stop");
    assert!(elapsed < Duration::from_secs(10), "{elapsed:?}");
}
