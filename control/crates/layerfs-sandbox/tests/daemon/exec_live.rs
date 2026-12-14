//! Unit and `in_worker` integration tests for live `workspace.exec` output
//! streaming (#1193): bounded 512 KiB queue, non-blocking pipe loop, per-stream
//! fallback from spool/inline offset, zero duplicates, and non-live parity.
use layerfs_home::disk;
use layerfs_home::json::print;
use layerfs_home::reply::outcome::Outcome;
use layerfs_protocol::sdk::SdkValue;
use layerfs_sandbox::deploy::Choice;
use layerfs_sandbox::exec::live::{LiveChannel, LiveWriter, LIVE_QUEUE_BYTES};
use layerfs_sandbox::exec::output::{self, Place, Spool, INLINE};
use layerfs_sandbox::route::machine::send::in_worker;
use layerfs_sandbox::route::machine::{encode, Call, Host, Message, Sent};
use layerfs_store::admin::record::store::StoreRecord;
use layerfs_store::data::project::record::project::ProjectRecord;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

fn tempdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "lfs-exec-live-{tag}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn sent_exec(live: bool, workspace: Option<&str>) -> Sent {
    Sent {
        call: Call::Exec {
            path: Some("/w".to_owned()),
            directory: Some("/w".to_owned()),
            command: Some("echo hi".to_owned()),
            cwd: None,
            env: Vec::new(),
            stdin: None,
            exec_id: Some("exec-0000000000000001".to_owned()),
            workspace: workspace.map(str::to_owned),
            tag: None,
            caller: Some("test_caller".to_owned()),
            live,
        },
        message: Message::Absent,
        sandbox: Some("s1".to_owned()),
        store: String::new(),
        project: String::new(),
        store_record: StoreRecord::from_record("", SdkValue::Null),
        project_record: ProjectRecord::from_record("", "", SdkValue::Null),
        choice: Choice {
            image: None,
            platform: None,
            archive: None,
        },
        postgresql: None,
        machine: None,
        reach_hint: None,
        others: Vec::new(),
        scope: None,
    }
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

#[test]
fn live_channel_bounds_at_512kib_coalesces_and_keeps_control_events() {
    let channel = LiveChannel::new();
    // Fill exactly to LIVE_QUEUE_BYTES (512 KiB) in 4 KiB writes
    let chunk = vec![b'a'; 4096];
    let count = LIVE_QUEUE_BYTES / chunk.len();
    for _ in 0..count {
        assert!(channel.offer_output("stdout", &chunk));
    }
    // One more byte refuses immediately without blocking
    assert!(!channel.offer_output("stdout", b"x"));
    // Control events (such as exec_started) bypass output backpressure
    channel.send_control(SdkValue::map([("exec_started", SdkValue::Bool(true))]));
    channel.close();

    let mut total = 0usize;
    let mut saw_control = false;
    let mut chunks = 0usize;
    while let Some(event) = channel.recv() {
        if event.get("exec_started").is_some() {
            saw_control = true;
            continue;
        }
        let (stream, bytes) = chunk_bytes(&event).expect("output event");
        assert_eq!(stream, "stdout");
        total += bytes.len();
        chunks += 1;
    }
    assert_eq!(total, LIVE_QUEUE_BYTES);
    assert!(saw_control, "control event must bypass output backpressure");
    // 512 KiB coalesced into 64 KiB chunks => 8 chunks (far fewer than 128)
    assert_eq!(chunks, LIVE_QUEUE_BYTES / (64 * 1024));
}

