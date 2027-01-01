//! #1956: ordered piece-size lookup in `list_stores` past `MAX_LIST_STATS`,
//! boundary request counts (1, 64, 65), prefix-collision isolation, and
//! `layerfs-bytes` metadata precedence.
use layerfs_store::backup::bucket::pieces;
use layerfs_store::backup::bucket::Credentials;
use layerfs_store::backup::copy::list::{list_stores, MAX_LIST_STATS};
use layerfs_store::backup::providers::s3;
use layerfs_store::backup::s3_api::{S3Client, S3Config};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

#[derive(Clone)]
struct Fixture {
    objects: Vec<(String, u64)>,
    head_meta: BTreeMap<String, BTreeMap<String, String>>,
    requests: Arc<Mutex<Vec<String>>>,
}

fn start_s3(
    mut objects: Vec<(String, u64)>,
    head_meta: BTreeMap<String, BTreeMap<String, String>>,
) -> (String, Arc<Mutex<Vec<String>>>) {
    objects.sort_by(|a, b| a.0.cmp(&b.0));
    start_s3_raw(objects, head_meta)
}

fn start_s3_raw(
    objects: Vec<(String, u64)>,
    head_meta: BTreeMap<String, BTreeMap<String, String>>,
) -> (String, Arc<Mutex<Vec<String>>>) {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let fixture = Fixture {
        objects,
        head_meta,
        requests: Arc::clone(&requests),
    };
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { return };
            let f = fixture.clone();
            thread::spawn(move || serve(stream, f));
        }
    });
    (endpoint, requests)
}

fn serve(stream: TcpStream, f: Fixture) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut out = stream;
    loop {
        let mut first = String::new();
        if reader.read_line(&mut first).unwrap_or(0) == 0 {
            return;
        }
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                break;
            }
        }
        let line = first.trim().to_owned();
        f.requests.lock().unwrap().push(line.clone());
        if line.starts_with("GET ") {
            let mut xml = String::from("<ListBucketResult><IsTruncated>false</IsTruncated>");
            for (k, sz) in &f.objects {
                xml.push_str(&format!(
                    "<Contents><Key>{k}</Key><Size>{sz}</Size></Contents>"
                ));
            }
            xml.push_str("</ListBucketResult>");
            let reply = format!(
                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n{xml}",
                xml.len()
            );
            if out.write_all(reply.as_bytes()).is_err() {
                return;
            }
        } else if line.starts_with("HEAD ") {
            let target = line.split_whitespace().nth(1).unwrap_or("");
            let key = target.trim_start_matches("/bucket/");
            let mut headers = String::new();
            if let Some(meta) = f.head_meta.get(key) {
                for (k, v) in meta {
                    headers.push_str(&format!("x-amz-meta-{k}: {v}\r\n"));
                }
            }
            let reply = format!("HTTP/1.1 200 OK\r\ncontent-length: 128\r\n{headers}\r\n");
            if out.write_all(reply.as_bytes()).is_err() {
                return;
            }
        } else {
            return;
        }
    }
}

fn client(endpoint: &str) -> S3Client {
    S3Client::new(S3Config {
        endpoint: endpoint.to_owned(),
        bucket: "bucket".to_owned(),
        prefix: String::new(),
        region: "us-east-1".to_owned(),
        credentials: Credentials {
            access_key: "a".to_owned(),
            secret_key: "b".to_owned(),
        },
        connect_timeout: Duration::from_secs(5),
        io_timeout: Duration::from_secs(5),
        part_size: 8 * 1024 * 1024,
        limits: s3::limits(),
    })
    .unwrap()
}

