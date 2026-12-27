//! The S3 API driver against a real MinIO: single PUT, ranged GET, HEAD,
//! DELETE, multipart above the part size, pieces, and a failed multipart
//! that is aborted and leaves no parts. Against an `https://` MinIO the same
//! tests run over TLS, except the ones that
//! inject faults through a plain-HTTP proxy, which say they were skipped.
//!
//! The service tests are ignored by default: start a MinIO with
//! `tests/minio_service.sh start NAME`, eval its exports, then run
//! `cargo test -p layerfs-store --test bucket minio -- --ignored`.
use layerfs_store::backup::bucket::pieces;
use layerfs_store::backup::bucket::{Driver, Limits, Metadata, RemoteError, Span};
use layerfs_store::backup::opendal::OpenDalDriver;
use layerfs_store::backup::providers::s3::{self, MinioSettings};
use layerfs_store::backup::providers::s3::{S3Config, MIN_PART};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use std::{fs, thread};

const MIB: u64 = 1024 * 1024;
static NEXT: AtomicU64 = AtomicU64::new(0);

fn unique(tag: &str) -> String {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!(
        "{tag}-{}-{}-{nonce}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

fn scratch(tag: &str) -> PathBuf {
    let path = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(unique(tag));
    fs::create_dir_all(&path).unwrap();
    path
}

fn bytes(n: u64, seed: u8) -> Vec<u8> {
    (0..n)
        .map(|i| (i as u8).wrapping_mul(131).wrapping_add(seed) ^ (i >> 13) as u8)
        .collect()
}

/// The service under test, in its own namespace: `tests/<unique>`, under
/// `LAYERFS_REMOTE_PREFIX` when that is set.
fn settings(tag: &str) -> MinioSettings {
    let mut settings =
        minio_from_env().expect("LAYERFS_REMOTE_* of a running MinIO (tests/minio_service.sh)");
    settings.prefix = match settings.prefix.as_str() {
        "" => format!("tests/{}", unique(tag)),
        base => format!("{base}/tests/{}", unique(tag)),
    };
    settings.part_size = MIN_PART;
    settings
}

fn client(settings: &MinioSettings) -> OpenDalDriver {
    s3::connect(settings).unwrap()
}

#[derive(Clone, Copy, PartialEq)]
enum Fault {
    /// Reply 403 to part 2 without forwarding it.
    RefusePart2,
    /// Forward part 2, then close without its reply.
    DropPart2Reply,
}

/// A one-request-per-connection proxy in front of MinIO that records each
/// request line and injects `fault`. It asks MinIO to close after each
/// reply (`connection: close`), which the client then honours. It reads plain HTTP, so an `https://`
/// MinIO has none: the caller says so and skips (these tests run against an
/// `http://` MinIO; `multipart_direct_round_trip` covers multipart over TLS).
fn proxy(upstream: &str, fault: Option<Fault>) -> Option<(String, Arc<Mutex<Vec<String>>>)> {
    let Some(upstream) = upstream.strip_prefix("http://") else {
        eprintln!("skipped: the fault proxy reads plain HTTP; {upstream} is not http://");
        return None;
    };
    let upstream = upstream.to_owned();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    thread::spawn(move || {
        for client in listener.incoming() {
            let Ok(client) = client else { return };
            let upstream = upstream.clone();
            let log = log.clone();
            thread::spawn(move || relay(client, &upstream, fault, &log));
        }
    });
    Some((endpoint, seen))
}

fn relay(client: TcpStream, upstream: &str, fault: Option<Fault>, log: &Mutex<Vec<String>>) {
    client
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    let mut reader = BufReader::new(client.try_clone().unwrap());
    let mut head = Vec::new();
    loop {
        let mut line = Vec::new();
        if reader.read_until(b'\n', &mut line).unwrap() == 0 {
            return;
        }
        let end = line == b"\r\n";
        head.extend(line);
        if end {
            break;
        }
    }
    let text = String::from_utf8(head.clone()).unwrap();
    let request = text.lines().next().unwrap().to_owned();
    let length: u64 = text
        .lines()
        .find_map(|l| l.strip_prefix("content-length: "))
        .map_or(0, |v| v.trim().parse().unwrap());
    let mut body = Vec::new();
    (&mut reader).take(length).read_to_end(&mut body).unwrap();
    log.lock().unwrap().push(request.clone());
    let part2 = request.starts_with("PUT ") && request.contains("partNumber=2&");
    let mut client = client;
    let refuse = match fault {
        Some(Fault::RefusePart2) => part2,
        _ => false,
    };
    if refuse {
        let xml = "<Error><Code>AccessDenied</Code></Error>";
        let reply = format!(
            "HTTP/1.1 403 Forbidden\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{xml}",
            xml.len()
        );
        client.write_all(reply.as_bytes()).unwrap();
        return;
    }
    let mut server = TcpStream::connect(upstream).unwrap();
    head.truncate(head.len() - 2);
    head.extend_from_slice(b"connection: close\r\n\r\n");
    server.write_all(&head).unwrap();
    server.write_all(&body).unwrap();
    let mut reply = Vec::new();
    server.read_to_end(&mut reply).unwrap();
    if part2 && fault == Some(Fault::DropPart2Reply) {
        let _ = client.shutdown(Shutdown::Both);
        return;
    }
    client.write_all(&reply).unwrap();
}

fn requests(seen: &Mutex<Vec<String>>) -> Vec<String> {
    seen.lock()
        .unwrap()
        .iter()
        .map(|line| {
            let (method, rest) = line.split_once(' ').unwrap();
            let query = rest
                .split(' ')
                .next()
                .unwrap()
                .split_once('?')
                .map(|(_, q)| q);
            let kind = match query {
                None => "object",
                Some("uploads=" | "uploads") => "create",
                Some(q) if q.starts_with("partNumber=") => {
                    return format!("{method} part {}", &q[11..q.find('&').unwrap()]);
                }
                Some(q) if q.starts_with("uploadId=") => "upload",
                Some(_) => "other",
            };
            format!("{method} {kind}")
        })
        .collect()
}

#[test]
fn config_refusals() {
    let config = |endpoint: &str| S3Config {
        endpoint: endpoint.to_owned(),
        bucket: "layerfs-test".to_owned(),
        prefix: String::new(),
        region: "us-east-1".to_owned(),
        credentials: layerfs_store::backup::bucket::Credentials {
            access_key: "a".to_owned(),
            secret_key: "b".to_owned(),
        },
        connect_timeout: Duration::from_secs(1),
        io_timeout: Duration::from_secs(1),
        part_size: MIN_PART,
        limits: s3::limits(),
    };
    assert!(config("https://example.com").connect().is_ok());
    assert!(matches!(
        config("ftp://example.com").connect(),
        Err(RemoteError::Invalid(_))
    ));
    // any reachable host: a container name, a host alias, IPv6, a trailing slash
    for endpoint in [
        "http://lfs_minio-1:9000",
        "http://host.docker.internal:9000/",
        "http://[::1]:9000",
        "http://[fd00::2]",
        "http://minio",
    ] {
        assert!(config(endpoint).connect().is_ok(), "{endpoint}");
    }
    for endpoint in [
        "http://",
        "http://h:0",
        "http://h:9000/path",
        "http://[::1",
        "http://a b",
    ] {
        assert!(config(endpoint).connect().is_err(), "{endpoint}");
    }
    let mut bad = config("http://127.0.0.1:9");
    bad.bucket = "No_Caps".to_owned();
    assert!(bad.connect().is_err());
    // nothing listens on port 9: refused before any byte is sent
    let client = config("http://127.0.0.1:9").connect().unwrap();
    assert!(matches!(client.stat("x"), Err(RemoteError::Unavailable(_))));
}

#[test]
#[ignore = "needs MinIO: tests/minio_service.sh"]
fn single_put_ranged_get_stat_delete() {
    let settings = settings("single");
    let remote = client(&settings);
    let root = scratch("single");
    let data = bytes(MIB + 17, 5);
    fs::write(root.join("file"), &data).unwrap();
    let metadata = Metadata::from([
        ("purpose".to_owned(), "single-put".to_owned()),
        ("layerfs-custom-id".to_owned(), "Store-123".to_owned()),
        ("another".to_owned(), "value".to_owned()),
    ]);
    remote
        .upload_file("store.sqlite", &root.join("file"), None, &metadata)
        .unwrap();
    let stat = remote.stat("store.sqlite").unwrap().unwrap();
    assert_eq!(stat.bytes, data.len() as u64);
    assert_eq!(stat.metadata, metadata);
    let mut whole = Vec::new();
    remote
        .download_file("store.sqlite", None, &mut whole)
        .unwrap();
    assert_eq!(whole, data);
    let mut part = Vec::new();
    let span = Span {
        offset: 1000,
        length: 70_000,
    };
    assert_eq!(
        remote
            .download_file("store.sqlite", Some(span), &mut part)
            .unwrap(),
        70_000
    );
    assert_eq!(part, &data[1000..71_000]);
    remote
        .upload_file("span", &root.join("file"), Some(span), &metadata)
        .unwrap();
    assert_eq!(remote.stat("span").unwrap().unwrap().metadata, metadata);
    let mut copy = Vec::new();
    remote.download_file("span", None, &mut copy).unwrap();
    assert_eq!(copy, part);
    remote.delete("span").unwrap();
    remote.delete("store.sqlite").unwrap();
    remote.delete("store.sqlite").unwrap();
    assert_eq!(remote.stat("store.sqlite").unwrap(), None);
    assert_eq!(
        remote.download_file("store.sqlite", None, &mut Vec::new()),
        Err(RemoteError::Missing)
    );
}

#[test]
#[ignore = "needs MinIO: tests/minio_service.sh"]
fn multipart_above_the_part_size() {
    let mut settings = settings("multipart");
    let Some((endpoint, seen)) = proxy(&settings.endpoint, None) else {
        return;
    };
    settings.endpoint = endpoint;
    let remote = client(&settings);
    let root = scratch("multipart");
    let data = bytes(2 * MIN_PART + 3 * MIB + 3, 11);
    fs::write(root.join("file"), &data).unwrap();
    let sent = pieces::upload(
        &remote,
        "store.sqlite",
        &root.join("file"),
        &Metadata::new(),
    )
    .unwrap();
    assert_eq!(sent.pieces, 0);
    // exactly these (#1241): each part once, then the stat of piece 0 that
    // clears pieces an older copy left (`remove_pieces_from`)
    assert_eq!(
        requests(&seen),
        [
            "POST create",
            "PUT part 1",
            "PUT part 2",
            "PUT part 3",
            "POST upload",
            "HEAD object"
        ]
    );
    assert_eq!(
        remote.stat("store.sqlite").unwrap().unwrap().bytes,
        data.len() as u64
    );
    let before = requests(&seen).len();
    let mut out = fs::File::create(root.join("down")).unwrap();
    let got = pieces::download(&remote, "store.sqlite", &mut out).unwrap();
    assert_eq!(got.sha256, sent.sha256);
    assert_eq!(fs::read(root.join("down")).unwrap(), data);
    // the download: its stat, then the object, nothing written (#1241)
    assert_eq!(requests(&seen)[before..], ["HEAD object", "GET object"]);
}

/// Multipart straight to the service, over whichever scheme it serves
/// (`https://` with the `tls` feature): three parts, nothing left pending,
/// and the same bytes back.
#[test]
#[ignore = "needs MinIO: tests/minio_service.sh"]
fn multipart_direct_round_trip() {
    let remote = client(&settings("direct"));
    let root = scratch("direct");
    let data = bytes(2 * MIN_PART + 3 * MIB + 3, 17);
    fs::write(root.join("file"), &data).unwrap();
    let sent = pieces::upload(
        &remote,
        "store.sqlite",
        &root.join("file"),
        &Metadata::new(),
    )
    .unwrap();
    assert_eq!(sent.pieces, 0);
    assert_eq!(
        remote.stat("store.sqlite").unwrap().unwrap().bytes,
        data.len() as u64
    );
    let mut out = fs::File::create(root.join("down")).unwrap();
    let got = pieces::download(&remote, "store.sqlite", &mut out).unwrap();
    assert_eq!(got.sha256, sent.sha256);
    assert_eq!(fs::read(root.join("down")).unwrap(), data);
}

fn failed_multipart(fault: Fault) {
    let mut settings = settings("abort");
    let Some((endpoint, seen)) = proxy(&settings.endpoint, Some(fault)) else {
        return;
    };
    settings.endpoint = endpoint;
    let remote = client(&settings);
    let root = scratch("abort");
    fs::write(root.join("file"), bytes(3 * MIN_PART, 2)).unwrap();
    let error = remote
        .upload_file("store.sqlite", &root.join("file"), None, &Metadata::new())
        .unwrap_err();
    let sent = requests(&seen);
    match fault {
        Fault::RefusePart2 => assert_eq!(
            error,
            RemoteError::Refused {
                status: 403,
                code: "AccessDenied".to_owned()
            }
        ),
        Fault::DropPart2Reply => assert!(matches!(error, RemoteError::Uncertain(_)), "{error}"),
    }
    // exactly these (#1241): part 2 once, never again, then one abort
    assert_eq!(
        sent,
        ["POST create", "PUT part 1", "PUT part 2", "DELETE upload"]
    );
    assert_eq!(remote.stat("store.sqlite").unwrap(), None);
}

#[test]
#[ignore = "needs MinIO: tests/minio_service.sh"]
fn refused_part_aborts_and_leaves_no_parts() {
    failed_multipart(Fault::RefusePart2);
}

#[test]
#[ignore = "needs MinIO: tests/minio_service.sh"]
fn lost_part_reply_is_uncertain_not_resent_and_aborted() {
    failed_multipart(Fault::DropPart2Reply);
}

#[test]
#[ignore = "needs MinIO: tests/minio_service.sh"]
fn file_over_max_goes_up_as_pieces() {
    let settings = settings("pieces");
    let mut config = settings.config();
    config.limits = Limits {
        max_file: 8 * MIB,
        max_request: 8 * MIB,
        piece_size: 6 * MIB,
    };
    config.part_size = 8 * MIB;
    let remote = config.connect().unwrap();
    let root = scratch("pieces");
    let data = bytes(13 * MIB, 4);
    fs::write(root.join("file"), &data).unwrap();
    let sent = pieces::upload(
        &remote,
        "store.sqlite",
        &root.join("file"),
        &Metadata::new(),
    )
    .unwrap();
    assert_eq!(sent.pieces, 3);
    let mut out = fs::File::create(root.join("down")).unwrap();
    let got = pieces::download(&remote, "store.sqlite", &mut out).unwrap();
    assert_eq!(
        (got.bytes, got.pieces, got.sha256),
        (13 * MIB, 3, sent.sha256)
    );
    assert_eq!(fs::read(root.join("down")).unwrap(), data);
    remote.delete("store.sqlite").unwrap();
    for index in 0..3 {
        remote
            .delete(&pieces::piece_name("store.sqlite", index))
            .unwrap();
    }
    assert_eq!(
        remote.stat(&pieces::piece_name("store.sqlite", 0)).unwrap(),
        None
    );
}

#[test]
#[ignore = "needs MinIO: tests/minio_service.sh"]
fn listing_and_last_modified() {
    let settings = settings("listing");
    let remote = client(&settings);
    let root = scratch("listing");
    fs::write(root.join("file"), bytes(3000, 2)).unwrap();
    let before = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    for name in ["a/store.sqlite", "b/store.sqlite", "b/note"] {
        pieces::upload(&remote, name, &root.join("file"), &Metadata::new()).unwrap();
    }
    let stat = remote.stat("a/store.sqlite").unwrap().unwrap();
    assert_eq!(stat.metadata[pieces::BYTES], "3000");
    // second resolution, on the server's clock
    let modified = stat.modified.expect("Last-Modified");
    assert!(modified + 60_000 > before && modified < before + 60_000);
    let listed = remote.list("").unwrap();
    let names: Vec<_> = listed.iter().map(|l| l.name.as_str()).collect();
    assert_eq!(names, ["a/store.sqlite", "b/note", "b/store.sqlite"]);
    assert!(listed
        .iter()
        .all(|l| l.bytes == 3000 && l.metadata.is_none() && l.modified.is_some()));
    let b: Vec<_> = remote
        .list("b/")
        .unwrap()
        .into_iter()
        .map(|l| l.name)
        .collect();
    assert_eq!(b, ["b/note", "b/store.sqlite"]);
    assert!(remote.list("c/").unwrap().is_empty());
    let partial = remote.list("b/st").unwrap();
    assert_eq!(partial.len(), 1);
    assert_eq!(partial[0].name, "b/store.sqlite");
}

/// The MinIO that tests/minio_service.sh started, from its `LAYERFS_REMOTE_*`
/// exports (a test's input; the product reads no such setting since #533
/// step 17).
fn minio_from_env() -> Option<MinioSettings> {
    let read = |name: &str| std::env::var(format!("LAYERFS_REMOTE_{name}")).ok();
    Some(MinioSettings {
        endpoint: read("ENDPOINT")?,
        bucket: read("BUCKET")?,
        prefix: read("PREFIX").unwrap_or_default(),
        region: read("REGION").unwrap_or_else(|| "us-east-1".to_owned()),
        credentials: layerfs_store::backup::bucket::Credentials {
            access_key: read("ACCESS_KEY")?,
            secret_key: read("SECRET_KEY")?,
        },
        part_size: read("PART_SIZE")
            .and_then(|t| t.parse().ok())
            .unwrap_or(layerfs_store::backup::providers::s3::DEFAULT_PART_SIZE),
    })
}
