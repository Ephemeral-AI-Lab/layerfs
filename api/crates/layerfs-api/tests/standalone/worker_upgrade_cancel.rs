//! Each call's stop request belongs only to that call (#225 step 4):
//! requesting stop on one `Events` stops only that call (`Stopped`) and
//! does not affect another `upgrade` call on its own `Events`.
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
    assert_eq!(refused_init.detail.get("where"), Some(&SdkValue::Null));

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
    assert_eq!(refused_compact.detail.get("where"), Some(&SdkValue::Null));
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
    assert_eq!(refused_local.detail.get("where"), Some(&SdkValue::Null));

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
    let s3_endpoint = format!("http://{}", listener.local_addr().unwrap());
    let s3_done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let s3_flag = std::sync::Arc::clone(&s3_done);
    std::thread::spawn(move || {
        use std::io::{BufRead, BufReader, Read, Write};
        listener.set_nonblocking(true).unwrap();
        while !s3_flag.load(std::sync::atomic::Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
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
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(_) => break,
            }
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
    assert_eq!(refused_bcreate.detail.get("where"), Some(&SdkValue::Null));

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
    assert_eq!(refused_brestore.detail.get("where"), Some(&SdkValue::Null));
    s3_done.store(true, std::sync::atomic::Ordering::Relaxed);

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

    s3_done.store(true, std::sync::atomic::Ordering::Release);
    let _ = std::net::TcpStream::connect_timeout(&s3_addr, std::time::Duration::from_secs(1));
    let _ = s3_thread.join();

    layerfs_api::close_idle(std::time::Duration::ZERO);
    let _ = std::fs::remove_dir_all(&scratch);
}
