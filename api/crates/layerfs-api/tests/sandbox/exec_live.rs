//! End-to-end tests for live `workspace.exec` output streaming (#1193):
//!
//! 1. Machine worker route over loopback TCP (always runs on Unix):
//!    - `live: true` travels in the worker frame, live `{ stream, bytes }`
//!      chunks arrive before exit, and `exec/call.rs` does not replay them.
//!    - Partial live output arrives before an `Unknown` refusal on lost reply.
//!    - Calls without `stream` omit `live` and keep post-exit inline replay.
//! 2. Local `macos-host` route with a live daemon (`LAYERFS_BUILD`):
//!    - `echo early; sleep 2; echo late` with `stream: true` delivers `early\n`
//!      before process exit with zero duplicates.
//!    - Without `stream: true`, output arrives only after process exit.
//!    - Slow consumer exceeding the 512 KiB live queue does not block the pipe
//!      loop; post-exit spool drain delivers the exact remaining bytes with
//!      zero loss and zero duplicates.
//!    - CLI `layerfs workspace exec ... --stream` flushes `early\n` to a pipe
//!      while the child process is still running, with zero duplicates.
#![cfg(all(unix, feature = "machine"))]
use layerfs_api::home::{self, paths, write_record};
use layerfs_api::worker::{read_frame, write_frame};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::io::{BufRead, BufReader};
use std::net::{SocketAddr, TcpListener};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

const WS_ID: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn tempdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "lfs-live-exec-{tag}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn t(s: &str) -> SdkValue {
    SdkValue::text(s)
}

fn call_events(
    home: &Path,
    name: &str,
    args: &[(&str, SdkValue)],
    events: &mut dyn FnMut(SdkValue),
) -> Result<SdkValue, SdkRefusal> {
    let mut fields: Vec<(String, SdkValue)> = args
        .iter()
        .map(|(n, v)| ((*n).to_owned(), v.clone()))
        .collect();
    if !fields.iter().any(|(k, _)| k == "caller") {
        fields.push(("caller".to_owned(), t("test_exec_live")));
    }
    layerfs_api::call(
        Some(crate::root::root_of(home)),
        name,
        SdkValue::Map(fields),
        events,
    )
}

fn ok(home: &Path, name: &str, args: &[(&str, SdkValue)]) -> SdkValue {
    call_events(home, name, args, &mut |_| {}).unwrap_or_else(|e| panic!("{name}: {e:?}"))
}

fn chunk_bytes(event: &SdkValue) -> Option<(&str, &[u8])> {
    let stream = event.get_text("stream")?;
    let bytes = match event.get("bytes") {
        Some(SdkValue::Bytes(bytes)) => bytes.as_slice(),
        Some(SdkValue::Text(text)) => text.as_bytes(),
        _ => return None,
    };
    Some((stream, bytes))
}

fn worker_home(tag: &str, worker: SocketAddr) -> PathBuf {
    let home = tempdir(tag);
    home::open(&home).unwrap();
    let gone = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let record = |path: PathBuf, value: SdkValue| write_record(&path, &value).unwrap();
    record(
        paths::machine_record(&home, "box"),
        SdkValue::map([
            ("name", t("box")),
            ("platform", t("lima")),
            ("vm_name", t("layerfs-00000000-box")),
        ]),
    );
    record(
        paths::worker_record(&home, "box"),
        SdkValue::map([("address", t(&worker.to_string())), ("secret", t("5e"))]),
    );
    record(
        paths::store_record(&home, "dock"),
        SdkValue::map([
            ("name", t("dock")),
            ("kind", t("sqlite")),
            ("binding", SdkValue::Bytes(vec![7; 16])),
            ("cursor", SdkValue::Bytes(vec![8; 32])),
            ("profile", t("normal")),
            ("machine", t("box")),
        ]),
    );
    record(
        paths::project_record(&home, "dock", "api"),
        SdkValue::map([("name", t("api"))]),
    );
    record(
        paths::sandbox_record(&home, "b1"),
        SdkValue::map([
            ("name", t("b1")),
            ("id", t("b1")),
            ("layout", SdkValue::Int(4)),
            ("machine", t("box")),
            (
                "environment",
                SdkValue::map([("runtime", t("namespaces")), ("platform", t("lima"))]),
            ),
            (
                "daemons",
                SdkValue::List(vec![SdkValue::map([
                    ("store", t("dock")),
                    ("state", t("started")),
                    (
                        "forward",
                        SdkValue::map([("address", t(&gone.to_string())), ("machine", t("box"))]),
                    ),
                ])]),
            ),
        ]),
    );
    record(
        paths::sandbox_dir(&home, "b1").join(format!("workspace/{WS_ID}.json")),
        SdkValue::map([
            ("id", t(WS_ID)),
            ("path", t("/w/1")),
            ("name", t("one")),
            ("project", t("api")),
            ("store", t("dock")),
        ]),
    );
    home
}

