//! Upload outcomes and limits (layerfs-project #4, #6) against a local fake
//! server: a multipart completion whose reply is lost, with its abort lost
//! too, stays `Uncertain` (the object may have been replaced); a lost part
//! with a lost abort is `PartsLeft` (it was not); a peer that takes the body
//! in a trickle fails the request instead of holding it; MinIO's largest
//! object is what one multipart upload carries, and a part may not exceed
//! the provider's request limit; a 403 sent before the server stops
//! reading the body is that refusal, not an uncertain outcome. A stop
//! (layerfs-project#224 A1) between parts still sends the abort and answers
//! `Stopped`; a stop after a request's last body byte does not hide it.
use layerfs_home::reply::events::Stop;
use layerfs_store::backup::bucket::progress::{self, Progress};
use layerfs_store::backup::s3_api::{part_size, S3Client, S3Config, MAX_PART, MAX_PARTS};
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
    /// Answers 403 after the head, then closes without reading the body.
    Deny,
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
            // closing with the body unread resets the client's send
            drop(reader);
            drop(out);
            return;
        }
        if act == Act::Trickle {
            let mut piece = [0u8; 1024];
            while reader.read(&mut piece).unwrap_or(0) > 0 {
                thread::sleep(Duration::from_millis(20));
            }
            return;
        }
        if std::io::copy(&mut (&mut reader).take(length), &mut std::io::sink()).ok() != Some(length)
        {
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

fn client(endpoint: &str, io_timeout: Duration, part_size: u64) -> S3Client {
    S3Client::new(S3Config {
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
    })
    .unwrap()
}

/// A file of `bytes` bytes, unique to `tag`.
fn file(tag: &str, bytes: u64) -> PathBuf {
    let path = std::env::temp_dir().join(format!("layerfs-outcomes-{tag}-{}", std::process::id()));
    std::fs::write(&path, vec![7u8; bytes as usize]).unwrap();
    path
}

/// Uploads `path` on a thread of its own; a hang fails the test after 30 s.
fn upload(client: S3Client, path: PathBuf) -> Result<(), RemoteError> {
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
fn upload_stopped_after(client: S3Client, path: PathBuf, after: u64) -> Result<(), RemoteError> {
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
    let RemoteError::Uncertain(why) = &error else {
        panic!("{error:?}");
    };
    assert!(why.contains("abort of multipart upload u1 failed"), "{why}");
}

#[test]
fn a_lost_part_with_a_lost_abort_leaves_parts_but_no_object() {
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
    assert!(
        matches!(&error, RemoteError::PartsLeft { upload, .. } if upload == "u1"),
        "{error:?}"
    );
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
    let RemoteError::Uncertain(why) = &error else {
        panic!("{error:?}");
    };
    assert!(why.contains("send stalled"), "{why}");
    assert!(started.elapsed() < Duration::from_secs(20));
}

#[test]
fn minio_objects_stop_where_one_multipart_upload_does() {
    let limits = s3::limits();
    assert_eq!(limits.max_file, MAX_PARTS * MAX_PART);
    assert!(part_size(limits.max_file, s3::DEFAULT_PART_SIZE).is_ok());
    assert!(part_size(limits.max_file + 1, s3::DEFAULT_PART_SIZE).is_err());
    // anything larger goes up as pieces, each within one upload
    assert_eq!(limits.pieces(limits.max_file), 0);
    assert!(limits.pieces(limits.max_file + 1) > 0);
    assert!(part_size(limits.piece_size, s3::DEFAULT_PART_SIZE).is_ok());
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
    let refused = config(MAX_PART).validate().unwrap_err();
    assert!(
        matches!(&refused, RemoteError::Invalid(why) if why.contains("request limit")),
        "{refused:?}"
    );
    config(max).validate().unwrap();
}

#[test]
fn a_refusal_sent_before_the_body_is_read_is_definite() {
    let endpoint = server(Script {
        put: Act::Deny,
        ..OK
    });
    let error = upload(
        client(&endpoint, Duration::from_secs(5), 64 * MIB),
        file("deny", 32 * MIB),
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
    // 16 MiB in 5 MiB parts; the stop lands as part 1's last byte is written
    let error = upload_stopped_after(
        client(&endpoint, Duration::from_secs(5), 5 * MIB),
        file("stop-part", 16 * MIB),
        5 * MIB,
    )
    .unwrap_err();
    assert!(matches!(error, RemoteError::Stopped), "{error:?}");
    let lines = log.lock().unwrap().clone();
    // exactly these (#1241): the create, part 1, then one abort; no part 2,
    // no completion, nothing after the abort
    let sent: Vec<String> = lines
        .iter()
        .map(|line| {
            let mut words = line.split(' ');
            let method = words.next().unwrap_or_default();
            let query = words
                .next()
                .and_then(|target| target.split_once('?'))
                .map_or("", |(_, query)| query);
            format!("{method} {}", query.split('=').next().unwrap_or_default())
        })
        .collect();
    assert_eq!(
        sent,
        ["POST uploads", "PUT partNumber", "DELETE uploadId"],
        "{lines:?}"
    );
}

#[test]
fn a_stop_after_the_last_body_byte_does_not_hide_the_upload() {
    let (endpoint, log) = server_logged(OK);
    // one PUT of exactly 8 MiB; the stop lands after its last write, when
    // the server holds the whole body and stores the object
    let outcome = upload_stopped_after(
        client(&endpoint, Duration::from_secs(5), 64 * MIB),
        file("stop-last", 8 * MIB),
        8 * MIB,
    );
    assert!(outcome.is_ok(), "{outcome:?}");
    let lines = log.lock().unwrap().clone();
    assert_eq!(
        lines.iter().filter(|line| line.starts_with("PUT ")).count(),
        1,
        "{lines:?}"
    );
}

/// A same-size edit after the first outgoing buffer. On the pieces path the
/// edit lands in a later piece, and on multipart in a later part.
pub(crate) fn change_tail<T>(path: &std::path::Path, work: impl FnOnce() -> T) -> T {
    use std::sync::atomic::AtomicBool;
    struct Change {
        path: PathBuf,
        upload: AtomicBool,
    }
    impl Progress for Change {
        fn begin(&self, phase: &'static str, _: Option<u64>) {
            self.upload.store(phase == "upload", Ordering::SeqCst);
        }
        fn add(&self, _: u64) {
            use std::io::{Seek, SeekFrom};
            if self.upload.swap(false, Ordering::SeqCst) {
                let mut out = std::fs::OpenOptions::new()
                    .write(true)
                    .open(&self.path)
                    .unwrap();
                out.seek(SeekFrom::End(-1)).unwrap();
                out.write_all(b"X").unwrap();
            }
        }
        fn pieces(&self, _: u64, _: u64) {}
    }
    progress::observe(
        Arc::new(Change {
            path: path.to_owned(),
            upload: AtomicBool::new(false),
        }),
        work,
    )
}

#[test]
fn changed_body_never_completes_a_put_or_multipart_upload() {
    use layerfs_store::backup::bucket::pieces;
    for (tag, size) in [("put-change", MIB), ("part-change", 6 * MIB)] {
        let path = file(tag, size);
        let (endpoint, log) = server_logged(OK);
        let driver = client(&endpoint, Duration::from_secs(5), 5 * MIB);
        let error = change_tail(&path, || {
            pieces::upload(&driver, "store", &path, &Metadata::new())
        })
        .unwrap_err();
        assert!(matches!(error, RemoteError::Integrity(_)), "{error:?}");
        let requests = log.lock().unwrap();
        if size > 5 * MIB {
            assert_eq!(
                requests.iter().filter(|r| r.starts_with("DELETE ")).count(),
                1,
                "{requests:?}"
            );
            assert!(
                !requests
                    .iter()
                    .any(|r| r.starts_with("POST ") && r.contains("uploadId")),
                "{requests:?}"
            );
            assert!(requests.iter().any(|r| r.contains("partNumber=1")));
        }
        std::fs::remove_file(path).unwrap();
    }
}
