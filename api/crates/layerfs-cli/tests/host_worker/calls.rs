#![cfg(all(feature = "machine", any(target_os = "macos", target_os = "linux")))]

#[path = "../support/mod.rs"]
mod common;
use crate::fixture;

use common::{broken_pipe, failing_sinks, finish, layerfs, run, run_with_stdin, text};
use fixture::Fixture;
use layerfs_api::{home::paths, json, worker};
use layerfs_protocol::sdk::SdkValue;
use std::io::{self, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

fn t(value: &str) -> SdkValue {
    SdkValue::text(value)
}

fn prepare(home: &Path) {
    layerfs_api::call(
        Some(crate::root::made(home)),
        "home.init",
        SdkValue::map([]),
        &mut |_| {},
    )
    .unwrap();
    let source = home.join("source");
    std::fs::create_dir_all(source.join("docs")).unwrap();
    std::fs::write(source.join("docs/a.txt"), "one\ntwo\n").unwrap();
    std::fs::write(source.join("docs/b.txt"), "three\n").unwrap();
    std::fs::write(source.join("docs/raw"), b"x\0x").unwrap();
    std::fs::create_dir(source.join("docs/empty")).unwrap();
    layerfs_api::call(
        Some(crate::root::root_of(home)),
        "store.create",
        SdkValue::map([("name", t("shop"))]),
        &mut |_| {},
    )
    .unwrap();
    layerfs_api::call(
        Some(crate::root::root_of(home)),
        "project.init",
        SdkValue::map([
            ("project", t("shop/api")),
            ("folder", t(source.to_str().unwrap())),
        ]),
        &mut |_| {},
    )
    .unwrap();
}

fn lines(file: &Path) -> Vec<SdkValue> {
    std::fs::read_to_string(file)
        .unwrap_or_default()
        .lines()
        .map(|line| json::parse(line).unwrap())
        .collect()
}

fn read_cli(home: &Path, words: &[&str]) -> SdkValue {
    let mut command = layerfs(home, words);
    command
        .env("LAYERFS_LOGS", "1")
        .env("LAYERFS_LOGS_TAG", "native-route")
        .env("LAYERFS_TRACE", home.join("route.jsonl"))
        .env("LAYERFS_TRACE_STEP", "1");
    let out = run(&mut command);
    assert!(out.status.success(), "{}", text(&out.stderr));
    json::parse(&text(&out.stdout)).unwrap()
}

/// The first CLI call on a home with no worker runs direct and starts the
/// worker in the background (#833); waits until that worker answers, so the
/// calls after it reach it.
fn warm(home: &Fixture) {
    let path = &home.paths.home;
    let trace = path.join("warm.jsonl");
    let mut command = layerfs(path, &["file", "stat", "shop/api", "main", "/docs/a.txt"]);
    command.env("LAYERFS_TRACE", &trace);
    let out = run(&mut command);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let routes: Vec<_> = lines(&trace)
        .into_iter()
        .filter(|line| line.get_text("event") == Some("worker.route"))
        .collect();
    assert_eq!(routes.len(), 1, "{routes:?}");
    assert_eq!(routes[0].get_text("reason"), Some("worker started"));
    home.ping();
}

fn cleanup(home: &Fixture) {
    home.drain();
    let end = Instant::now() + Duration::from_secs(5);
    while home.paths.socket.exists() {
        assert!(Instant::now() < end, "worker did not drain");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn cold_cli_launches_and_warm_reads_match_the_direct_results() {
    let home = Fixture::new();
    let path = &home.paths.home;
    prepare(path);
    assert!(!home.paths.socket.exists());
    warm(&home);
    for (method, at) in [
        ("read", "/docs/a.txt"),
        ("stat", "/docs/a.txt"),
        ("list", "/docs"),
    ] {
        let direct = layerfs_api::call(
            Some(crate::root::root_of(path)),
            &format!("file.{method}"),
            SdkValue::map([
                ("project", t("shop/api")),
                ("branch", t("main")),
                ("path", t(at)),
            ]),
            &mut |_| {},
        )
        .unwrap();
        let routed = read_cli(path, &["file", method, "shop/api", "main", at]);
        assert_eq!(routed, direct, "{method}");
    }
    let ping = home.ping();
    assert_eq!(ping.get_int("stores"), Some(1));
    let pid = ping.get_int("pid").unwrap().to_string();
    assert!(paths::lease_dir(path, "shop").join(pid).is_file());

    let trace = lines(&path.join("route.jsonl"));
    let connections: Vec<_> = trace
        .iter()
        .filter(|line| line.get_text("event") == Some("worker.connection"))
        .collect();
    assert_eq!(connections.len(), 3);
    assert!(connections
        .iter()
        .all(|line| { line.get_text("op") == Some("store.call") && line.get_bool("sent") }));
    for (op, phase) in [
        ("file.read", "worker.store_open"),
        ("file.stat", "worker.call"),
        ("file.list", "worker.host_dispatch"),
    ] {
        assert!(trace
            .iter()
            .any(|line| line.get_text("op") == Some(op) && line.get_text("step") == Some(phase)));
    }
    assert!(!trace
        .iter()
        .any(|line| line.get_text("step") == Some("lease")));
    let audits = lines(&path.join("trace/calls.jsonl"));
    assert_eq!(
        audits
            .iter()
            .filter(|line| {
                line.get_text("client") == Some("cli")
                    && line.get_text("tag") == Some("native-route")
            })
            .count(),
        3
    );
    cleanup(&home);
}

#[test]
fn non_cli_scope_refusal_and_long_socket_paths_keep_the_direct_boundary() {
    let home = Fixture::new();
    prepare(&home.paths.home);
    let direct = layerfs_api::call_scoped(
        Some(crate::root::root_of(&home.paths.home)),
        None,
        "file.read",
        SdkValue::map([
            ("project", t("shop/api")),
            ("branch", t("main")),
            ("path", t("/docs/a.txt")),
        ]),
        &mut |_| {},
        layerfs_api::Client::Cli,
    )
    .unwrap();
    assert!(!home.paths.socket.exists());
    let denied = run(layerfs(
        &home.paths.home,
        &[
            "file",
            "read",
            "shop/api",
            "main",
            "/docs/b.txt",
            "--scope",
            "/docs/a.txt",
            "--scope-project",
            "shop/api",
        ],
    )
    .env("LAYERFS_TRACE", home.paths.home.join("denied.jsonl")));
    assert_eq!(denied.status.code(), Some(125));
    assert!(!home.paths.socket.exists());
    assert!(!lines(&home.paths.home.join("denied.jsonl"))
        .iter()
        .any(|line| line.get_text("event") == Some("worker.connection")));

    let long = home.paths.home.join("x".repeat(105));
    prepare(&long);
    let paths = worker::HostPaths::new(&long).unwrap();
    assert!(!paths.fits());
    let routed = read_cli(&long, &["file", "read", "shop/api", "main", "/docs/a.txt"]);
    assert_eq!(routed.get_text("text"), direct.get_text("text"));
    assert!(!paths.socket.exists());
    assert!(lines(&long.join("route.jsonl"))
        .iter()
        .any(|line| line.get_text("step") == Some("lease")));
}

#[test]
fn ordinary_endpoint_refuses_methods_and_arguments_outside_the_allowlist() {
    let home = Fixture::new();
    prepare(&home.paths.home);
    let mut worker = home.start();
    home.ping();
    for (method, key, expected) in [
        ("file.write", "path", "Unsupported"),
        ("file.stat", "storePath", "InvalidInput"),
        ("file.list", "page", "InvalidInput"),
    ] {
        let stream = UnixStream::connect(&home.paths.socket).unwrap();
        let end = Instant::now() + Duration::from_secs(5);
        let hello = worker::read_host_frame(&stream, worker::MAX_HELLO, Some(end))
            .unwrap()
            .unwrap();
        let args = SdkValue::map([
            ("method", t(method)),
            ("store", t("shop")),
            ("project", t("api")),
            (
                "fields",
                SdkValue::Map(vec![
                    ("branch".to_owned(), t("main")),
                    (key.to_owned(), t("/docs/a.txt")),
                ]),
            ),
        ]);
        let frame = SdkValue::map([
            ("op", t("store.call")),
            ("args", args),
            ("generation", hello.get("generation").unwrap().clone()),
            ("request_id", t("negative-proof")),
        ]);
        worker::write_host_frame(&stream, &frame, worker::HOST_MAX_REQUEST, end).unwrap();
        let answer = worker::read_host_frame(&stream, worker::HOST_MAX_REPLY, Some(end))
            .unwrap()
            .unwrap();
        assert_eq!(
            answer.get("error").unwrap().get_text("code"),
            Some(expected)
        );
    }
    assert_eq!(home.ping().get_int("stores"), Some(0));
    cleanup(&home);
    assert!(worker.wait(Duration::from_secs(5)).success());
}

#[test]
fn malformed_reply_after_the_request_is_unknown_without_a_direct_attempt() {
    assert_malformed_reply(false);
    assert_malformed_reply(true);
}

fn assert_malformed_reply(valid_envelope: bool) {
    let home = Fixture::new();
    prepare(&home.paths.home);
    let mut reference = home.start();
    let mut hello = worker::HostHello::own(&home.paths).unwrap();
    hello.build = home.ping().get_text("build").unwrap().to_owned();
    cleanup(&home);
    assert!(reference.wait(Duration::from_secs(5)).success());

    let guard = home.paths.try_hold().unwrap().unwrap();
    let listener = home.paths.bind(false, &guard).unwrap();
    listener.set_nonblocking(true).unwrap();
    let fixture = std::thread::spawn(move || {
        let end = Instant::now() + Duration::from_secs(7);
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < end);
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("{error}"),
            }
        };
        stream.set_nonblocking(false).unwrap();
        worker::host_check_peer(&stream).unwrap();
        worker::write_host_frame(&stream, &hello.to_frame(), worker::MAX_HELLO, end).unwrap();
        let request = worker::read_host_frame(&stream, worker::HOST_MAX_REQUEST, Some(end))
            .unwrap()
            .unwrap();
        let args = request.get("args").unwrap();
        assert_eq!(args.get_text("method"), Some("file.stat"));
        assert_eq!(args.get_text("store"), Some("shop"));
        assert_eq!(args.get_text("project"), Some("api"));
        assert!(args.get("store_record").is_none());
        assert!(args.get("storePath").is_none());
        let id = request.get_text("request_id").unwrap();
        if valid_envelope {
            let answer = SdkValue::map([
                ("request_id", t(id)),
                ("ok", SdkValue::map([("text", t("wrong method shape"))])),
            ]);
            worker::write_host_frame(&stream, &answer, worker::HOST_MAX_REPLY, end).unwrap();
        } else {
            stream.write_all(&[0, 0, 0, 9, b'{']).unwrap();
        }
        id.to_owned()
    });

    let out = run(layerfs(
        &home.paths.home,
        &[
            "file",
            "stat",
            "shop/api",
            "main",
            "/docs/a.txt",
            "--detail",
        ],
    )
    .env("LAYERFS_TRACE", home.paths.home.join("route.jsonl")));
    let id = fixture.join().unwrap();
    assert_eq!(out.status.code(), Some(125));
    assert!(out.stdout.is_empty());
    let error = text(&out.stderr);
    assert!(
        error.contains("\"Unknown\"") && error.contains(&id),
        "{error}"
    );
    if valid_envelope {
        assert!(error.contains("invalid success payload"), "{error}");
    }
    let trace = lines(&home.paths.home.join("route.jsonl"));
    assert_eq!(trace.len(), 1, "{trace:?}");
    assert_eq!(trace[0].get_text("event"), Some("worker.connection"));
    assert!(trace[0].get_bool("sent"));
    home.paths.remove_endpoints(&guard).unwrap();
}

