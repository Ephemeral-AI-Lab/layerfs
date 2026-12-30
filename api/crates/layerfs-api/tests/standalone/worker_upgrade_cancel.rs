//! Each call's stop request belongs only to that call (#225 step 4):
//! requesting stop on one `Events` stops only that call (`Stopped`) and
//! does not affect another `upgrade` call on its own `Events`.
// Exercises the Unix worker server and its Store operations.
#![cfg(unix)]
#[path = "../support/root.rs"]
mod root;
#[path = "../support/worker_store.rs"]
mod worker_store;

use layerfs_home::names::StoreName;
use layerfs_home::reply::events::{Events, Stop};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use worker_store::placed;

fn upgrade(home: &std::path::Path, stop: Stop) -> Result<SdkValue, SdkRefusal> {
    let mut sink = |_| {};
    let name = StoreName::parse("shop").unwrap();
    layerfs_store::admin::with_users::upgrade(
        home,
        &mut Events::with_stop(&mut sink, stop),
        &name,
        &layerfs_sandbox::users::STORE,
    )
}

#[test]
fn a_stop_belongs_only_to_its_call() {
    let fixture = placed("stop-isolated", |listener, root| {
        std::thread::spawn(move || {
            layerfs_api::worker::serve::serve(listener, worker_store::SECRET.into(), root)
        });
    });
    let stop = Stop::new();
    stop.request();
    let refusal = upgrade(&fixture.home, stop).unwrap_err();
    assert_eq!(refusal.code, "Stopped", "{refusal:?}");
    // another call with its own unrequested stop proceeds normally
    let next = upgrade(&fixture.home, Stop::new());
    assert!(
        !matches!(&next, Err(refusal) if refusal.code == "Stopped"),
        "{next:?}"
    );
    fixture.remove();
}

