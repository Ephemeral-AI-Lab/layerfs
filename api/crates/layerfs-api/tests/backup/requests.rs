//! How many requests each bucket call sends (#1241). A recording proxy in
//! front of MinIO sees every request of `backup.connect`, `backup.create`,
//! `backup.list`, `backup.restore` and a create refused at `check`, and each
//! call must send exactly its list. A bucket bill counts requests
//! (Cloudflare R2 bills each write, list and read), so a change that sends
//! more fails here and changes the list in the same pull request, where
//! review sees it. The driver's requests are counted exactly in
//! layerfs-store's tests: a multipart upload and its download, and a
//! refused part (sent once, then one abort) in tests/bucket/minio.rs; a
//! stop between parts (one abort, nothing after) in tests/bucket/outcomes.rs.
//! Needs the LAYERFS_REMOTE_*
//! variables tests/minio_service.sh prints, for an `http://` MinIO;
//! without them it says NOT_RUN and passes. On Linux the restore runs only
//! as uid 0, the daemons' user (it says NOT_RUN for that part otherwise).
use layerfs_api::home;
use layerfs_protocol::sdk::SdkValue;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

/// The request lines the proxy saw, in order.
type Seen = Arc<Mutex<Vec<String>>>;

fn tempdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("layerfs-requests-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn t(s: &str) -> SdkValue {
    SdkValue::text(s)
}

fn call(home: &Path, name: &str, args: &[(&str, SdkValue)]) -> Result<SdkValue, (String, String)> {
    let args = SdkValue::Map(
        args.iter()
            .map(|(n, v)| ((*n).to_owned(), v.clone()))
            .collect(),
    );
    layerfs_api::call(Some(crate::root::root_of(home)), name, args, &mut |_| {})
        .map_err(|r| (r.code, r.message))
}

fn ok(home: &Path, name: &str, args: &[(&str, SdkValue)]) -> SdkValue {
    call(home, name, args).unwrap_or_else(|e| panic!("{name}: {e:?}"))
}

/// `backup.connect(name, url)` with the key minio_service.sh made.
fn connect(home: &Path, name: &str, url: &str) {
    let read = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("{name} unset"));
    ok(
        home,
        "backup.connect",
        &[
            ("name", t(name)),
            ("url", t(url)),
            ("access_key", t(&read("LAYERFS_REMOTE_ACCESS_KEY"))),
            ("secret_key", t(&read("LAYERFS_REMOTE_SECRET_KEY"))),
        ],
    );
}

/// A one-request-per-connection proxy in front of the `http://` MinIO at
/// `upstream` that records each request line, as tests/bucket/minio.rs of
/// layerfs-store does; it asks MinIO to close after each reply. `None` for
/// an `https://` MinIO, which it cannot read.
fn proxy(upstream: &str) -> Option<(String, Seen)> {
    let upstream = upstream
        .strip_prefix("http://")?
        .trim_end_matches('/')
        .to_owned();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let seen: Seen = Arc::default();
    let log = seen.clone();
    thread::spawn(move || {
        for client in listener.incoming() {
            let Ok(client) = client else { return };
            let (upstream, log) = (upstream.clone(), log.clone());
            thread::spawn(move || relay(client, &upstream, &log));
        }
    });
    Some((endpoint, seen))
}

fn relay(client: TcpStream, upstream: &str, log: &Mutex<Vec<String>>) {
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
    let length: u64 = text
        .lines()
        .find_map(|l| {
            let (name, value) = l.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse().unwrap())
        })
        .unwrap_or(0);
    let mut body = Vec::new();
    (&mut reader).take(length).read_to_end(&mut body).unwrap();
    log.lock()
        .unwrap()
        .push(text.lines().next().unwrap().to_owned());
    let mut server = TcpStream::connect(upstream).unwrap();
    server
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    head.truncate(head.len() - 2);
    head.extend_from_slice(b"connection: close\r\n\r\n");
    server.write_all(&head).unwrap();
    server.write_all(&body).unwrap();
    let mut reply = Vec::new();
    server.read_to_end(&mut reply).unwrap();
    let mut client = client;
    client.write_all(&reply).unwrap();
}

/// The requests seen since the last take, each as `<method> <kind>`
/// (`object`, `list`, `create`, `part`, `upload` or `other`), and the log
/// emptied for the next call.
fn take(seen: &Seen) -> Vec<String> {
    let lines = std::mem::take(&mut *seen.lock().unwrap());
    lines
        .iter()
        .map(|line| {
            let (method, rest) = line.split_once(' ').unwrap();
            let target = rest.split(' ').next().unwrap();
            let kind = match target.split_once('?').map(|(_, query)| query) {
                None => "object",
                Some(query) if query.split('&').any(|p| p == "list-type=2") => "list",
                Some("uploads" | "uploads=") => "create",
                Some(query) if query.starts_with("partNumber=") => "part",
                Some(query) if query.starts_with("uploadId=") => "upload",
                Some(_) => "other",
            };
            format!("{method} {kind}")
        })
        .collect()
}