fn hello_frame() -> SdkValue {
    SdkValue::map([
        ("ready", SdkValue::Bool(true)),
        ("protocol", SdkValue::Int(layerfs_api::worker::PROTOCOL)),
        ("bundle", SdkValue::Null),
    ])
}

#[test]
fn worker_route_live_streams_incrementally_before_exit_without_duplicates() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (early_seen_tx, early_seen_rx) = mpsc::channel::<()>();
    let seen_more: Arc<Mutex<Option<SdkValue>>> = Arc::new(Mutex::new(None));
    let seen_more_server = Arc::clone(&seen_more);

    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = read_frame(&mut stream).unwrap().unwrap();
        write_frame(&mut stream, &hello_frame()).unwrap();
        let req = read_frame(&mut stream).unwrap().unwrap();
        let args = req.get("args").cloned().unwrap_or_default();
        let more = args.get("more").cloned().unwrap_or_default();
        let exec_id = more.get_text("execId").unwrap_or("").to_owned();
        *seen_more_server.lock().unwrap() = Some(more);

        // Emit first chunk live, then wait for caller to confirm receipt BEFORE sending final answer.
        write_frame(
            &mut stream,
            &SdkValue::map([(
                "event",
                SdkValue::map([
                    ("stream", t("stdout")),
                    ("bytes", SdkValue::Bytes(b"early\n".to_vec())),
                ]),
            )]),
        )
        .unwrap();
        early_seen_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("caller must observe early chunk before worker exits");

        write_frame(
            &mut stream,
            &SdkValue::map([(
                "event",
                SdkValue::map([
                    ("stream", t("stderr")),
                    ("bytes", SdkValue::Bytes(b"warn\n".to_vec())),
                ]),
            )]),
        )
        .unwrap();
        write_frame(
            &mut stream,
            &SdkValue::map([(
                "event",
                SdkValue::map([
                    ("stream", t("stdout")),
                    ("bytes", SdkValue::Bytes(b"late\n".to_vec())),
                ]),
            )]),
        )
        .unwrap();

        let answer = SdkValue::map([(
            "value",
            SdkValue::map([
                ("exit_code", SdkValue::Int(0)),
                ("cancelled", SdkValue::Bool(false)),
                ("output_held", SdkValue::Bool(false)),
                ("stdout", t("early\nlate\n")),
                ("stderr", t("warn\n")),
                ("stdoutBytes", SdkValue::Int(11)),
                ("stderrBytes", SdkValue::Int(5)),
                ("live_streamed", SdkValue::Bool(true)),
                ("exec", t(&exec_id)),
                ("stop", t("cgroup")),
                ("duration_ms", SdkValue::Int(12)),
            ]),
        )]);
        let _ = write_frame(&mut stream, &answer);
    });

    let home = worker_home("worker-live", addr);
    let mut out_bytes = Vec::new();
    let mut err_bytes = Vec::new();
    let mut signaled = false;
    let res = call_events(
        &home,
        "workspace.exec",
        &[
            ("workspace", t("b1:one")),
            ("command", t("echo early; sleep 2; echo late")),
            ("stream", SdkValue::Bool(true)),
        ],
        &mut |event| {
            if let Some((stream, bytes)) = chunk_bytes(&event) {
                match stream {
                    "stdout" => {
                        out_bytes.extend_from_slice(bytes);
                        if out_bytes == b"early\n" && !signaled {
                            signaled = true;
                            let _ = early_seen_tx.send(());
                        }
                    }
                    "stderr" => err_bytes.extend_from_slice(bytes),
                    other => panic!("unexpected stream {other}"),
                }
            }
        },
    )
    .unwrap();
    server.join().unwrap();

    let more = seen_more
        .lock()
        .unwrap()
        .clone()
        .expect("worker saw request");
    assert_eq!(more.get("live"), Some(&SdkValue::Bool(true)));
    assert!(signaled, "early chunk must arrive live before exit");
    assert_eq!(
        out_bytes, b"early\nlate\n",
        "exec/call.rs must not replay inline stdout after live_streamed: true"
    );
    assert_eq!(err_bytes, b"warn\n");
    assert_eq!(res.get_int("exit_code"), Some(0));
    assert_eq!(res.get_text("stdout"), Some("early\nlate\n"));
    assert_eq!(res.get_text("stderr"), Some("warn\n"));
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn worker_route_live_partial_output_before_unknown_refusal() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = read_frame(&mut stream).unwrap().unwrap();
        write_frame(&mut stream, &hello_frame()).unwrap();
        let _ = read_frame(&mut stream).unwrap().unwrap();
        write_frame(
            &mut stream,
            &SdkValue::map([(
                "event",
                SdkValue::map([
                    ("stream", t("stdout")),
                    ("bytes", SdkValue::Bytes(b"partial-before-drop\n".to_vec())),
                ]),
            )]),
        )
        .unwrap();
        // Drop TCP connection without sending a reply -> caller must refuse Unknown.
    });

    let home = worker_home("worker-unknown", addr);
    let mut out_bytes = Vec::new();
    let refusal = call_events(
        &home,
        "workspace.exec",
        &[
            ("workspace", t("b1:one")),
            ("command", t("echo partial-before-drop")),
            ("stream", SdkValue::Bool(true)),
        ],
        &mut |event| {
            if let Some(("stdout", bytes)) = chunk_bytes(&event) {
                out_bytes.extend_from_slice(bytes);
            }
        },
    )
    .expect_err("lost worker reply must refuse Unknown");
    server.join().unwrap();

    assert_eq!(out_bytes, b"partial-before-drop\n");
    assert_eq!(refusal.code, "Unknown");
    assert!(refusal
        .detail
        .get("next")
        .and_then(|n| n.get_text("exec"))
        .is_some());
    let fix = refusal.detail.get_text("fix").unwrap_or("");
    assert!(fix.contains("workspace cancel"), "fix={fix}");
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn worker_route_non_live_omits_live_flag_and_keeps_inline_replay() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let seen_more: Arc<Mutex<Option<SdkValue>>> = Arc::new(Mutex::new(None));
    let seen_more_server = Arc::clone(&seen_more);

    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = read_frame(&mut stream).unwrap().unwrap();
        write_frame(&mut stream, &hello_frame()).unwrap();
        let req = read_frame(&mut stream).unwrap().unwrap();
        let more = req
            .get("args")
            .and_then(|a| a.get("more"))
            .cloned()
            .unwrap_or_default();
        let exec_id = more.get_text("execId").unwrap_or("").to_owned();
        *seen_more_server.lock().unwrap() = Some(more);

        let answer = SdkValue::map([(
            "value",
            SdkValue::map([
                ("exit_code", SdkValue::Int(0)),
                ("cancelled", SdkValue::Bool(false)),
                ("output_held", SdkValue::Bool(false)),
                ("stdout", t("post-exit\n")),
                ("stderr", t("")),
                ("stdoutBytes", SdkValue::Int(10)),
                ("stderrBytes", SdkValue::Int(0)),
                ("exec", t(&exec_id)),
                ("stop", t("cgroup")),
                ("duration_ms", SdkValue::Int(3)),
            ]),
        )]);
        let _ = write_frame(&mut stream, &answer);
    });

    let home = worker_home("worker-non-live", addr);
    let mut out_bytes = Vec::new();
    let res = call_events(
        &home,
        "workspace.exec",
        &[("workspace", t("b1:one")), ("command", t("echo post-exit"))],
        &mut |event| {
            if let Some(("stdout", bytes)) = chunk_bytes(&event) {
                out_bytes.extend_from_slice(bytes);
            }
        },
    )
    .unwrap();
    server.join().unwrap();

    let more = seen_more
        .lock()
        .unwrap()
        .clone()
        .expect("worker saw request");
    assert!(more.get("live").is_none(), "non-live frame must omit live");
    assert_eq!(out_bytes, b"post-exit\n");
    assert_eq!(res.get_text("stdout"), Some("post-exit\n"));
    let _ = std::fs::remove_dir_all(&home);
}