#[test]
fn real_warm_worker_releases_its_lease_before_store_remove() {
    let home = Fixture::new();
    let path = &home.paths.home;
    prepare(path);
    warm(&home);
    let _ = read_cli(path, &["file", "read", "shop/api", "main", "/docs/a.txt"]);
    let before = home.ping();
    assert_eq!(before.get_int("stores"), Some(1));
    let out = run(&mut layerfs(path, &["store", "remove", "shop"]));
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(!paths::store_record(path, "shop").exists());
    let after = home.ping();
    assert_eq!(after.get_int("stores"), Some(0));
    assert_eq!(before.get_text("generation"), after.get_text("generation"));
    let close = after.get("last_close").unwrap();
    assert_eq!(close.get_text("store"), Some("shop"));
    assert!(close.get_bool("closed"));
    cleanup(&home);
}

#[test]
fn valid_binary_empty_and_pinned_answers_keep_their_public_shapes() {
    let home = Fixture::new();
    let path = &home.paths.home;
    prepare(path);
    let binary = read_cli(
        path,
        &["file", "read", "shop/api", "main", "/docs/raw", "--detail"],
    );
    assert!(binary.get_bool("binary"));
    assert_eq!(binary.get_int("size"), Some(3));
    let pinned = binary.get_text("commit").unwrap();
    let empty = read_cli(
        path,
        &[
            "file",
            "list",
            "shop/api",
            "main",
            "/docs/empty",
            "--at",
            pinned,
            "--detail",
        ],
    );
    assert_eq!(empty.get("items"), Some(&SdkValue::List(Vec::new())));
    assert_eq!(empty.get_text("commit"), Some(pinned));
    let end = read_cli(
        path,
        &[
            "file",
            "read",
            "shop/api",
            "main",
            "/docs/b.txt",
            "--line",
            "500",
            "--detail",
        ],
    );
    assert_eq!(end.get_text("text"), Some(""));
    let page = read_cli(
        path,
        &[
            "file", "list", "shop/api", "main", "/docs", "--limit", "1", "--detail",
        ],
    );
    assert!(page.get_text("next_cursor").is_some());
    cleanup(&home);
}