#[test]
fn list_stores_beyond_stat_limit_sums_only_matching_pieces() {
    let mut objects = vec![
        ("notes.txt".to_owned(), 999),
        ("c00/extra.bin".to_owned(), 777),
    ];
    for i in 0..70u64 {
        let base = format!("c{i:02}/store.sqlite");
        objects.push((base.clone(), 128));
        objects.push((format!("{base}.piece-000000"), 1000 + i));
        objects.push((format!("{base}.piece-000001"), 2000 + i));
    }
    let (endpoint, reqs) = start_s3(objects, BTreeMap::new());
    let listed = list_stores(&client(&endpoint)).unwrap();
    assert_eq!(listed.len(), 70);
    for (i, copy) in listed.iter().enumerate() {
        let idx = i as u64;
        assert_eq!(copy.file, format!("c{idx:02}"));
        assert_eq!(copy.bytes, 3000 + 2 * idx);
        assert_eq!(copy.sha256, None);
        assert_eq!(copy.heads, None);
    }
    let log = reqs.lock().unwrap();
    assert_eq!(log.len(), 1 + MAX_LIST_STATS);
    assert_eq!(log.iter().filter(|r| r.starts_with("GET ")).count(), 1);
    assert_eq!(
        log.iter().filter(|r| r.starts_with("HEAD ")).count(),
        MAX_LIST_STATS
    );
}

#[test]
fn list_stores_stat_boundaries_1_64_65() {
    for (count, expected_reqs) in [(1usize, 2usize), (64, 65), (65, 65)] {
        let mut objects = Vec::new();
        for i in 0..count {
            let base = format!("s{i:03}/store.sqlite");
            objects.push((base.clone(), 64));
            objects.push((format!("{base}.piece-000000"), 500));
        }
        let (endpoint, reqs) = start_s3(objects, BTreeMap::new());
        let listed = list_stores(&client(&endpoint)).unwrap();
        assert_eq!(listed.len(), count);
        assert!(listed.iter().all(|c| c.bytes == 500));
        assert_eq!(reqs.lock().unwrap().len(), expected_reqs);
    }
}

#[test]
fn list_stores_isolates_prefix_collisions_and_honors_layerfs_bytes() {
    let objects = vec![
        ("a/store.sqlite".to_owned(), 100),
        ("a/store.sqlite-other".to_owned(), 777),
        ("a/store.sqlite.piece-000000".to_owned(), 500),
        ("a/store.sqlite.piece-000001".to_owned(), 600),
        ("ab/store.sqlite".to_owned(), 100),
        ("ab/store.sqlite.piece-000000".to_owned(), 9000),
        ("meta/store.sqlite".to_owned(), 100),
        ("meta/store.sqlite.piece-000000".to_owned(), 9999),
    ];
    let mut head_meta = BTreeMap::new();
    head_meta.insert(
        "meta/store.sqlite".to_owned(),
        BTreeMap::from([(pieces::BYTES.to_owned(), "4242".to_owned())]),
    );
    let (endpoint, _) = start_s3(objects, head_meta);
    let listed = list_stores(&client(&endpoint)).unwrap();
    let got: Vec<_> = listed.iter().map(|c| (c.file.as_str(), c.bytes)).collect();
    assert_eq!(got, [("a", 1100), ("ab", 9000), ("meta", 4242)]);
}

#[test]
fn list_stores_handles_empty_pieceless_near_collision_and_unsorted_s3() {
    let (empty_ep, _) = start_s3_raw(Vec::new(), BTreeMap::new());
    assert!(list_stores(&client(&empty_ep)).unwrap().is_empty());

    let objects = vec![
        ("z/store.sqlite".to_owned(), 222),
        ("a/store.sqlite.piece0".to_owned(), 888),
        ("a/store.sqlite.piece-000001".to_owned(), 600),
        ("a/store.sqlite".to_owned(), 100),
        ("a/store.sqlite.piece-000000".to_owned(), 500),
    ];
    let (endpoint, _) = start_s3_raw(objects, BTreeMap::new());
    let listed = list_stores(&client(&endpoint)).unwrap();
    let got: Vec<_> = listed.iter().map(|c| (c.file.as_str(), c.bytes)).collect();
    assert_eq!(got, [("a", 1100), ("z", 222)]);
}