#[test]
fn non_stoppable_and_stoppable_calls_honor_per_call_stop_and_isolate() {
    use layerfs_home::names::HOST_MACHINE;

    let fixture = placed("stop-surface", |listener, root| {
        std::thread::spawn(move || {
            layerfs_api::worker::serve::serve(listener, worker_store::SECRET.into(), root)
        });
    });
    let root_path = crate::root::root_of(&fixture.home);

    // 1. Pre-requested stop on a non-stoppable call returns Stopped immediately.
    let pre = layerfs_api::Stop::new();
    pre.request();
    let non_stoppable = layerfs_api::call_with_stop(
        Some(root_path),
        "store.list",
        SdkValue::map([]),
        &mut |_| {},
        &pre,
    )
    .unwrap_err();
    assert_eq!(non_stoppable.code, "Stopped", "{non_stoppable:?}");
    assert_eq!(non_stoppable.detail.get("phase"), Some(&SdkValue::Null));
    assert_eq!(
        non_stoppable.detail.get("committed"),
        Some(&SdkValue::Bool(false))
    );
    assert_eq!(non_stoppable.detail.get("where"), Some(&SdkValue::Null));

    // 2. project.init with a >8 MiB file stopped during `send` cleans up, then succeeds.
    let src = worker_store::folder(&fixture.scratch, 9 * 1024 * 1024);
    let src_dir = src.display().to_string();
    let stop_init = layerfs_api::Stop::new();
    let refused_init = layerfs_api::call_with_stop(
        Some(root_path),
        "project.init",
        SdkValue::map([
            ("project", SdkValue::text("shop/api")),
            ("folder", SdkValue::text(&src_dir)),
        ]),
        &mut |ev| {
            if ev.get("progress").and_then(|p| p.get_text("phase")) == Some("send") {
                stop_init.request();
            }
        },
        &stop_init,
    )
    .unwrap_err();
    assert_eq!(refused_init.code, "Stopped", "{refused_init:?}");
    assert_eq!(refused_init.detail.get_text("phase"), Some("send"));
    assert_eq!(
        refused_init.detail.get("committed"),
        Some(&SdkValue::Bool(false))
    );
    assert_eq!(refused_init.detail.get_text("where"), Some("box"));

    layerfs_api::call(
        Some(root_path),
        "project.init",
        SdkValue::map([
            ("project", SdkValue::text("shop/api")),
            ("folder", SdkValue::text(&src_dir)),
        ]),
        &mut |_| {},
    )
    .unwrap();

    // 3. project.export concurrent two-call isolation + cleanup.
    let exp_a = fixture.scratch.join("export-a");
    let exp_b = fixture.scratch.join("export-b");
    let exp_a_dir = exp_a.display().to_string();
    let exp_b_dir = exp_b.display().to_string();
    let (res_a, res_b) = std::thread::scope(|s| {
        let ha = s.spawn(|| {
            let stop_a = layerfs_api::Stop::new();
            layerfs_api::call_with_stop(
                Some(root_path),
                "project.export",
                SdkValue::map([
                    ("project", SdkValue::text("shop/api")),
                    ("destination", SdkValue::text(&exp_a_dir)),
                ]),
                &mut |ev| {
                    if ev.get("progress").and_then(|p| p.get_text("phase")) == Some("export") {
                        stop_a.request();
                    }
                },
                &stop_a,
            )
        });
        let hb = s.spawn(|| {
            let stop_b = layerfs_api::Stop::new();
            layerfs_api::call_with_stop(
                Some(root_path),
                "project.export",
                SdkValue::map([
                    ("project", SdkValue::text("shop/api")),
                    ("destination", SdkValue::text(&exp_b_dir)),
                ]),
                &mut |_| {},
                &stop_b,
            )
        });
        (ha.join().unwrap(), hb.join().unwrap())
    });
    let err_a = res_a.unwrap_err();
    assert_eq!(err_a.code, "Stopped", "{err_a:?}");
    assert_eq!(err_a.detail.get("committed"), Some(&SdkValue::Bool(false)));
    assert_eq!(err_a.detail.get("where"), Some(&SdkValue::Null));
    res_b.unwrap();
    assert!(exp_b.join("src/big.bin").exists());

    // 4. store.compact: pre-stop on worker returns Stopped (`mark`), then
    //    local compaction after dead writes stops deterministically in `mark`.
    let pre_compact = layerfs_api::Stop::new();
    pre_compact.request();
    let refused_compact = layerfs_api::call_with_stop(
        Some(root_path),
        "store.compact",
        SdkValue::map([("store", SdkValue::text("shop"))]),
        &mut |_| {},
        &pre_compact,
    )
    .unwrap_err();
    assert_eq!(refused_compact.code, "Stopped", "{refused_compact:?}");
    assert_eq!(refused_compact.detail.get_text("phase"), Some("mark"));
    assert_eq!(
        refused_compact.detail.get("committed"),
        Some(&SdkValue::Bool(false))
    );
    assert_eq!(refused_compact.detail.get_text("where"), Some("box"));
    layerfs_api::call(
        Some(root_path),
        "store.compact",
        SdkValue::map([("store", SdkValue::text("shop"))]),
        &mut |_| {},
    )
    .unwrap();

    // Local store compaction stopped from on_progress at `mark`
    layerfs_api::call(
        Some(root_path),
        "store.create",
        SdkValue::map([("name", SdkValue::text("localshop"))]),
        &mut |_| {},
    )
    .unwrap();
    layerfs_api::call(
        Some(root_path),
        "project.init",
        SdkValue::map([
            ("project", SdkValue::text("localshop/api")),
            ("folder", SdkValue::text(&src_dir)),
        ]),
        &mut |_| {},
    )
    .unwrap();
    let stop_local_compact = layerfs_api::Stop::new();
    let refused_local = layerfs_api::call_with_stop(
        Some(root_path),
        "store.compact",
        SdkValue::map([("store", SdkValue::text("localshop"))]),
        &mut |ev| {
            if ev.get("progress").and_then(|p| p.get_text("phase")) == Some("mark") {
                stop_local_compact.request();
            }
        },
        &stop_local_compact,
    )
    .unwrap_err();
    assert_eq!(refused_local.code, "Stopped", "{refused_local:?}");
    assert_eq!(refused_local.detail.get_text("phase"), Some("mark"));
    assert_eq!(
        refused_local.detail.get("committed"),
        Some(&SdkValue::Bool(false))
    );
    assert_eq!(refused_local.detail.get_text("where"), Some(HOST_MACHINE));

    // 5. store.move stopped during `send` (`where: "box"`, `committed: false`),
    //    then stopped during `retire` (`where: HOST_MACHINE`, `committed: true`).
    let stop_send = layerfs_api::Stop::new();
    let refused_send = layerfs_api::call_with_stop(
        Some(root_path),
        "store.move",
        SdkValue::map([
            ("store", SdkValue::text("shop")),
            ("machine", SdkValue::text(HOST_MACHINE)),
        ]),
        &mut |ev| {
            if ev.get("progress").and_then(|p| p.get_text("phase")) == Some("send") {
                stop_send.request();
            }
        },
        &stop_send,
    )
    .unwrap_err();
    assert_eq!(refused_send.code, "Stopped", "{refused_send:?}");
    assert_eq!(refused_send.detail.get_text("phase"), Some("send"));
    assert_eq!(
        refused_send.detail.get("committed"),
        Some(&SdkValue::Bool(false))
    );
    assert_eq!(refused_send.detail.get_text("where"), Some("box"));

    let stop_retire = layerfs_api::Stop::new();
    let refused_retire = layerfs_api::call_with_stop(
        Some(root_path),
        "store.move",
        SdkValue::map([
            ("store", SdkValue::text("shop")),
            ("machine", SdkValue::text(HOST_MACHINE)),
        ]),
        &mut |ev| {
            if ev.get("progress").and_then(|p| p.get_text("phase")) == Some("retire") {
                stop_retire.request();
            }
        },
        &stop_retire,
    )
    .unwrap_err();
    assert_eq!(refused_retire.code, "Stopped", "{refused_retire:?}");
    assert_eq!(refused_retire.detail.get_text("phase"), Some("retire"));
    assert_eq!(
        refused_retire.detail.get("committed"),
        Some(&SdkValue::Bool(true))
    );
    assert_eq!(refused_retire.detail.get_text("where"), Some(HOST_MACHINE));

    // 6. backup.create & backup.restore honor per-call stop at check/hash.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let s3_addr = listener.local_addr().unwrap();
    let s3_endpoint = format!("http://{s3_addr}");
    let s3_done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let s3_flag = std::sync::Arc::clone(&s3_done);
    let s3_thread = std::thread::spawn(move || {
        use std::io::{BufRead, BufReader, Read, Write};
        while !s3_flag.load(std::sync::atomic::Ordering::Acquire) {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            if s3_flag.load(std::sync::atomic::Ordering::Acquire) {
                break;
            }
            let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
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
            let len: u64 = head
                .lines()
                .find_map(|l| {
                    l.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .map(|v| v.trim().to_owned())
                })
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            let _ = std::io::copy(&mut reader.take(len), &mut std::io::sink());
            let body = if req.starts_with("GET ") && req.contains("list-type=2") {
                "<ListBucketResult><IsTruncated>false</IsTruncated></ListBucketResult>"
            } else {
                ""
            };
            let status = if req.starts_with("HEAD ") && !req.contains("restorable") {
                "404 Not Found"
            } else {
                "200 OK"
            };
            let reply = format!(
                "HTTP/1.1 {status}\r\ncontent-length: {}\r\netag: \"e\"\r\nconnection: close\r\n\r\n{body}",
                if req.starts_with("HEAD ") { 64 } else { body.len() }
            );
            let _ = stream.write_all(reply.as_bytes());
        }
    });
    layerfs_home::disk::write_record(
        &layerfs_home::disk::paths::bucket_record(&fixture.home, "b1"),
        &SdkValue::map([
            ("name", SdkValue::text("b1")),
            ("provider", SdkValue::text("minio")),
            ("endpoint", SdkValue::text(&s3_endpoint)),
            ("bucket", SdkValue::text("bucket")),
            ("prefix", SdkValue::text("prefix")),
            ("region", SdkValue::text("us-east-1")),
            ("access_key", SdkValue::text("k")),
        ]),
    )
    .unwrap();
    layerfs_api::home::secrets::save_secret(
        &fixture.home,
        "bucket",
        "b1",
        &SdkValue::map([("secret", SdkValue::text("s3cret"))]),
    )
    .unwrap();

    let stop_bcreate = layerfs_api::Stop::new();
    let refused_bcreate = layerfs_api::call_with_stop(
        Some(root_path),
        "backup.create",
        SdkValue::map([
            ("store", SdkValue::text("localshop")),
            ("bucket", SdkValue::text("b1")),
        ]),
        &mut |ev| {
            if ev.get("progress").and_then(|p| p.get_text("phase")) == Some("hash") {
                stop_bcreate.request();
            }
        },
        &stop_bcreate,
    )
    .unwrap_err();
    assert_eq!(refused_bcreate.code, "Stopped", "{refused_bcreate:?}");
    assert_eq!(refused_bcreate.detail.get_text("phase"), Some("hash"));
    assert_eq!(
        refused_bcreate.detail.get("committed"),
        Some(&SdkValue::Bool(false))
    );
    assert_eq!(refused_bcreate.detail.get_text("where"), Some(HOST_MACHINE));

    let stop_brestore = layerfs_api::Stop::new();
    let refused_brestore = layerfs_api::call_with_stop(
        Some(root_path),
        "backup.restore",
        SdkValue::map([
            ("bucket", SdkValue::text("b1")),
            ("file", SdkValue::text("restorable")),
            ("store", SdkValue::text("restored")),
        ]),
        &mut |ev| {
            if ev.get("progress").and_then(|p| p.get_text("phase")) == Some("check") {
                stop_brestore.request();
            }
        },
        &stop_brestore,
    )
    .unwrap_err();
    assert_eq!(refused_brestore.code, "Stopped", "{refused_brestore:?}");
    assert_eq!(refused_brestore.detail.get_text("phase"), Some("check"));
    assert_eq!(
        refused_brestore.detail.get("committed"),
        Some(&SdkValue::Bool(false))
    );
    assert_eq!(
        refused_brestore.detail.get_text("where"),
        Some(HOST_MACHINE)
    );
    s3_done.store(true, std::sync::atomic::Ordering::Release);
    let _ = std::net::TcpStream::connect_timeout(&s3_addr, std::time::Duration::from_secs(1));
    let _ = s3_thread.join();

    layerfs_api::close_idle(std::time::Duration::ZERO);
    fixture.remove();
}