#[test]
fn a_failed_stdout_reports_the_known_result_and_one_audit() {
    let home = Fixture::new();
    let path = &home.paths.home;
    prepare(path);
    warm(&home);
    let mut sinks = failing_sinks("native-result");
    sinks.push(("text pipe", broken_pipe("native-text-result")));
    let attempts = sinks.len();
    for (name, sink) in sinks {
        let format = if name == "text pipe" {
            "--text"
        } else {
            "--json"
        };
        let child = layerfs(
            path,
            &["file", "read", "shop/api", "main", "/docs/a.txt", format],
        )
        .env("LAYERFS_LOGS", "1")
        .env("LAYERFS_LOGS_TAG", "output-failed")
        .env("LAYERFS_TRACE", path.join("output.jsonl"))
        .stdout(sink)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
        let out = finish(child);
        assert_eq!(out.status.code(), Some(125), "{name}");
        let error = text(&out.stderr);
        assert!(
            error.contains("call succeeded") && error.contains("writing stdout failed"),
            "{error}"
        );
        if format == "--json" {
            let diagnostic = json::parse(error.trim()).unwrap();
            assert_eq!(diagnostic.get_text("outcome"), Some("ok"));
            assert_eq!(diagnostic.get_text("error"), Some("Failed"));
        }
    }
    let audits = lines(&path.join("trace/calls.jsonl"));
    let known: Vec<_> = audits
        .iter()
        .filter(|line| line.get_text("tag") == Some("output-failed"))
        .collect();
    assert_eq!(known.len(), attempts);
    assert!(known
        .iter()
        .all(|line| line.get_text("outcome") == Some("ok")));
    let trace = lines(&path.join("output.jsonl"));
    assert_eq!(trace.len(), attempts);
    assert!(trace.iter().all(|line| line.get_bool("sent")));
    cleanup(&home);
}