/// Whether this process may install a restored Store: on Linux only the
/// daemons' user (uid 0) may; elsewhere anyone.
fn may_restore() -> bool {
    #[cfg(target_os = "linux")]
    {
        nix::unistd::geteuid().is_root()
    }
    #[cfg(not(target_os = "linux"))]
    {
        true
    }
}

#[test]
fn each_bucket_call_sends_its_requests() {
    let (Ok(endpoint), Ok(bucket)) = (
        std::env::var("LAYERFS_REMOTE_ENDPOINT"),
        std::env::var("LAYERFS_REMOTE_BUCKET"),
    ) else {
        eprintln!("NOT_RUN: LAYERFS_REMOTE_ENDPOINT / LAYERFS_REMOTE_BUCKET unset");
        return;
    };
    let Some((proxied, seen)) = proxy(&endpoint) else {
        eprintln!("NOT_RUN: the counting proxy reads plain HTTP; {endpoint} is not http://");
        return;
    };
    let home = tempdir("home");
    home::open(&home).unwrap();
    let folder = tempdir("folder");
    std::fs::write(folder.join("README.md"), "counted\n").unwrap();
    ok(&home, "store.create", &[("name", t("shop"))]);
    ok(
        &home,
        "project.init",
        &[
            ("project", t("shop/api")),
            ("folder", t(&folder.display().to_string())),
        ],
    );
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let url = format!("{proxied}/{bucket}/lfs1241-{stamp}");
    let mut counted = Vec::new();

    connect(&home, "b1", &url);
    counted.push(("backup.connect", take(&seen)));
    let shop = [("store", t("shop")), ("bucket", t("b1"))];
    ok(&home, "backup.create", &shop);
    counted.push(("backup.create", take(&seen)));
    ok(&home, "backup.list", &[("bucket", t("b1"))]);
    counted.push(("backup.list", take(&seen)));
    if may_restore() {
        ok(
            &home,
            "backup.restore",
            &[
                ("bucket", t("b1")),
                ("file", t("shop")),
                ("store", t("copy")),
            ],
        );
        counted.push(("backup.restore", take(&seen)));
    } else {
        eprintln!("NOT_RUN: backup.restore on Linux needs uid 0");
    }
    // another home's create of the same file is refused at `check`
    let other = tempdir("other");
    home::open(&other).unwrap();
    ok(&other, "store.create", &[("name", t("shop"))]);
    connect(&other, "b1", &url);
    counted.push(("backup.connect, one copy in the bucket", take(&seen)));
    let refused = call(&other, "backup.create", &shop).unwrap_err();
    assert_eq!(refused.0, "Exists", "{refused:?}");
    counted.push(("refused backup.create", take(&seen)));

    // where each request comes from, for a Store smaller than the part size
    let want: [(&str, &[&str]); 6] = [
        // the listing of every object under the prefix, pieces included,
        // then one stat per Store file (`*/store.sqlite`) in it, at most
        // MAX_LIST_STATS (bucket/connect.rs, copy/list.rs `list_stores`):
        // an empty prefix, then one holding `shop`
        ("backup.connect", &["GET list"]),
        (
            "backup.connect, one copy in the bucket",
            &["GET list", "HEAD object"],
        ),
        // `check` before the snapshot and again after it (jobs/create.rs),
        // one PUT (s3_api/client.rs), then the stat of piece 0 that clears
        // pieces an older copy left (`remove_pieces_from`, bucket/pieces.rs)
        (
            "backup.create",
            &["HEAD object", "HEAD object", "PUT object", "HEAD object"],
        ),
        // the same `list_stores`: one listing page per 1000 keys, then one
        // stat per Store file, at most MAX_LIST_STATS (jobs/list.rs); this
        // bucket holds one
        ("backup.list", &["GET list", "HEAD object"]),
        // the copy's binding (copy/load.rs), the download's own stat and
        // one GET (bucket/pieces.rs `download`)
        (
            "backup.restore",
            &["HEAD object", "HEAD object", "GET object"],
        ),
        // `check` refuses another home's copy: one stat, nothing written
        ("refused backup.create", &["HEAD object"]),
    ];
    for (name, got) in &counted {
        let (_, expected) = want.iter().find(|(n, _)| n == name).unwrap();
        assert_eq!(
            got, expected,
            "{name} sent {got:?}; every call: {counted:?}"
        );
    }
    for dir in [home, folder, other] {
        let _ = std::fs::remove_dir_all(dir);
    }
}
