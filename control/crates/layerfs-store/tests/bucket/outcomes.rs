//! Multipart cleanup, stop, limits and ambiguous outcomes against a fault peer.
use layerfs_home::reply::events::Stop;
use layerfs_store::backup::bucket::progress::{self, Progress};
use layerfs_store::backup::opendal::OpenDalDriver;
use layerfs_store::backup::providers::s3::{S3Config, MAX_PART, MAX_PARTS};
use layerfs_store::backup::{
    bucket::{Credentials, Driver, Metadata, RemoteError},
    providers::{r2, s3},
};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const MIB: u64 = 1024 * 1024;

/// What the server does with the request it matches.
#[derive(Clone, Copy, PartialEq)]
enum Act {
    Reply,
    /// Reads the request, then closes without answering.
    HangUp,
    /// Reads the body 1 KiB every 20 ms and never answers.
    Trickle,
    /// Explicit denial after the server has accepted the body.
    Deny,
    Redirect,
}

/// The server's act for each kind of request.
#[derive(Clone, Copy)]
struct Script {
    part2: Act,
    complete: Act,
    abort: Act,
    put: Act,
}

/// The request lines a server read, in order.
type Log = Arc<Mutex<Vec<String>>>;

fn server(script: Script) -> String {
    server_logged(script).0
}

/// A server that also records each request line it reads.
fn server_logged(script: Script) -> (String, Log) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let log = Log::default();
    let served = Arc::clone(&log);
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { return };
            let log = Arc::clone(&served);
            thread::spawn(move || serve(stream, script, &log));
        }
    });
    (endpoint, log)
}

fn serve(stream: TcpStream, script: Script, log: &Log) {
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut out = stream;
    loop {
        let mut head = String::new();
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            let end = line == "\r\n";
            head.push_str(&line);
            if end {
                break;
            }
        }
        let line = head.lines().next().unwrap().to_owned();
        log.lock().unwrap().push(line.clone());
        let length: u64 = head
            .lines()
            .find_map(|l| {
                l.to_ascii_lowercase()
                    .strip_prefix("content-length:")
                    .map(|v| v.trim().to_owned())
            })
            .map_or(0, |v| v.parse().unwrap());
        let (act, status, extra, body) = if line.starts_with("POST ") && !line.contains("uploadId")
        {
            let xml = "<InitiateMultipartUploadResult><UploadId>u1</UploadId></InitiateMultipartUploadResult>";
            (Act::Reply, 200, String::new(), xml.to_owned())
        } else if line.starts_with("PUT ") && line.contains("partNumber=") {
            let act = if line.contains("partNumber=2") {
                script.part2
            } else {
                Act::Reply
            };
            (act, 200, "etag: \"e\"\r\n".to_owned(), String::new())
        } else if line.starts_with("POST ") {
            let xml = "<CompleteMultipartUploadResult></CompleteMultipartUploadResult>";
            (script.complete, 200, String::new(), xml.to_owned())
        } else if line.starts_with("DELETE ") {
            (script.abort, 204, String::new(), String::new())
        } else {
            (script.put, 200, "etag: \"e\"\r\n".to_owned(), String::new())
        };
        if act == Act::Deny {
            let xml = "<Error><Code>AccessDenied</Code></Error>";
            let reply = format!(
                "HTTP/1.1 403 test\r\ncontent-length: {}\r\n\r\n{xml}",
                xml.len()
            );
            out.write_all(reply.as_bytes()).unwrap();
            std::io::copy(&mut (&mut reader).take(length), &mut std::io::sink()).ok();
            return;
        }
        if act == Act::Trickle {
            let mut piece = [0u8; 1024];
            while reader.read(&mut piece).unwrap_or(0) > 0 {
                thread::sleep(Duration::from_millis(20));
            }
            return;
        }
        std::io::copy(&mut (&mut reader).take(length), &mut std::io::sink()).unwrap();
        if act == Act::Redirect {
            out.write_all(b"HTTP/1.1 307 Redirect\r\nLocation: /other\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
            return;
        }
        if act == Act::HangUp {
            let _ = out.shutdown(Shutdown::Both);
            return;
        }
        let reply = format!(
            "HTTP/1.1 {status} test\r\n{extra}content-length: {}\r\n\r\n{body}",
            body.len()
        );
        out.write_all(reply.as_bytes()).unwrap();
    }
}