// ---------------------------------------------------------------------------
// Live local `macos-host` route E2E tests (requires LAYERFS_BUILD daemon)
// ---------------------------------------------------------------------------

struct Cleanup {
    home: PathBuf,
    source: PathBuf,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        layerfs_api::close_idle(Duration::ZERO);
        let needle = format!("--config {}/", self.home.display());
        if let Ok(out) = Command::new("ps")
            .args(["-axww", "-o", "pid=,command="])
            .output()
        {
            for line in String::from_utf8_lossy(&out.stdout).lines() {
                if line.contains("layerfs-daemon") && line.contains(&needle) {
                    if let Some(pid) = line.split_whitespace().next() {
                        let _ = Command::new("kill").args(["-s", "KILL", pid]).status();
                    }
                }
            }
        }
        let _ = std::fs::remove_dir_all(&self.home);
        let _ = std::fs::remove_dir_all(&self.source);
    }
}

fn daemon_path() -> Option<PathBuf> {
    let path = PathBuf::from(crate::live_daemon()?);
    path.is_file().then_some(path)
}

fn setup_local_workspace(tag: &str) -> Option<(Cleanup, PathBuf, String, PathBuf)> {
    if cfg!(not(target_os = "macos")) {
        eprintln!("NOT_RUN: macos-host local route test requires macOS");
        return None;
    }
    let Some(daemon) = daemon_path() else {
        eprintln!("NOT_RUN: LAYERFS_BUILD unset or layerfs-daemon missing");
        return None;
    };
    let home = tempdir(&format!("{tag}-home"));
    let source = tempdir(&format!("{tag}-src"));
    std::fs::write(source.join("README.md"), "hello\n").unwrap();
    home::open(&home).unwrap();
    ok(&home, "store.create", &[("name", t("shop"))]);
    ok(
        &home,
        "project.init",
        &[
            ("project", t("shop/api")),
            ("folder", t(&source.display().to_string())),
        ],
    );
    ok(
        &home,
        "branch.fork",
        &[
            ("project", t("shop/api")),
            ("name", t("dev")),
            ("from", t("main")),
        ],
    );
    ok(
        &home,
        "sandbox.create",
        &[("name", t("s1")), ("machine", t("macos-host"))],
    );
    let mounted = ok(
        &home,
        "workspace.mount",
        &[
            ("project", t("shop/api")),
            ("branch", t("dev")),
            ("sandbox", t("s1")),
        ],
    );
    let ws = mounted.get_text("workspace").unwrap().to_owned();
    let cleanup = Cleanup {
        home: home.clone(),
        source,
    };
    Some((cleanup, home, ws, daemon))
}