#[test]
fn live_writer_latches_fallback_independently_per_stream() {
    let channel = Arc::new(LiveChannel::with_limit(1024));
    let mut out = LiveWriter::new("stdout", Arc::clone(&channel));
    let mut err = LiveWriter::new("stderr", Arc::clone(&channel));

    out.offer(&vec![b'o'; 600]);
    assert!(!out.fell_back());
    assert_eq!(out.sent(), 600);

    // Next 600 bytes exceed 1024 limit -> stdout latches fallback
    out.offer(&vec![b'o'; 600]);
    assert!(out.fell_back());
    assert_eq!(out.sent(), 600);

    // Drain the 600 queued bytes; stdout stays latched, stderr still delivers live
    let first = channel.recv().unwrap();
    assert_eq!(
        chunk_bytes(&first),
        Some(("stdout", vec![b'o'; 600].as_slice()))
    );

    out.offer(b"more-out");
    assert_eq!(out.sent(), 600, "stdout must not skip ahead after fallback");

    err.offer(b"err-live");
    assert!(!err.fell_back());
    assert_eq!(err.sent(), 8);
    channel.close();

    let second = channel.recv().unwrap();
    assert_eq!(
        chunk_bytes(&second),
        Some(("stderr", b"err-live".as_slice()))
    );
    assert!(channel.recv().is_none());
}

#[test]
fn host_frame_omits_live_when_false_and_encodes_when_true() {
    let off = encode(&sent_exec(false, None)).unwrap();
    assert!(
        !print(&off).contains("\"live\""),
        "default exec frame must omit live: {}",
        print(&off)
    );
    let on = encode(&sent_exec(true, None)).unwrap();
    assert!(
        print(&on).contains("\"live\":true"),
        "live exec frame must encode live:true: {}",
        print(&on)
    );
}

// One static gate for in_worker's `fn(Host, Call) -> Outcome` runner pointer.
struct Gate {
    lock: Mutex<bool>,
    wake: Condvar,
}

impl Gate {
    fn new() -> Self {
        Self {
            lock: Mutex::new(false),
            wake: Condvar::new(),
        }
    }
    fn open(&self) {
        let mut ready = self.lock.lock().unwrap();
        *ready = true;
        self.wake.notify_all();
    }
    fn wait(&self, timeout: Duration) -> bool {
        let ready = self.lock.lock().unwrap();
        let (guard, _) = self
            .wake
            .wait_timeout_while(ready, timeout, |open| !*open)
            .unwrap();
        *guard
    }
}

fn live_exec_fields(stdout: Spool, stderr: Spool) -> Outcome {
    let mut fields = vec![
        ("exit_code", SdkValue::Int(0)),
        ("cancelled", SdkValue::Bool(false)),
        ("output_held", SdkValue::Bool(false)),
    ];
    fields.extend(output::fields(stdout, stderr)?);
    Ok(SdkValue::Map(
        fields.into_iter().map(|(k, v)| (k.to_owned(), v)).collect(),
    ))
}