fn client(endpoint: &str, io_timeout: Duration, part_size: u64) -> OpenDalDriver {
    S3Config {
        endpoint: endpoint.to_owned(),
        bucket: "layerfs-test".to_owned(),
        prefix: String::new(),
        region: "us-east-1".to_owned(),
        credentials: Credentials {
            access_key: "a".to_owned(),
            secret_key: "b".to_owned(),
        },
        connect_timeout: Duration::from_secs(5),
        io_timeout,
        part_size,
        limits: s3::limits(),
    }
    .connect()
    .unwrap()
}

/// A file of `bytes` bytes, unique to `tag`.
fn file(tag: &str, bytes: u64) -> PathBuf {
    let path = std::env::temp_dir().join(format!("layerfs-outcomes-{tag}-{}", std::process::id()));
    std::fs::write(&path, vec![7u8; bytes as usize]).unwrap();
    path
}

/// Uploads `path` on a thread of its own; a hang fails the test after 30 s.
fn upload(client: OpenDalDriver, path: PathBuf) -> Result<(), RemoteError> {
    let (done, result) = channel();
    thread::spawn(move || {
        let _ = done.send(client.upload_file("obj", &path, None, &Metadata::new()));
        let _ = std::fs::remove_file(&path);
    });
    result
        .recv_timeout(Duration::from_secs(30))
        .expect("the upload did not end within 30 s")
}

/// Raises its stop once `after` request-body bytes were written: the stop
/// lands right after a write, at a byte count the test chooses.
pub(crate) struct StopAfter {
    sent: AtomicU64,
    after: u64,
    stop: Stop,
}

