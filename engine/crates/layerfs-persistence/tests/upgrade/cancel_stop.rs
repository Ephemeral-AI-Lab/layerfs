//! Stops before dispatch and during a blocked PostgreSQL conversion (#1712).
//!
//! The conversion is one message the server runs as one transaction. A cancel
//! request reaches a session that runs no statement as a no-op: PostgreSQL
//! ignores it, and the client is told nothing about it. The old cancel thread
//! sent one request, before the conversion was sent, so a stop that landed in
//! that window was spent with no effect and the call went on to `Upgraded` or
//! `Busy`.
//!
//! This test drives a stop during `convert` through a pass-through proxy that
//! holds the conversion's text until the first cancel connection closes: the first cancel request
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
/// A pass-through proxy that counts the `CancelRequest` packets (a 4-byte
/// length of 16 followed by the code `80877102`; a `CancelRequest` has no
/// type byte) the client sends on fresh connections, and holds the bytes
/// carrying [`CONVERSION_MARK`] until PostgreSQL closes a cancel connection. The upgrade's own
/// connection opens with a startup packet (a length-8 prefix, major version
/// 3), never the cancel code.
struct HeldProxy {
    port: u16,
    cancels: Arc<AtomicUsize>,
}

impl HeldProxy {
    /// A proxy on a fresh loopback port in front of `upstream`.
    fn start(upstream: SocketAddr, stop: Arc<AtomicBool>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let cancels = Arc::new(AtomicUsize::new(0));
        let completed = Arc::new(AtomicBool::new(false));
        let accept_cancels = Arc::clone(&cancels);
        std::thread::spawn(move || {
            for client in listener.incoming() {
                let Ok(mut client) = client else { return };
                let cancels = Arc::clone(&accept_cancels);
                let stop = Arc::clone(&stop);
                let completed = Arc::clone(&completed);
                std::thread::spawn(move || {
                    let Ok(mut server) = TcpStream::connect(upstream) else {
                        let _ = client.shutdown(Shutdown::Both);
                        return;
                    };
                    let (from, to) = (client.try_clone().unwrap(), server.try_clone().unwrap());
                    let is_cancel = Arc::new(AtomicBool::new(false));
                    let marker = Arc::clone(&is_cancel);
                    let acknowledged = Arc::clone(&completed);
                    std::thread::spawn(move || {
                        forward(from, to, cancels, stop, marker, acknowledged)
                    });
                    // Server to client: plain bytes, nothing to count or hold.
                    let mut buffer = vec![0u8; 1 << 16];
                    loop {
                        match server.read(&mut buffer) {
                            Ok(0) => {
                                if is_cancel.load(Ordering::SeqCst) {
                                    completed.store(true, Ordering::SeqCst);
                                }
                                break;
                            }
                            Err(_) => break,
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
/// once; hold the bytes carrying [`CONVERSION_MARK`] until the first cancel completes; pass every other byte on. A held byte stream is an
/// incomplete message: the server runs no statement from it, which is the
/// point of the hold.
fn forward(
    mut from: TcpStream,
    mut to: TcpStream,
    cancels: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    is_cancel: Arc<AtomicBool>,
    completed: Arc<AtomicBool>,
) {
    let mut buffer = vec![0u8; 1 << 16];
    let mut unread: Vec<u8> = Vec::new();
    let mut header = Vec::new();
    let mut held_conversion = false;
    loop {
        let read = match from.read(&mut buffer) {
            Ok(0) | Err(_) => {
                let _ = to.shutdown(Shutdown::Write);
                return;
            }
            Ok(read) => read,
        };
        let chunk = &buffer[..read];
        if header.len() < 8 {
            header.extend_from_slice(&chunk[..read.min(8 - header.len())]);
            if header.len() == 8 && header[..4] == CANCEL_LENGTH && header[4..] == CANCEL_CODE {
                is_cancel.store(true, Ordering::SeqCst);
                cancels.fetch_add(1, Ordering::SeqCst);
            }
        }
        unread.extend_from_slice(chunk);
        if !held_conversion
            && unread
                .windows(CONVERSION_MARK.len())
                .any(|window| window == CONVERSION_MARK)
        {
            stop.store(true, Ordering::SeqCst);
            let start = Instant::now();
            // A header observed here says nothing about delivery. Wait for
            // server EOF on that distinct connection before releasing SQL.
            while !completed.load(Ordering::SeqCst) {
                if start.elapsed() >= Duration::from_secs(5) {
                    let _ = to.shutdown(Shutdown::Both);
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            held_conversion = true;
        }
        if to.write_all(chunk).is_err() {
            return;
        }
        // Inspect a marker split across reads without forwarding any byte twice.
        let keep_from = unread.len().saturating_sub(CONVERSION_MARK.len() - 1);
        unread.drain(..keep_from);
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
    let cancel = Arc::new(AtomicBool::new(false));
    let proxy = HeldProxy::start(upstream_of(&db.url), Arc::clone(&cancel));
    let url = proxied_url(&db.url, proxy.port);

    let request = UpgradeRequest {
        cancel: &cancel,
        failpoint: None,
    };
    let answer = upgrade_postgresql(&url, SCHEMA, &request, &mut |_| {});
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
        "the stop was lost: {error:?} after {count} cancel request(s)"
    );
    assert!(
        count >= 2,
        "only {count} cancel request(s): the first was spent on the idle \
         session and none repeated it"
    );
    assert_eq!(version, 6, "the Store changed under a stop");
}

#[test]
fn stop_at_convert_notification_prevents_dispatch_without_a_lock() {
    let Some(admin) = support::pg::url() else {
        return;
    };
    let db = FixtureDb::restore_from(&admin, "stop_dispatch", "postgresql/v6");
    let cancel = AtomicBool::new(false);
    let request = UpgradeRequest {
        cancel: &cancel,
        failpoint: None,
    };
    let result = upgrade_postgresql(&db.url, SCHEMA, &request, &mut |phase| {
        if phase == "convert" {
            cancel.store(true, Ordering::SeqCst);
        }
    });
    assert!(matches!(result, Err(UpgradeError::Stopped)));
    let version: i64 = db
        .client()
        .query_one("SELECT schema_version FROM history_meta", &[])
        .unwrap()
        .get(0);
    assert_eq!(version, 6);
}