#[test]
fn in_worker_live_exec_delivers_incrementally_before_exit_without_duplicates() {
    static EARLY_SEEN: OnceLock<Gate> = OnceLock::new();
    let gate = EARLY_SEEN.get_or_init(Gate::new);

    fn runner(host: Host, call: Call) -> Outcome {
        let Call::Exec { live: true, .. } = call else {
            panic!("expected live Call::Exec");
        };
        let relay = host.relay.expect("live relay channel");
        let mut stdout = Spool::new(None).with_live("stdout", Arc::clone(&relay));
        let mut stderr = Spool::new(None).with_live("stderr", relay);
        stdout.write_all(b"early\n").unwrap();
        stderr.write_all(b"warn\n").unwrap();
        // Wait until the caller's event callback proves it observed `early\n`
        // while this runner is still alive.
        assert!(
            EARLY_SEEN.get().unwrap().wait(Duration::from_secs(5)),
            "early chunk did not arrive live before runner exited"
        );
        stdout.write_all(b"late\n").unwrap();
        live_exec_fields(stdout, stderr)
    }

    let root = tempdir("in-worker-live");
    let _ = disk::open(&root).unwrap();
    let mut out_bytes = Vec::new();
    let mut err_bytes = Vec::new();
    let mut saw_early_live = false;
    let out = in_worker(
        &root,
        sent_exec(true, None),
        &mut |event| {
            if let Some((stream, bytes)) = chunk_bytes(&event) {
                match stream {
                    "stdout" => {
                        out_bytes.extend_from_slice(bytes);
                        if out_bytes.starts_with(b"early\n") && !saw_early_live {
                            saw_early_live = true;
                            gate.open();
                        }
                    }
                    "stderr" => err_bytes.extend_from_slice(bytes),
                    other => panic!("unexpected stream {other}"),
                }
            }
        },
        runner,
    )
    .unwrap();

    assert!(saw_early_live);
    assert_eq!(out_bytes, b"early\nlate\n", "no duplicate replay allowed");
    assert_eq!(err_bytes, b"warn\n");
    assert_eq!(out.get_text("stdout"), Some("early\nlate\n"));
    assert_eq!(out.get_text("stderr"), Some("warn\n"));
    assert!(out.get_bool("live_streamed"));
    assert!(out.get("stdoutLiveSent").is_none());
    assert!(out.get("stderrLiveSent").is_none());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn in_worker_live_exec_slow_consumer_spilled_fallback_has_no_loss_or_duplicates() {
    static RUNNER_DONE: OnceLock<Gate> = OnceLock::new();
    let runner_done = RUNNER_DONE.get_or_init(Gate::new);
    const TOTAL: usize = INLINE + 512 * 1024 + 137; // ~1.5 MiB (> INLINE, spills to disk)

    fn expected_payload() -> Vec<u8> {
        (0..TOTAL).map(|i| b'a' + (i % 26) as u8).collect()
    }

    fn runner(host: Host, _call: Call) -> Outcome {
        let relay = host.relay.expect("live relay channel");
        let place = Place {
            folder: host.home.join("exec-spill-test"),
            exec: "exec-spill-1".to_owned(),
        };
        let mut stdout = Spool::at(Some(&place), "stdout").with_live("stdout", Arc::clone(&relay));
        let stderr = Spool::at(Some(&place), "stderr").with_live("stderr", relay);
        let payload = expected_payload();
        let started = Instant::now();
        for chunk in payload.chunks(8192) {
            stdout.write_all(chunk).unwrap();
        }
        // Writing 1.5 MiB must not block on the slow consumer holding the first chunk
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "pipe/spool loop blocked on slow consumer: {:?}",
            started.elapsed()
        );
        let live_sent = stdout.live_sent().unwrap();
        assert!(
            live_sent < TOTAL as u64,
            "expected slow-consumer fallback before full {TOTAL} bytes, got live_sent={live_sent}"
        );
        let res = live_exec_fields(stdout, stderr);
        RUNNER_DONE.get().unwrap().open();
        res
    }

    let root = tempdir("in-worker-spill-fallback");
    let _ = disk::open(&root).unwrap();
    let mut received = Vec::new();
    let mut blocked_once = false;
    let out = in_worker(
        &root,
        sent_exec(true, None),
        &mut |event| {
            if let Some(("stdout", bytes)) = chunk_bytes(&event) {
                if !blocked_once {
                    blocked_once = true;
                    // Hold the consumer until the runner has written all 1.5 MiB and returned!
                    assert!(
                        runner_done.wait(Duration::from_secs(5)),
                        "runner blocked waiting for slow consumer"
                    );
                }
                received.extend_from_slice(bytes);
            }
        },
        runner,
    )
    .unwrap();

    let expected = expected_payload();
    assert_eq!(received.len(), expected.len(), "byte count mismatch");
    assert_eq!(
        received, expected,
        "spilled fallback must match byte-for-byte"
    );
    assert_eq!(out.get("stdout"), Some(&SdkValue::Null));
    assert_eq!(out.get_int("stdoutBytes"), Some(TOTAL as i64));
    assert!(out.get_bool("streamed"));
    assert!(out.get_bool("live_streamed"));
    let tail = out.get_text("stdoutTail").expect("1 MiB tail preserved");
    assert_eq!(tail.len(), INLINE);
    assert_eq!(tail.as_bytes(), &expected[TOTAL - INLINE..]);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn in_worker_live_exec_slow_consumer_inline_fallback_splits_utf8_safely() {
    static INLINE_RUNNER_DONE: OnceLock<Gate> = OnceLock::new();
    let runner_done = INLINE_RUNNER_DONE.get_or_init(Gate::new);

    fn expected_utf8() -> Vec<u8> {
        // 3-byte UTF-8 characters totaling ~700 KiB (> 512 KiB live queue, <= 1 MiB INLINE)
        let unit = "中文字"; // 9 bytes
        let mut buf = Vec::with_capacity(720_000);
        while buf.len() + unit.len() <= 720_000 {
            buf.extend_from_slice(unit.as_bytes());
        }
        buf
    }

    fn runner(host: Host, _call: Call) -> Outcome {
        let relay = host.relay.expect("live relay channel");
        let mut stdout = Spool::new(None).with_live("stdout", Arc::clone(&relay));
        let stderr = Spool::new(None).with_live("stderr", relay);
        let payload = expected_utf8();
        for chunk in payload.chunks(8192) {
            stdout.write_all(chunk).unwrap();
        }
        assert!(stdout.live_sent().unwrap() < payload.len() as u64);
        let res = live_exec_fields(stdout, stderr);
        INLINE_RUNNER_DONE.get().unwrap().open();
        res
    }

    let root = tempdir("in-worker-inline-fallback");
    let _ = disk::open(&root).unwrap();
    let mut received = Vec::new();
    let mut blocked_once = false;
    let out = in_worker(
        &root,
        sent_exec(true, None),
        &mut |event| {
            if let Some(("stdout", bytes)) = chunk_bytes(&event) {
                if !blocked_once {
                    blocked_once = true;
                    assert!(runner_done.wait(Duration::from_secs(5)));
                }
                received.extend_from_slice(bytes);
            }
        },
        runner,
    )
    .unwrap();

    let expected = expected_utf8();
    assert_eq!(received.len(), expected.len());
    assert_eq!(received, expected);
    assert_eq!(
        out.get_text("stdout").unwrap().as_bytes(),
        expected.as_slice()
    );
    assert!(out.get_bool("live_streamed"));
    assert!(!out.get_bool("streamed"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn in_worker_non_live_exec_leaves_relay_absent_and_behavior_unchanged() {
    fn runner(host: Host, call: Call) -> Outcome {
        let Call::Exec { live: false, .. } = call else {
            panic!("expected non-live Call::Exec");
        };
        assert!(
            host.relay.is_none(),
            "non-live exec with no caller-kept record needs no relay"
        );
        let mut stdout = Spool::new(None);
        let stderr = Spool::new(None);
        stdout.write_all(b"post-exit\n").unwrap();
        live_exec_fields(stdout, stderr)
    }

    let root = tempdir("in-worker-non-live");
    let _ = disk::open(&root).unwrap();
    let mut events = Vec::new();
    let out = in_worker(
        &root,
        sent_exec(false, None),
        &mut |event| events.push(event),
        runner,
    )
    .unwrap();

    assert!(
        events.is_empty(),
        "inline non-live exec emits no events inside drain"
    );
    assert_eq!(out.get_text("stdout"), Some("post-exit\n"));
    assert!(!out.get_bool("live_streamed"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn in_worker_live_exec_callback_panic_releases_spilled_output_entry() {
    static REGISTERED_ID: OnceLock<String> = OnceLock::new();
    const TOTAL: usize = INLINE + 64 * 1024;

    fn runner(host: Host, _call: Call) -> Outcome {
        let relay = host.relay.expect("live relay channel");
        let mut stdout = Spool::new(None).with_live("stdout", Arc::clone(&relay));
        let stderr = Spool::new(None).with_live("stderr", relay);
        let chunk = [b'x'; 8192];
        let mut written = 0usize;
        while written < TOTAL {
            let n = chunk.len().min(TOTAL - written);
            stdout.write_all(&chunk[..n]).unwrap();
            written += n;
        }
        let res = live_exec_fields(stdout, stderr);
        if let Ok(out) = &res {
            let id = out
                .get_text("output")
                .expect("spilled output must register an id");
            let _ = REGISTERED_ID.set(id.to_owned());
        }
        res
    }

    let root = tempdir("in-worker-live-callback-panic");
    let _ = disk::open(&root).unwrap();
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = in_worker(
            &root,
            sent_exec(true, None),
            &mut |event| {
                if chunk_bytes(&event).is_some() {
                    panic!("simulated callback panic during live chunk");
                }
            },
            runner,
        );
    }));
    assert!(caught.is_err(), "expected callback panic to propagate");

    let id = REGISTERED_ID
        .get()
        .expect("runner must have registered spilled output");
    let mut page = [0u8; 64];
    let readable = output::page(id, "stdout", 0, &mut page).is_ok();
    let leaked = output::release(id).unwrap();
    assert!(
        !readable && !leaked,
        "spilled output entry {id} leaked after live callback panic (readable={readable}, leaked={leaked})"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn in_worker_drain_emit_panic_releases_spilled_output_entry() {
    static DRAIN_RUNNER_DONE: OnceLock<Gate> = OnceLock::new();
    static DRAIN_REGISTERED_ID: OnceLock<String> = OnceLock::new();
    static DRAIN_LIVE_SENT: AtomicU64 = AtomicU64::new(0);
    let runner_done = DRAIN_RUNNER_DONE.get_or_init(Gate::new);
    const TOTAL: usize = INLINE + 64 * 1024;

    fn runner(host: Host, _call: Call) -> Outcome {
        let relay = host.relay.expect("live relay channel");
        let mut stdout = Spool::new(None).with_live("stdout", Arc::clone(&relay));
        let stderr = Spool::new(None).with_live("stderr", relay);
        let chunk = [b'y'; 8192];
        let mut written = 0usize;
        while written < TOTAL {
            let n = chunk.len().min(TOTAL - written);
            stdout.write_all(&chunk[..n]).unwrap();
            written += n;
        }
        let live_sent = stdout.live_sent().unwrap();
        assert!(
            live_sent < TOTAL as u64,
            "expected slow-consumer fallback before drain, got live_sent={live_sent}"
        );
        DRAIN_LIVE_SENT.store(live_sent, Ordering::Release);
        let res = live_exec_fields(stdout, stderr);
        if let Ok(out) = &res {
            let id = out
                .get_text("output")
                .expect("spilled output must register an id");
            let _ = DRAIN_REGISTERED_ID.set(id.to_owned());
        }
        DRAIN_RUNNER_DONE.get().unwrap().open();
        res
    }

    let root = tempdir("in-worker-drain-emit-panic");
    let _ = disk::open(&root).unwrap();
    let mut blocked_once = false;
    let mut seen_bytes = 0u64;
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = in_worker(
            &root,
            sent_exec(true, None),
            &mut |event| {
                if let Some(("stdout", bytes)) = chunk_bytes(&event) {
                    if !blocked_once {
                        blocked_once = true;
                        assert!(
                            runner_done.wait(Duration::from_secs(5)),
                            "runner blocked waiting for slow consumer"
                        );
                    }
                    seen_bytes += bytes.len() as u64;
                    let live_sent = DRAIN_LIVE_SENT.load(Ordering::Acquire);
                    if seen_bytes > live_sent {
                        panic!("simulated emit panic during drain replay");
                    }
                }
            },
            runner,
        );
    }));
    assert!(caught.is_err(), "expected drain emit panic to propagate");

    let id = DRAIN_REGISTERED_ID
        .get()
        .expect("runner must have registered spilled output");
    let mut page = [0u8; 64];
    let readable = output::page(id, "stdout", 0, &mut page).is_ok();
    let leaked = output::release(id).unwrap();
    assert!(
        !readable && !leaked,
        "spilled output entry {id} leaked after drain emit panic (readable={readable}, leaked={leaked})"
    );
    let _ = std::fs::remove_dir_all(&root);
}