struct CliMemS3 {
    endpoint: String,
    addr: std::net::SocketAddr,
    done: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl CliMemS3 {
    fn start() -> Self {
        use std::collections::HashMap;
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc, Mutex,
        };

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let endpoint = format!("http://{addr}");
        let done = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&done);
        // Object key -> (body, headers).
        type Objects = HashMap<String, (Vec<u8>, Vec<(String, String)>)>;
        let objects: Arc<Mutex<Objects>> = Arc::new(Mutex::new(HashMap::new()));

        let thread = std::thread::spawn(move || {
            while !flag.load(Ordering::Acquire) {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                if flag.load(Ordering::Acquire) {
                    break;
                }
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut head = String::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    head.push_str(&line);
                }
                let req = head.lines().next().unwrap_or("");
                let mut parts = req.split_ascii_whitespace();
                let method = parts.next().unwrap_or("");
                let target = parts.next().unwrap_or("/");
                let (key, query) = target.split_once('?').unwrap_or((target, ""));
                let mut len: u64 = 0;
                let mut expect_continue = false;
                let mut range: Option<(usize, usize)> = None;
                let mut meta = Vec::new();
                for line in head.lines().skip(1) {
                    if let Some((name, val)) = line.split_once(':') {
                        let lower = name.trim().to_ascii_lowercase();
                        let val = val.trim();
                        if lower == "content-length" {
                            len = val.parse().unwrap_or(0);
                        } else if lower == "expect" && val.eq_ignore_ascii_case("100-continue") {
                            expect_continue = true;
                        } else if lower == "range" {
                            if let Some(spec) = val.strip_prefix("bytes=") {
                                if let Some((s, e)) = spec.split_once('-') {
                                    if let (Ok(s), Ok(e)) = (s.parse::<usize>(), e.parse::<usize>())
                                    {
                                        range = Some((s, e));
                                    }
                                }
                            }
                        } else if lower.starts_with("x-amz-meta-") {
                            meta.push((lower, val.to_owned()));
                        }
                    }
                }
                if expect_continue {
                    let _ = stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
                }
                let mut body_buf = Vec::new();
                let _ = io::copy(&mut reader.take(len), &mut body_buf);

                if method == "PUT" {
                    objects
                        .lock()
                        .unwrap()
                        .insert(key.to_owned(), (body_buf, meta));
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\netag: \"e\"\r\nconnection: close\r\n\r\n",
                    );
                } else if method == "HEAD" {
                    let stored = objects.lock().unwrap().get(key).cloned();
                    match stored {
                        Some((bytes, saved_meta)) => {
                            let mut headers = format!(
                                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\netag: \"e\"\r\naccept-ranges: bytes\r\n",
                                bytes.len()
                            );
                            for (k, v) in saved_meta {
                                headers.push_str(&format!("{k}: {v}\r\n"));
                            }
                            headers.push_str("connection: close\r\n\r\n");
                            let _ = stream.write_all(headers.as_bytes());
                        }
                        None => {
                            let _ = stream.write_all(
                                b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                            );
                        }
                    }
                } else if method == "GET" && query.contains("list-type=2") {
                    let xml =
                        "<ListBucketResult><IsTruncated>false</IsTruncated></ListBucketResult>";
                    let reply = format!(
                        "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{xml}",
                        xml.len()
                    );
                    let _ = stream.write_all(reply.as_bytes());
                } else if method == "GET" {
                    let stored = objects.lock().unwrap().get(key).cloned();
                    match stored {
                        Some((bytes, saved_meta)) => {
                            let (status, slice, range_header) = match range {
                                Some((start, end)) if start < bytes.len() => {
                                    let end = end.min(bytes.len() - 1);
                                    (
                                        "206 Partial Content",
                                        &bytes[start..=end],
                                        Some(format!(
                                            "content-range: bytes {start}-{end}/{}\r\n",
                                            bytes.len()
                                        )),
                                    )
                                }
                                _ => ("200 OK", bytes.as_slice(), None),
                            };
                            let mut headers = format!(
                                "HTTP/1.1 {status}\r\ncontent-length: {}\r\netag: \"e\"\r\naccept-ranges: bytes\r\n",
                                slice.len()
                            );
                            if let Some(rh) = range_header {
                                headers.push_str(&rh);
                            }
                            for (k, v) in saved_meta {
                                headers.push_str(&format!("{k}: {v}\r\n"));
                            }
                            headers.push_str("connection: close\r\n\r\n");
                            let _ = stream.write_all(headers.as_bytes());
                            let _ = stream.write_all(slice);
                        }
                        None => {
                            let _ = stream.write_all(
                                b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                            );
                        }
                    }
                }
            }
        });
        Self {
            endpoint,
            addr,
            done,
            thread: Some(thread),
        }
    }
}