#[test]
fn macos_host_live_exec_incremental_non_live_parity_slow_consumer_and_cli_stream() {
    let Some((_cleanup, home, ws, daemon)) = setup_local_workspace("e2e") else {
        return;
    };

    // 1. Live streaming: `echo early; sleep 2; echo late` -> `early\n` arrives >= 1s BEFORE exit, zero duplicates.
    let started = Instant::now();
    let mut early_at: Option<Duration> = None;
    let mut out_bytes = Vec::new();
    let mut err_bytes = Vec::new();
    let res = call_events(
        &home,
        "workspace.exec",
        &[
            ("workspace", t(&ws)),
            (
                "command",
                t("echo early; echo err1 >&2; sleep 2; echo late"),
            ),
            ("stream", SdkValue::Bool(true)),
        ],
        &mut |event| {
            if let Some((stream, bytes)) = chunk_bytes(&event) {
                match stream {
                    "stdout" => {
                        out_bytes.extend_from_slice(bytes);
                        if early_at.is_none() && out_bytes.starts_with(b"early\n") {
                            early_at = Some(started.elapsed());
                        }
                    }
                    "stderr" => err_bytes.extend_from_slice(bytes),
                    _ => {}
                }
            }
        },
    )
    .unwrap();
    let total_elapsed = started.elapsed();
    let early_at = early_at.expect("must observe early\\n during live exec");
    assert!(
        total_elapsed.saturating_sub(early_at) >= Duration::from_millis(1000),
        "early\\n did not arrive incrementally before exit (early_at={early_at:?}, total={total_elapsed:?})"
    );
    assert_eq!(out_bytes, b"early\nlate\n", "no duplicate replay");
    assert_eq!(err_bytes, b"err1\n");
    assert_eq!(res.get_int("exit_code"), Some(0));
    assert_eq!(res.get_text("stdout"), Some("early\nlate\n"));
    assert_eq!(res.get_text("stderr"), Some("err1\n"));

    // 2. Non-live parity: without `stream`, `early\n` does NOT arrive before sleep ends.
    let started = Instant::now();
    let mut first_event_at: Option<Duration> = None;
    let mut non_live_bytes = Vec::new();
    let res = call_events(
        &home,
        "workspace.exec",
        &[
            ("workspace", t(&ws)),
            ("command", t("echo early; sleep 1; echo late")),
        ],
        &mut |event| {
            if let Some(("stdout", bytes)) = chunk_bytes(&event) {
                if first_event_at.is_none() {
                    first_event_at = Some(started.elapsed());
                }
                non_live_bytes.extend_from_slice(bytes);
            }
        },
    )
    .unwrap();
    let first_event_at = first_event_at.expect("non-live exec still emits inline event after exit");
    assert!(
        first_event_at >= Duration::from_millis(800),
        "non-live exec must not emit before command exit (first_event_at={first_event_at:?})"
    );
    assert_eq!(non_live_bytes, b"early\nlate\n");
    assert_eq!(res.get_text("stdout"), Some("early\nlate\n"));

    // 3. Slow consumer exceeding 512 KiB queue + > 1 MiB spill: pipe loop must not block,
    //    and live prefix + spool remainder must equal the exact 1.5 MiB output byte-for-byte.
    let total_bytes: usize = 1_572_864; // 1.5 MiB (1536 * 1024)
    let mut expected = Vec::with_capacity(total_bytes);
    for i in 0..1536u32 {
        let line = format!("{i:04}-");
        let mut block = Vec::with_capacity(1024);
        block.extend_from_slice(line.as_bytes());
        block.resize(1023, b'x');
        block.push(b'\n');
        expected.extend_from_slice(&block);
    }
    let py_cmd = "python3 -c 'import sys\nfor i in range(1536):\n sys.stdout.buffer.write(f\"{i:04d}-\".encode() + b\"x\"*1018 + b\"\\n\")\nsys.stdout.buffer.flush()'";
    let mut slow_received = Vec::new();
    let mut slept_once = false;
    let res = call_events(
        &home,
        "workspace.exec",
        &[
            ("workspace", t(&ws)),
            ("command", t(py_cmd)),
            ("stream", SdkValue::Bool(true)),
            ("detail", SdkValue::Bool(true)),
        ],
        &mut |event| {
            if let Some(("stdout", bytes)) = chunk_bytes(&event) {
                if !slept_once {
                    slept_once = true;
                    std::thread::sleep(Duration::from_millis(1200));
                }
                slow_received.extend_from_slice(bytes);
            }
        },
    )
    .unwrap();
    assert_eq!(res.get_int("exit_code"), Some(0));
    assert_eq!(res.get_int("stdout_bytes"), Some(total_bytes as i64));
    // Command itself must have finished writing 1.5 MiB well before the 1.2 s consumer stall
    let cmd_ms = res.get_int("duration_ms").unwrap();
    assert!(
        cmd_ms < 1000,
        "command duration_ms={cmd_ms} suggests pipe loop blocked on 1200 ms slow consumer"
    );
    assert_eq!(slow_received.len(), expected.len());
    assert_eq!(
        slow_received, expected,
        "slow-consumer fallback must be exact"
    );
    let stdout_file = res.get_text("stdout_file").expect("spilled stdout_file");
    assert_eq!(std::fs::read(stdout_file).unwrap(), expected);
    assert_eq!(
        res.get_text("stdout").unwrap().as_bytes(),
        &expected[total_bytes - (1 << 20)..]
    );

    // 4. Real CLI `--stream` piped stdout: observe `early\n` while child process is still running.
    let cli = daemon.with_file_name("layerfs");
    if cli.is_file() {
        let mut child = Command::new(&cli)
            .args([
                "workspace",
                "exec",
                &ws,
                "echo early; echo err_early >&2; sleep 2; echo late; echo err_late >&2",
                "--stream",
                "--caller",
                "test_exec_live_cli",
            ])
            .env("LAYERFS_ROOT", crate::root::root_of(&home))
            .env("LAYERFS_LOGS", "0")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut reader = BufReader::new(child.stdout.take().unwrap());
        let mut err_reader = BufReader::new(child.stderr.take().unwrap());
        let mut first_line = String::new();
        reader.read_line(&mut first_line).unwrap();
        assert_eq!(first_line, "early\n");
        let mut first_err = String::new();
        err_reader.read_line(&mut first_err).unwrap();
        assert_eq!(first_err, "err_early\n");
        assert!(
            child.try_wait().unwrap().is_none(),
            "CLI --stream must deliver early stdout/stderr while command is still running"
        );
        let mut rest = String::new();
        std::io::Read::read_to_string(&mut reader, &mut rest).unwrap();
        let mut err_rest = String::new();
        std::io::Read::read_to_string(&mut err_reader, &mut err_rest).unwrap();
        let status = child.wait().unwrap();
        assert!(status.success(), "CLI exited {status}");
        assert_eq!(rest, "late\n", "CLI --stream must not duplicate early\\n");
        assert_eq!(
            err_rest, "err_late\n",
            "CLI --stream must not duplicate err_early\\n"
        );
    }

    ok(
        &home,
        "workspace.unmount",
        &[("workspace", t(&ws)), ("discard", SdkValue::Bool(true))],
    );
    ok(&home, "sandbox.remove", &[("sandbox", t("s1"))]);
}