impl Progress for StopAfter {
    fn begin(&self, _: &'static str, _: Option<u64>) {}
    fn add(&self, bytes: u64) {
        if self.sent.fetch_add(bytes, Ordering::SeqCst) + bytes >= self.after {
            self.stop.request();
        }
    }
    fn pieces(&self, _: u64, _: u64) {}
}

/// Runs `work` on this thread with a stop raised once `after` body bytes
/// were written.
pub(crate) fn stopping_after<T>(after: u64, work: impl FnOnce() -> T) -> T {
    let stop = Stop::new();
    let reports = Arc::new(StopAfter {
        sent: AtomicU64::new(0),
        after,
        stop: stop.clone(),
    });
    progress::observe_stoppable(reports, stop, work)
}

/// [`upload`] with a stop raised once `after` body bytes were written.
fn upload_stopped_after(
    client: OpenDalDriver,
    path: PathBuf,
    after: u64,
) -> Result<(), RemoteError> {
    let (done, result) = channel();
    thread::spawn(move || {
        let outcome = stopping_after(after, || {
            client.upload_file("obj", &path, None, &Metadata::new())
        });
        let _ = done.send(outcome);
        let _ = std::fs::remove_file(&path);
    });
    result
        .recv_timeout(Duration::from_secs(30))
        .expect("the upload did not end within 30 s")
}

const OK: Script = Script {
    part2: Act::Reply,
    complete: Act::Reply,
    abort: Act::Reply,
    put: Act::Reply,
};

#[test]
fn a_lost_completion_with_a_lost_abort_stays_uncertain() {
    let endpoint = server(Script {
        complete: Act::HangUp,
        abort: Act::HangUp,
        ..OK
    });
    let error = upload(
        client(&endpoint, Duration::from_secs(5), 5 * MIB),
        file("complete", 6 * MIB),
    )
    .unwrap_err();
    assert!(matches!(error, RemoteError::Uncertain(_)), "{error:?}");
}

#[test]
fn a_lost_part_with_a_lost_abort_is_uncertain() {
    let endpoint = server(Script {
        part2: Act::HangUp,
        abort: Act::HangUp,
        ..OK
    });
    let error = upload(
        client(&endpoint, Duration::from_secs(5), 5 * MIB),
        file("part", 11 * MIB),
    )
    .unwrap_err();
    assert!(matches!(&error, RemoteError::Uncertain(_)), "{error:?}");
}

#[test]
fn a_peer_taking_the_body_in_a_trickle_fails_the_request() {
    let endpoint = server(Script {
        put: Act::Trickle,
        ..OK
    });
    let started = Instant::now();
    let error = upload(
        client(&endpoint, Duration::from_millis(300), 64 * MIB),
        file("trickle", 32 * MIB),
    )
    .unwrap_err();
    assert!(matches!(error, RemoteError::Uncertain(_)), "{error:?}");
    assert!(started.elapsed() < Duration::from_secs(20));
}

#[test]
fn minio_objects_stop_where_one_multipart_upload_does() {
    let limits = s3::limits();
    assert_eq!(limits.max_file, MAX_PARTS * MAX_PART);
    // anything larger goes up as pieces, each within one upload
    assert_eq!(limits.pieces(limits.max_file), 0);
    assert!(limits.pieces(limits.max_file + 1) > 0);
}

#[test]
fn a_part_may_not_exceed_the_providers_request_limit() {
    let config = |part_size: u64| S3Config {
        endpoint: "http://127.0.0.1:9".to_owned(),
        bucket: "layerfs-test".to_owned(),
        prefix: String::new(),
        region: "auto".to_owned(),
        credentials: Credentials {
            access_key: "a".to_owned(),
            secret_key: "b".to_owned(),
        },
        connect_timeout: Duration::from_secs(5),
        io_timeout: Duration::from_secs(5),
        part_size,
        limits: r2::limits(),
    };
    let max = r2::limits().max_request;
    assert!(matches!(
        config(MAX_PART).connect(),
        Err(RemoteError::Invalid(_))
    ));
    config(max).connect().unwrap();
}

#[test]
fn an_http_denial_is_definite() {
    let endpoint = server(Script {
        put: Act::Deny,
        ..OK
    });
    let error = upload(
        client(&endpoint, Duration::from_secs(5), 64 * MIB),
        file("deny", 4096),
    )
    .unwrap_err();
    assert!(
        matches!(&error, RemoteError::Refused { status: 403, code } if code == "AccessDenied"),
        "{error:?}"
    );
}

#[test]
fn a_stop_after_a_part_sends_the_abort_and_answers_stopped() {
    let (endpoint, log) = server_logged(OK);
    let error = upload_stopped_after(
        client(&endpoint, Duration::from_secs(5), 5 * MIB),
        file("stop-part", 24 * MIB),
        16 * MIB,
    )
    .unwrap_err();
    assert_eq!(error, RemoteError::Stopped);
    let lines = log.lock().unwrap();
    assert!(
        lines.iter().any(|line| line.contains("partNumber=1")),
        "{lines:?}"
    );
    assert_eq!(
        lines
            .iter()
            .filter(|line| line.starts_with("DELETE "))
            .count(),
        1
    );
    assert!(lines.last().unwrap().contains("uploadId=u1"));
    assert!(!lines
        .iter()
        .any(|line| line.starts_with("POST ") && line.contains("uploadId")));
}

#[test]
fn stopping_with_buffered_bytes_never_publishes_the_object() {
    let (endpoint, log) = server_logged(OK);
    let outcome = upload_stopped_after(
        client(&endpoint, Duration::from_secs(5), 64 * MIB),
        file("stop-last", 8 * MIB),
        8 * MIB,
    );
    assert_eq!(outcome, Err(RemoteError::Stopped));
    assert!(log.lock().unwrap().is_empty());
}

#[test]
fn redirects_and_lost_puts_are_never_replayed() {
    for (tag, put) in [("redirect", Act::Redirect), ("lost", Act::HangUp)] {
        let (endpoint, log) = server_logged(Script { put, ..OK });
        let result = upload(
            client(&endpoint, Duration::from_secs(3), 5 * MIB),
            file(tag, 100),
        );
        assert!(
            matches!(result, Err(RemoteError::Uncertain(_))),
            "{result:?}"
        );
        assert_eq!(log.lock().unwrap().len(), 1);
    }
}
