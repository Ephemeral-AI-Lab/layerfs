//! The process-wide cancel request of `store upgrade` (#804 §6) is dropped
//! once the call answers: a long-lived process (an SDK host) that took one
//! Ctrl-C is not left cancelling every later upgrade, while a request made
//! before a call still cancels that call. Its own test binary: the flag is
//! process-wide, so no other upgrade runs beside these.
#[path = "../support/root.rs"]
mod root;
#[path = "../support/worker_store.rs"]
mod worker_store;

use layerfs_home::names::StoreName;
use layerfs_home::reply::events::Events;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use worker_store::placed;

fn upgrade(home: &std::path::Path) -> Result<SdkValue, SdkRefusal> {
    let mut sink = |_| {};
    let name = StoreName::parse("shop").unwrap();
    layerfs_store::admin::with_users::upgrade(
        home,
        &mut Events::new(&mut sink),
        &name,
        &layerfs_sandbox::users::STORE,
    )
}

#[test]
fn a_cancel_stops_the_next_upgrade_only() {
    let fixture = placed("cancel-clear", |listener, root| {
        std::thread::spawn(move || {
            layerfs_api::worker::serve::serve(listener, worker_store::SECRET.into(), root)
        });
    });
    // asked for before the call: that call is cancelled, nothing sent
    layerfs_home::cancel::request();
    let refusal = upgrade(&fixture.home).unwrap_err();
    assert_eq!(refusal.code, "Cancelled", "{refusal:?}");
    assert!(
        !layerfs_home::cancel::requested(),
        "the answered call dropped the request"
    );
    // the next call is not cancelled
    let next = upgrade(&fixture.home);
    assert!(
        !matches!(&next, Err(refusal) if refusal.code == "Cancelled"),
        "{next:?}"
    );
    assert!(!layerfs_home::cancel::requested());
    fixture.remove();
}

#[test]
fn successful_calls_clear_only_same_call_last_op() {
    use layerfs_home::disk::{paths, read_record, write_record};
    use layerfs_home::names::HOST_MACHINE;

    let fixture = placed("clear-last-op", |listener, root| {
        std::thread::spawn(move || {
            layerfs_api::worker::serve::serve(listener, worker_store::SECRET.into(), root)
        });
    });
    let root_path = crate::root::root_of(&fixture.home);
    let src = worker_store::folder(&fixture.scratch, 1024);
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
        &paths::bucket_record(&fixture.home, "b1"),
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

    let rec_path = paths::store_record(&fixture.home, "localshop");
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
            ("owner", SdkValue::map([("pid", SdkValue::Int(0))])),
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
    let _ = HOST_MACHINE;

    s3_done.store(true, std::sync::atomic::Ordering::Release);
    let _ = std::net::TcpStream::connect_timeout(&s3_addr, std::time::Duration::from_secs(1));
    let _ = s3_thread.join();

    layerfs_api::close_idle(std::time::Duration::ZERO);
    fixture.remove();
}