impl Drop for CliMemS3 {
    fn drop(&mut self) {
        self.done.store(true, std::sync::atomic::Ordering::Release);
        let _ = std::net::TcpStream::connect_timeout(&self.addr, Duration::from_secs(1));
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[test]
fn idle_host_worker_yields_to_overwrite_backup_restore_and_foreign_lease_blocks() {
    let home = Fixture::new();
    let path = &home.paths.home;
    prepare(path);

    let s3 = CliMemS3::start();
    let url = format!("{}/bucket/prefix", s3.endpoint);
    let connected = run_with_stdin(
        &mut layerfs(
            path,
            &[
                "backup",
                "connect",
                "b1",
                &url,
                "--access-key",
                "k",
                "--key-stdin",
            ],
        ),
        b"s3cret",
    );
    assert!(connected.status.success(), "{}", text(&connected.stderr));

    let created = run(&mut layerfs(path, &["backup", "create", "shop", "b1"]));
    assert!(created.status.success(), "{}", text(&created.stderr));

    // Warm the real host worker so it holds an idle `host-worker` lease and
    // keeps `store.sqlite-wal` open on `shop`.
    warm(&home);
    let _ = read_cli(path, &["file", "read", "shop/api", "main", "/docs/a.txt"]);
    let leases = std::fs::read_dir(paths::lease_dir(path, "shop"))
        .unwrap()
        .flatten()
        .filter_map(|e| std::fs::read_to_string(e.path()).ok())
        .collect::<Vec<_>>();
    assert!(
        leases.iter().any(|l| l.contains("host-worker")),
        "expected idle host-worker lease: {leases:?}"
    );

    // Overwrite restore must hand off the idle host worker instead of failing InUse.
    let is_root = {
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::MetadataExt;
            std::fs::metadata("/proc/self").is_ok_and(|meta| meta.uid() == 0)
        }
        #[cfg(not(target_os = "linux"))]
        {
            true
        }
    };
    let restored = run(&mut layerfs(
        path,
        &["backup", "restore", "b1", "shop", "shop", "--detail"],
    ));
    if is_root {
        assert!(
            restored.status.success(),
            "overwrite restore with idle worker failed: stdout={} stderr={}",
            text(&restored.stdout),
            text(&restored.stderr)
        );
        let out = json::parse(text(&restored.stdout).trim()).unwrap();
        assert_eq!(out.get_text("outcome"), Some("replaced"), "{out:?}");
    } else {
        assert!(!restored.status.success());
        let err = json::parse(text(&restored.stderr).lines().last().unwrap()).unwrap();
        assert_eq!(
            err.get_text("error"),
            Some("Failed"),
            "must reach installer_user check after yielding idle worker (not InUse): {err:?}"
        );
        assert!(
            err.get_text("message")
                .is_some_and(|m| m.contains("must run as user 0")),
            "{err:?}"
        );
    }

    // Idle worker yielded its lease during handoff (before load).
    let leases_after = std::fs::read_dir(paths::lease_dir(path, "shop"))
        .unwrap()
        .flatten()
        .filter_map(|e| std::fs::read_to_string(e.path()).ok())
        .collect::<Vec<_>>();
    assert!(
        !leases_after.iter().any(|l| l.contains("host-worker")),
        "expected idle host-worker lease released: {leases_after:?}"
    );

    // Host worker re-opens and serves reads after overwrite restore.
    let read_after = read_cli(path, &["file", "read", "shop/api", "main", "/docs/a.txt"]);
    assert_eq!(read_after.get_text("text"), Some("one\ntwo\n"));

    // Foreign process lease still blocks overwrite restore with InUse.
    let foreign = layerfs_api::home::lease::hold(path, "shop").unwrap();
    let blocked = run(&mut layerfs(
        path,
        &["backup", "restore", "b1", "shop", "shop"],
    ));
    assert!(!blocked.status.success(), "expected InUse refusal");
    let err = json::parse(text(&blocked.stderr).lines().last().unwrap()).unwrap();
    assert_eq!(err.get_text("error"), Some("InUse"), "{err:?}");
    drop(foreign);

    cleanup(&home);
}

#[test]
fn resumed_grep_keyset_pages_route_through_host_worker() {
    let home = Fixture::new();
    let path = &home.paths.home;
    prepare(path);
    // Add a multi-match file so grep exercises both mid-file (afterOffset/afterLine/afterFollowing)
    // and cross-file (afterDone) keyset cursors through the live warm host worker.
    layerfs_api::call(
        Some(crate::root::root_of(path)),
        "branch.fork",
        SdkValue::map([
            ("project", t("shop/api")),
            ("name", t("dev")),
            ("from", t("main")),
        ]),
        &mut |_| {},
    )
    .unwrap();
    layerfs_api::call(
        Some(crate::root::root_of(path)),
        "file.write",
        SdkValue::map([
            ("project", t("shop/api")),
            ("branch", t("dev")),
            ("path", t("/docs/multi.txt")),
            ("content", t("hit 1\nafter 1\nmid\nhit 2\nafter 2\n")),
        ]),
        &mut |_| {},
    )
    .unwrap();
    warm(&home);

    let mut cursor: Option<String> = None;
    let mut pages = 0usize;
    let mut total_items = 0usize;
    for _ in 0..16 {
        let mut args: Vec<String> = vec![
            "file".into(),
            "grep".into(),
            "shop/api".into(),
            "dev".into(),
            "hit".into(),
            "-A".into(),
            "1".into(),
            "--limit".into(),
            "1".into(),
        ];
        if let Some(c) = &cursor {
            args.push("--cursor".into());
            args.push(c.clone());
        }
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let page = read_cli(path, &refs);
        pages += 1;
        if let Some(SdkValue::List(items)) = page.get("items") {
            total_items += items.len();
        }
        match page.get_text("next_cursor") {
            Some(next) => cursor = Some(next.to_owned()),
            None => break,
        }
    }
    assert_eq!(total_items, 4, "2 matches + 2 after-context lines");
    assert_eq!(pages, 4);
    let trace = lines(&path.join("route.jsonl"));
    let worker_calls: Vec<_> = trace
        .iter()
        .filter(|line| {
            line.get_text("event") == Some("worker.connection")
                && line.get_text("op") == Some("store.call")
                && line.get_bool("sent")
        })
        .collect();
    assert_eq!(
        worker_calls.len(),
        pages,
        "every resumed grep page must be served by the host worker: {trace:?}"
    );
    cleanup(&home);
}

#[test]
fn resumed_file_read_with_offset_routes_through_host_worker() {
    let home = Fixture::new();
    let path = &home.paths.home;
    prepare(path);
    layerfs_api::call(
        Some(crate::root::root_of(path)),
        "branch.fork",
        SdkValue::map([
            ("project", t("shop/api")),
            ("name", t("dev")),
            ("from", t("main")),
        ]),
        &mut |_| {},
    )
    .unwrap();
    let mut content = String::new();
    for i in 1..=10 {
        use std::fmt::Write as _;
        let _ = writeln!(content, "line {i:02}");
    }
    layerfs_api::call(
        Some(crate::root::root_of(path)),
        "file.write",
        SdkValue::map([
            ("project", t("shop/api")),
            ("branch", t("dev")),
            ("path", t("/docs/lines.txt")),
            ("content", t(&content)),
        ]),
        &mut |_| {},
    )
    .unwrap();
    warm(&home);

    let first = read_cli(
        path,
        &[
            "file",
            "read",
            "shop/api",
            "dev",
            "/docs/lines.txt",
            "--limit",
            "3",
        ],
    );
    let commit = first.get_text("commit").unwrap().to_owned();
    let next_line = first.get_int("next_line").unwrap().to_string();
    let next_offset = first.get_int("next_offset").unwrap().to_string();
    let second = read_cli(
        path,
        &[
            "file",
            "read",
            "shop/api",
            "dev",
            "/docs/lines.txt",
            "--at",
            &commit,
            "--line",
            &next_line,
            "--offset",
            &next_offset,
            "--offset-proof",
            first.get_text("next_offset_proof").unwrap(),
            "--limit",
            "4",
        ],
    );
    assert_eq!(
        second.get_text("text"),
        Some("line 04\nline 05\nline 06\nline 07\n")
    );
    assert_eq!(second.get_int("next_line"), Some(8));
    assert_eq!(second.get_int("next_offset"), Some(56));
    assert_eq!(second.get_text("next_offset_proof").unwrap().len(), 64);

    let trace = lines(&path.join("route.jsonl"));
    let worker_calls: Vec<_> = trace
        .iter()
        .filter(|line| {
            line.get_text("event") == Some("worker.connection")
                && line.get_text("op") == Some("store.call")
                && line.get_bool("sent")
        })
        .collect();
    assert_eq!(
        worker_calls.len(),
        2,
        "both file.read pages (including --offset) must route through host worker: {trace:?}"
    );
    cleanup(&home);
}

#[test]
fn resumed_file_list_after_name_routes_through_host_worker() {
    let home = Fixture::new();
    let path = &home.paths.home;
    prepare(path);
    warm(&home);

    let mut cursor: Option<String> = None;
    let mut pages = 0usize;
    let mut paths = Vec::new();
    for _ in 0..16 {
        let mut args: Vec<String> = vec![
            "file".into(),
            "list".into(),
            "shop/api".into(),
            "main".into(),
            "/docs".into(),
            "--limit".into(),
            "1".into(),
        ];
        if let Some(c) = &cursor {
            args.push("--cursor".into());
            args.push(c.clone());
        }
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let page = read_cli(path, &refs);
        pages += 1;
        if let Some(SdkValue::List(items)) = page.get("items") {
            for item in items {
                paths.push(item.get_text("path").unwrap().to_owned());
            }
        }
        match page.get_text("next_cursor") {
            Some(next) => cursor = Some(next.to_owned()),
            None => break,
        }
    }
    assert_eq!(
        paths,
        vec!["/docs/a.txt", "/docs/b.txt", "/docs/empty", "/docs/raw"]
    );
    assert_eq!(pages, 4);

    let trace = lines(&path.join("route.jsonl"));
    let worker_calls: Vec<_> = trace
        .iter()
        .filter(|line| {
            line.get_text("event") == Some("worker.connection")
                && line.get_text("op") == Some("store.call")
                && line.get_bool("sent")
        })
        .collect();
    assert_eq!(
        worker_calls.len(),
        pages,
        "every resumed file.list page must route through host worker: {trace:?}"
    );
    cleanup(&home);
}