#[test]
fn successful_calls_clear_only_same_call_last_op() {
    use layerfs_home::disk::{paths, read_record, write_record};

    let scratch = worker_store::scratch("clear-last-op");
    let home = scratch.join("home");
    let root_path = crate::root::made(&home);
    let src = worker_store::folder(&scratch, 1024);
    let src_dir = src.display().to_string();

    layerfs_api::call(
        Some(root_path),
        "store.create",
        SdkValue::map([("name", SdkValue::text("localshop"))]),
        &mut |_| {},
    )
    .unwrap();
    layerfs_api::call(
        Some(root_path),
        "project.init",
        SdkValue::map([
            ("project", SdkValue::text("localshop/api")),
            ("folder", SdkValue::text(&src_dir)),
        ]),
        &mut |_| {},
    )
    .unwrap();

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let s3_addr = listener.local_addr().unwrap();
    let s3_endpoint = format!("http://{s3_addr}");
    let s3_done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let s3_flag = std::sync::Arc::clone(&s3_done);
    let s3_thread = std::thread::spawn(move || {
        use std::io::{BufRead, BufReader, Read, Write};
        while !s3_flag.load(std::sync::atomic::Ordering::Acquire) {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            if s3_flag.load(std::sync::atomic::Ordering::Acquire) {
                break;
            }
            let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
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
            let len: u64 = head
                .lines()
                .find_map(|l| {
                    l.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .map(|v| v.trim().to_owned())
                })
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            let _ = std::io::copy(&mut reader.take(len), &mut std::io::sink());
            let status = if req.starts_with("HEAD ") {
                "404 Not Found"
            } else {
                "200 OK"
            };
            let reply = format!(
                "HTTP/1.1 {status}\r\ncontent-length: 0\r\netag: \"e\"\r\nconnection: close\r\n\r\n"
            );
            let _ = stream.write_all(reply.as_bytes());
        }
    });

    layerfs_home::disk::write_record(
        &paths::bucket_record(&home, "b1"),
        &SdkValue::map([
            ("name", SdkValue::text("b1")),
            ("provider", SdkValue::text("minio")),
            ("endpoint", SdkValue::text(&s3_endpoint)),
            ("bucket", SdkValue::text("bucket")),
            ("prefix", SdkValue::text("prefix")),
            ("region", SdkValue::text("us-east-1")),
            ("access_key", SdkValue::text("k")),
        ]),
    )
    .unwrap();
    layerfs_api::home::secrets::save_secret(
        &home,
        "bucket",
        "b1",
        &SdkValue::map([("secret", SdkValue::text("s3cret"))]),
    )
    .unwrap();

    let rec_path = paths::store_record(&home, "localshop");
    let set_dead_op = |name: &str, phase: &str| {
        let mut rec = read_record(&rec_path).unwrap().unwrap();
        let dead = SdkValue::map([
            ("id", SdkValue::text(format!("op-dead-{name}"))),
            ("name", SdkValue::text(name)),
            ("phase", SdkValue::text(phase)),
            (
                "args",
                SdkValue::map([
                    ("bucket", SdkValue::text("b1")),
                    ("file", SdkValue::text("localshop")),
                ]),
            ),
            ("owner", SdkValue::map([("pid", SdkValue::Int(99_999_999))])),
            ("started", SdkValue::Int(1)),
            ("updated", SdkValue::Int(1)),
            ("uncertain", SdkValue::Bool(false)),
        ]);
        rec = layerfs_home::disk::with_field(rec, "op", dead);
        write_record(&rec_path, &rec).unwrap();
    };
    let last_op_name = || {
        read_record(&rec_path)
            .unwrap()
            .unwrap()
            .get("last_op")
            .and_then(|v| v.get_text("name"))
            .map(str::to_owned)
    };

    // 1. Dead backup.create settles into last_op; store.compact and store.upgrade keep it;
    //    succeeding backup.create clears it.
    set_dead_op("backup.create", "upload");
    layerfs_api::call(
        Some(root_path),
        "store.compact",
        SdkValue::map([("store", SdkValue::text("localshop"))]),
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(last_op_name().as_deref(), Some("backup.create"));

    layerfs_api::call(
        Some(root_path),
        "store.upgrade",
        SdkValue::map([("store", SdkValue::text("localshop"))]),
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(last_op_name().as_deref(), Some("backup.create"));

    layerfs_api::call(
        Some(root_path),
        "backup.create",
        SdkValue::map([
            ("store", SdkValue::text("localshop")),
            ("bucket", SdkValue::text("b1")),
        ]),
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(last_op_name(), None);

    // 2. Dead store.compact settles into last_op; store.upgrade keeps it;
    //    succeeding store.compact clears it.
    set_dead_op("store.compact", "build");
    layerfs_api::call(
        Some(root_path),
        "store.upgrade",
        SdkValue::map([("store", SdkValue::text("localshop"))]),
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(last_op_name().as_deref(), Some("store.compact"));

    layerfs_api::call(
        Some(root_path),
        "store.compact",
        SdkValue::map([("store", SdkValue::text("localshop"))]),
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(last_op_name(), None);

    // 3. Dead store.upgrade settles into last_op; store.compact keeps it;
    //    succeeding store.upgrade (even outcome: current) clears it.
    set_dead_op("store.upgrade", "convert");
    layerfs_api::call(
        Some(root_path),
        "store.compact",
        SdkValue::map([("store", SdkValue::text("localshop"))]),
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(last_op_name().as_deref(), Some("store.upgrade"));

    layerfs_api::call(
        Some(root_path),
        "store.upgrade",
        SdkValue::map([("store", SdkValue::text("localshop"))]),
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(last_op_name(), None);

    s3_done.store(true, std::sync::atomic::Ordering::Release);
    let _ = std::net::TcpStream::connect_timeout(&s3_addr, std::time::Duration::from_secs(1));
    let _ = s3_thread.join();

    layerfs_api::close_idle(std::time::Duration::ZERO);
    let _ = std::fs::remove_dir_all(&scratch);
}

#[cfg(target_os = "linux")]
struct MemS3 {
    endpoint: String,
    addr: std::net::SocketAddr,
    done: std::sync::Arc<std::sync::atomic::AtomicBool>,
    head_after_put: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

// Linux only: the waiter's thread id and its blocked state come from
// `gettid` and `/proc/self/task/<tid>/{stat,wchan}`.
#[cfg(target_os = "linux")]
fn thread_os_tid() -> u64 {
    u64::try_from(unsafe { libc::syscall(libc::SYS_gettid) }).unwrap()
}

#[cfg(target_os = "linux")]
fn wait_until_blocked(
    tid: &std::sync::atomic::AtomicU64,
    ready: impl Fn() -> bool,
    expect_wchan: &[&str],
) {
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let os_tid = tid.load(Ordering::Acquire);
        if os_tid != 0 && ready() {
            let stat_path = format!("/proc/self/task/{os_tid}/stat");
            let wchan_path = format!("/proc/self/task/{os_tid}/wchan");
            let stat = std::fs::read_to_string(&stat_path).unwrap_or_default();
            let state = stat
                .rsplit_once(')')
                .and_then(|(_, rest)| rest.split_whitespace().next())
                .unwrap_or("");
            let wchan = std::fs::read_to_string(&wchan_path).unwrap_or_default();
            if state == "S" && expect_wchan.iter().any(|name| wchan.contains(name)) {
                return;
            }
        }
        assert!(
            Instant::now() < deadline,
            "thread did not enter blocked state {expect_wchan:?}"
        );
        std::thread::yield_now();
    }
}

/// Reports each PUT's key, then waits for a release before replying.
#[cfg(target_os = "linux")]
type PutGate = (
    std::sync::mpsc::Sender<String>,
    std::sync::Arc<std::sync::Mutex<std::sync::mpsc::Receiver<()>>>,
);

#[cfg(target_os = "linux")]
impl MemS3 {
    fn start(put_gate: Option<PutGate>) -> Self {
        use std::collections::HashMap;
        use std::io::{BufRead, BufReader, Read, Write};
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc, Mutex,
        };

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let endpoint = format!("http://{addr}");
        let done = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&done);
        let put_replied_flag = Arc::new(AtomicBool::new(false));
        let head_after_put = Arc::new(AtomicBool::new(false));
        let head_after_put_flag = Arc::clone(&head_after_put);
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
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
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
                let _ = std::io::copy(&mut reader.take(len), &mut body_buf);

                if method == "PUT" {
                    objects
                        .lock()
                        .unwrap()
                        .insert(key.to_owned(), (body_buf, meta));
                    if let Some((tx, rx)) = &put_gate {
                        let _ = tx.send(key.to_owned());
                        let _ = rx
                            .lock()
                            .unwrap()
                            .recv_timeout(std::time::Duration::from_secs(10));
                    }
                    let reply = "HTTP/1.1 200 OK\r\ncontent-length: 0\r\netag: \"e\"\r\nconnection: close\r\n\r\n";
                    let _ = stream.write_all(reply.as_bytes());
                    let _ = stream.flush();
                    put_replied_flag.store(true, Ordering::Release);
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
                    let _ = stream.flush();
                    if put_replied_flag.load(Ordering::Acquire) {
                        head_after_put_flag.store(true, Ordering::Release);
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
                } else {
                    let _ = stream.write_all(
                        b"HTTP/1.1 405 Method Not Allowed\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                    );
                }
            }
        });
        Self {
            endpoint,
            addr,
            done,
            head_after_put,
            thread: Some(thread),
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for MemS3 {
    fn drop(&mut self) {
        self.done.store(true, std::sync::atomic::Ordering::Release);
        let _ = std::net::TcpStream::connect_timeout(&self.addr, std::time::Duration::from_secs(1));
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn backup_restore_install_advances_op_and_lock_waits_wake_on_stop() {
    use layerfs_home::disk::{paths, read_record, write_record};
    use layerfs_home::names::HOST_MACHINE;
    use std::sync::{mpsc, Arc};
    use std::time::{Duration, Instant};

    let scratch = worker_store::scratch("restore-install-stop");
    let home = scratch.join("home");
    let root_path = crate::root::made(&home);
    let src = worker_store::folder(&scratch, 512);
    let src_dir = src.display().to_string();

    layerfs_api::call(
        Some(root_path),
        "store.create",
        SdkValue::map([("name", SdkValue::text("localshop"))]),
        &mut |_| {},
    )
    .unwrap();
    layerfs_api::call(
        Some(root_path),
        "project.init",
        SdkValue::map([
            ("project", SdkValue::text("localshop/api")),
            ("folder", SdkValue::text(&src_dir)),
        ]),
        &mut |_| {},
    )
    .unwrap();

    let s3 = MemS3::start(None);
    write_record(
        &paths::bucket_record(&home, "b1"),
        &SdkValue::map([
            ("name", SdkValue::text("b1")),
            ("provider", SdkValue::text("minio")),
            ("endpoint", SdkValue::text(&s3.endpoint)),
            ("bucket", SdkValue::text("bucket")),
            ("prefix", SdkValue::text("prefix")),
            ("region", SdkValue::text("us-east-1")),
            ("access_key", SdkValue::text("k")),
        ]),
    )
    .unwrap();
    layerfs_api::home::secrets::save_secret(
        &home,
        "bucket",
        "b1",
        &SdkValue::map([("secret", SdkValue::text("s3cret"))]),
    )
    .unwrap();

    layerfs_api::call(
        Some(root_path),
        "backup.create",
        SdkValue::map([
            ("store", SdkValue::text("localshop")),
            ("bucket", SdkValue::text("b1")),
        ]),
        &mut |_| {},
    )
    .unwrap();

    // 1. Overwrite backup.restore: while Store lock is held at `check`, stopping
    //    wakes immediately (`Stopped { phase: check, committed: false, where: HOST_MACHINE }`).
    {
        let (tx, rx) = mpsc::channel();
        let (rel_tx, rel_rx) = mpsc::channel();
        let home_for_lock = home.clone();
        let check_holder = std::thread::spawn(move || {
            let _guard =
                layerfs_store::admin::record::store::lock(&home_for_lock, "localshop").unwrap();
            tx.send(()).unwrap();
            let _ = rel_rx.recv_timeout(Duration::from_secs(10));
        });
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let stop_check = Stop::new();
        let stop_flag = stop_check.share();
        let check_tid = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let check_tid_waiter = std::sync::Arc::clone(&check_tid);
        let stopper = std::thread::spawn(move || {
            wait_until_blocked(
                &check_tid_waiter,
                || true,
                &["nanosleep", "nsleep", "hrtimeout"],
            );
            stop_flag.store(true, std::sync::atomic::Ordering::Release);
        });
        let started = Instant::now();
        check_tid.store(thread_os_tid(), std::sync::atomic::Ordering::Release);
        let refused = layerfs_api::call_with_stop(
            Some(root_path),
            "backup.restore",
            SdkValue::map([
                ("bucket", SdkValue::text("b1")),
                ("file", SdkValue::text("localshop")),
                ("store", SdkValue::text("localshop")),
            ]),
            &mut |_| {},
            &stop_check,
        )
        .expect_err("expected Stopped during overwrite check store lock wait");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "woke slowly: {:?}",
            started.elapsed()
        );
        stopper.join().unwrap();
        let _ = rel_tx.send(());
        check_holder.join().unwrap();
        assert_eq!(refused.code, "Stopped", "{refused:?}");
        assert_eq!(refused.detail.get_text("phase"), Some("check"));
        assert_eq!(
            refused.detail.get("committed"),
            Some(&SdkValue::Bool(false))
        );
        assert_eq!(refused.detail.get_text("where"), Some(HOST_MACHINE));
    }

    let can_install = {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata("/proc/self").is_ok_and(|meta| meta.uid() == 0)
    };

    if can_install {
        // 2. Overwrite backup.restore: when `install` emits, `op.phase` on disk
        //    must already be `install`, and stopping while waiting on `home::take`
        //    wakes immediately with `Stopped { phase: install, committed: false, where: HOST_MACHINE }`.
        let (lock_tx, lock_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (held_tx, held_rx) = mpsc::channel();
        let home_for_lock = home.clone();
        let holder = std::thread::spawn(move || {
            lock_rx.recv_timeout(Duration::from_secs(10)).unwrap();
            let _guard = layerfs_home::lock::home::take(&home_for_lock).unwrap();
            held_tx.send(()).unwrap();
            let _ = release_rx.recv_timeout(Duration::from_secs(10));
        });

        let stop_ov = Stop::new();
        let mut lock_requested = false;
        let rec_path = paths::store_record(&home, "localshop");
        let mut op_phase_at_install: Option<String> = None;
        let started = Instant::now();
        let refused_ov = layerfs_api::call_with_stop(
            Some(root_path),
            "backup.restore",
            SdkValue::map([
                ("bucket", SdkValue::text("b1")),
                ("file", SdkValue::text("localshop")),
                ("store", SdkValue::text("localshop")),
            ]),
            &mut |ev| {
                let phase = ev.get("progress").and_then(|p| p.get_text("phase"));
                if phase == Some("download") && !lock_requested {
                    lock_requested = true;
                    lock_tx.send(()).unwrap();
                    held_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                } else if phase == Some("install") {
                    op_phase_at_install = read_record(&rec_path).unwrap().and_then(|r| {
                        let op = r.get("op")?;
                        let args = op.get("args").expect("install recovery evidence");
                        assert!(args.get("staged").is_some());
                        assert!(args.get("sha256").is_some());
                        op.get_text("phase").map(str::to_owned)
                    });
                    stop_ov.request();
                }
            },
            &stop_ov,
        )
        .expect_err("expected Stopped during overwrite install home lock wait");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "woke slowly: {:?}",
            started.elapsed()
        );
        let _ = release_tx.send(());
        holder.join().unwrap();
        assert_eq!(
            op_phase_at_install.as_deref(),
            Some("install"),
            "store record op phase must be `install` when install progress emits"
        );
        assert_eq!(refused_ov.code, "Stopped", "{refused_ov:?}");
        assert_eq!(refused_ov.detail.get_text("phase"), Some("install"));
        assert_eq!(
            refused_ov.detail.get("committed"),
            Some(&SdkValue::Bool(false))
        );
        assert_eq!(refused_ov.detail.get_text("where"), Some(HOST_MACHINE));
        let rec_after = read_record(&rec_path).unwrap().unwrap();
        assert_eq!(
            rec_after.get("last_op").and_then(|v| v.get_text("phase")),
            Some("install"),
            "{rec_after:?}"
        );
        assert_eq!(
            rec_after.get("last_op").and_then(|v| v.get_text("outcome")),
            Some("stopped")
        );

        // 3. Post-install Store lock wait on a new Store wakes with committed: true.
        let (store_lock_tx, store_lock_rx) = mpsc::channel();
        let (store_rel_tx, store_rel_rx) = mpsc::channel();
        let (store_held_tx, store_held_rx) = mpsc::channel();
        let home_for_store = home.clone();
        layerfs_home::disk::private_dir(&paths::store_dir(&home, "freshcopy")).unwrap();
        let lock_holder = std::thread::spawn(move || {
            store_lock_rx.recv_timeout(Duration::from_secs(10)).unwrap();
            let _guard =
                layerfs_store::admin::record::store::lock(&home_for_store, "freshcopy").unwrap();
            store_held_tx.send(()).unwrap();
            let _ = store_rel_rx.recv_timeout(Duration::from_secs(10));
        });
        let stop_new = Stop::new();
        let stop_trigger = stop_new.share();
        let mut took_store = false;
        let install_tid = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let install_tid_ref = std::sync::Arc::clone(&install_tid);
        let freshcopy_file = paths::store_file(&home, "freshcopy");
        let freshcopy_rec = paths::store_record(&home, "freshcopy");
        let mut install_stopper: Option<std::thread::JoinHandle<()>> = None;
        let started_new = Instant::now();
        install_tid.store(thread_os_tid(), std::sync::atomic::Ordering::Release);
        let refused_new = layerfs_api::call_with_stop(
            Some(root_path),
            "backup.restore",
            SdkValue::map([
                ("bucket", SdkValue::text("b1")),
                ("file", SdkValue::text("localshop")),
                ("store", SdkValue::text("freshcopy")),
            ]),
            &mut |ev| {
                let phase = ev.get("progress").and_then(|p| p.get_text("phase"));
                if phase == Some("download") && !took_store {
                    took_store = true;
                    store_lock_tx.send(()).unwrap();
                    store_held_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                } else if phase == Some("install") && install_stopper.is_none() {
                    let flag = Arc::clone(&stop_trigger);
                    let tid = std::sync::Arc::clone(&install_tid_ref);
                    let store_file = freshcopy_file.clone();
                    let store_rec = freshcopy_rec.clone();
                    let release = store_rel_tx.clone();
                    install_stopper = Some(std::thread::spawn(move || {
                        wait_until_blocked(
                            &tid,
                            || store_file.is_file() && store_rec.is_file(),
                            &["nanosleep", "nsleep", "hrtimeout"],
                        );
                        flag.store(true, std::sync::atomic::Ordering::Release);
                        // a stopped call's end writes `last_op` under the Store
                        // lock with the lock's ordinary bounded wait, never
                        // stopped (#373 B6); let the lock go once the stop this
                        // wait meets is raised
                        let _ = release.send(());
                    }));
                }
            },
            &stop_new,
        )
        .expect_err("expected Stopped on post-install store lock wait");
        assert!(
            started_new.elapsed() < Duration::from_secs(5),
            "elapsed={:?}",
            started_new.elapsed()
        );
        install_stopper
            .expect("install phase must start")
            .join()
            .unwrap();
        lock_holder.join().unwrap();
        assert_eq!(refused_new.code, "Stopped", "{refused_new:?}");
        assert_eq!(refused_new.detail.get_text("phase"), Some("install"));
        assert_eq!(
            refused_new.detail.get("committed"),
            Some(&SdkValue::Bool(true))
        );
        assert_eq!(refused_new.detail.get_text("where"), Some(HOST_MACHINE));
        assert!(paths::store_file(&home, "freshcopy").is_file());
    }

    // 4. Pre-stopped new-Store backup.restore reports `where: HOST_MACHINE`.
    let pre_stop = Stop::new();
    pre_stop.request();
    let refused_pre = layerfs_api::call_with_stop(
        Some(root_path),
        "backup.restore",
        SdkValue::map([
            ("bucket", SdkValue::text("b1")),
            ("file", SdkValue::text("localshop")),
            ("store", SdkValue::text("nevermade")),
        ]),
        &mut |_| {},
        &pre_stop,
    )
    .unwrap_err();
    assert_eq!(refused_pre.code, "Stopped");
    assert_eq!(refused_pre.detail.get_text("where"), Some(HOST_MACHINE));

    layerfs_api::close_idle(std::time::Duration::ZERO);
    let _ = std::fs::remove_dir_all(&scratch);
}

#[cfg(target_os = "linux")]
#[test]
fn backup_create_post_upload_store_lock_stop_reports_committed_and_preserves_sending() {
    use layerfs_home::disk::{paths, read_record, write_record};
    use layerfs_home::names::HOST_MACHINE;
    use std::sync::{mpsc, Arc, Mutex};
    use std::time::{Duration, Instant};

    let scratch = worker_store::scratch("create-commit-stop");
    let home = scratch.join("home");
    let root_path = crate::root::made(&home);
    let src = worker_store::folder(&scratch, 512);
    let src_dir = src.display().to_string();

    layerfs_api::call(
        Some(root_path),
        "store.create",
        SdkValue::map([("name", SdkValue::text("localshop"))]),
        &mut |_| {},
    )
    .unwrap();
    layerfs_api::call(
        Some(root_path),
        "project.init",
        SdkValue::map([
            ("project", SdkValue::text("localshop/api")),
            ("folder", SdkValue::text(&src_dir)),
        ]),
        &mut |_| {},
    )
    .unwrap();

    let (put_tx, put_rx) = mpsc::channel();
    let (gate_tx, gate_rx) = mpsc::channel();
    let s3 = MemS3::start(Some((put_tx, Arc::new(Mutex::new(gate_rx)))));
    write_record(
        &paths::bucket_record(&home, "b1"),
        &SdkValue::map([
            ("name", SdkValue::text("b1")),
            ("provider", SdkValue::text("minio")),
            ("endpoint", SdkValue::text(&s3.endpoint)),
            ("bucket", SdkValue::text("bucket")),
            ("prefix", SdkValue::text("prefix")),
            ("region", SdkValue::text("us-east-1")),
            ("access_key", SdkValue::text("k")),
        ]),
    )
    .unwrap();
    layerfs_api::home::secrets::save_secret(
        &home,
        "bucket",
        "b1",
        &SdkValue::map([("secret", SdkValue::text("s3cret"))]),
    )
    .unwrap();

    let stop = Stop::new();
    let stop_flag = stop.share();
    let home_for_lock = home.clone();
    let create_tid = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let create_tid_ref = Arc::clone(&create_tid);
    let head_after_put = Arc::clone(&s3.head_after_put);
    let blocker = std::thread::spawn(move || {
        let key = put_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(key.contains("localshop"), "{key}");
        let _store_lock =
            layerfs_store::admin::record::store::lock(&home_for_lock, "localshop").unwrap();
        gate_tx.send(()).unwrap();
        wait_until_blocked(
            &create_tid_ref,
            || head_after_put.load(std::sync::atomic::Ordering::Acquire),
            &["nanosleep", "nsleep", "hrtimeout"],
        );
        stop_flag.store(true, std::sync::atomic::Ordering::Release);
        // the stopped create settles its `op` under the Store lock with the
        // lock's bounded wait (B6): the lock is held a moment longer, then
        // released whatever the call does, as a holder that does not wait
        // for this call would; holding it until the call answers is a
        // circular wait only the 120 s bound would end
        std::thread::sleep(Duration::from_millis(500));
        drop(_store_lock);
    });

    let started = Instant::now();
    create_tid.store(thread_os_tid(), std::sync::atomic::Ordering::Release);
    let refused = layerfs_api::call_with_stop(
        Some(root_path),
        "backup.create",
        SdkValue::map([
            ("store", SdkValue::text("localshop")),
            ("bucket", SdkValue::text("b1")),
        ]),
        &mut |_| {},
        &stop,
    )
    .expect_err("expected Stopped on post-upload store lock wait");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "elapsed={:?}",
        started.elapsed()
    );
    blocker.join().unwrap();

    assert_eq!(refused.code, "Stopped", "{refused:?}");
    assert_eq!(refused.detail.get_text("phase"), Some("upload"));
    assert_eq!(refused.detail.get("committed"), Some(&SdkValue::Bool(true)));
    assert_eq!(refused.detail.get_text("where"), Some(HOST_MACHINE));

    let rec = read_record(&paths::store_record(&home, "localshop"))
        .unwrap()
        .unwrap();
    assert!(
        rec.get("backups")
            .and_then(|b| b.get("b1"))
            .and_then(|b1| b1.get("sending"))
            .is_some(),
        "sending marker must be kept: {rec:?}"
    );
    // the lock came free within the settle's bound, so the stop is settled,
    // not left owned by this process (B6)
    assert!(
        rec.get("op").is_none(),
        "stopped op must be settled: {rec:?}"
    );
    let last = rec.get("last_op").cloned().unwrap_or_default();
    assert_eq!(last.get_text("outcome"), Some("stopped"), "{rec:?}");
    assert_eq!(last.get_text("phase"), Some("upload"), "{rec:?}");
    let next = layerfs_api::call(
        Some(root_path),
        "backup.create",
        SdkValue::map([
            ("store", SdkValue::text("localshop")),
            ("bucket", SdkValue::text("b1")),
        ]),
        &mut |_| {},
    )
    .expect("subsequent backup.create after post-upload stop must succeed");
    assert_eq!(next.get_text("file"), Some("localshop"));

    layerfs_api::close_idle(std::time::Duration::ZERO);
    let _ = std::fs::remove_dir_all(&scratch);
}
