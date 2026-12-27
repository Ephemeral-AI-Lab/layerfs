//! Maintainer review test (Branch `review-1560`): `sandbox.get`'s top-level
//! `workspaces` rows must show a FUSE mount that a failed kernel request
//! stopped as `broken` with `reason: failed` and no `fix`, and show an older
//! daemon/worker item without `mountStopped` as before (`ready`). Drives the
//! public `sandbox.get` call through a mock machine worker whose
//! `sandbox.list_workspaces` answer carries the `mountStopped` field, so the
//! `get.rs` `workspace()` wiring itself is covered.

use layerfs_api::home::{self, paths, write_record};
use layerfs_protocol::sdk::SdkValue;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const IMG: &str = "sha256:1111111111111111111111111111111111111111111111111111111111111111";

fn t(s: &str) -> SdkValue {
    SdkValue::text(s)
}

fn tempdir(tag: &str) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "lfs-stopped-get-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn ws_item(name: &str, activity: &str, stopped: Option<bool>) -> SdkValue {
    let mut fields = vec![
        ("workspace".to_owned(), t(&format!("{:0>64}", "ab"))),
        ("name".to_owned(), t(name)),
        ("path".to_owned(), t(&format!("/workspaces/{name}"))),
        ("directory".to_owned(), t(&format!("/workspaces/{name}"))),
        ("branch".to_owned(), t("main")),
        ("base".to_owned(), SdkValue::Null),
        ("baseLayer".to_owned(), t("bb")),
        ("root".to_owned(), t("cc")),
        ("activity".to_owned(), t(activity)),
        ("mounted".to_owned(), SdkValue::Bool(true)),
        ("headMovedSinceMount".to_owned(), SdkValue::Bool(false)),
        ("pendingMerge".to_owned(), SdkValue::Bool(false)),
    ];
    if let Some(s) = stopped {
        fields.push(("mountStopped".to_owned(), SdkValue::Bool(s)));
    }
    SdkValue::Map(fields.into_iter().collect())
}

fn mock_worker(items: Arc<Mutex<Vec<SdkValue>>>) -> std::net::SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { return };
            let items = items.clone();
            std::thread::spawn(move || {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                let mut stream = stream;
                let Ok(Some(_hello)) = layerfs_api::worker::read_frame(&mut stream) else {
                    return;
                };
                if layerfs_api::worker::write_frame(
                    &mut stream,
                    &SdkValue::map([
                        ("ready", SdkValue::Bool(true)),
                        ("protocol", SdkValue::Int(layerfs_api::worker::PROTOCOL)),
                        ("bundle", SdkValue::Null),
                    ]),
                )
                .is_err()
                {
                    return;
                }
                while let Ok(Some(req)) = layerfs_api::worker::read_frame(&mut stream) {
                    let args = req.get("args").cloned().unwrap_or(SdkValue::Null);
                    let op = args
                        .get_text("op")
                        .or_else(|| req.get_text("op"))
                        .unwrap_or("")
                        .to_owned();
                    if req.get_text("op") == Some("image.artifact") || op == "image.artifact" {
                        let artifact = SdkValue::map([(
                            "value",
                            SdkValue::map([
                                ("id", t(IMG)),
                                ("present", SdkValue::Bool(true)),
                                ("size", SdkValue::Int(1024)),
                            ]),
                        )]);
                        if layerfs_api::worker::write_frame(&mut stream, &artifact).is_err() {
                            return;
                        }
                        continue;
                    }
                    let reply = match op.as_str() {
                        "sandbox.create" => {
                            let more = args.get("more").cloned().unwrap_or(SdkValue::Null);
                            let sb_name = more.get_text("sandbox").unwrap_or("s1").to_owned();
                            SdkValue::map([(
                                "value",
                                SdkValue::map([
                                    ("sandbox", t(&sb_name)),
                                    ("name", t(&sb_name)),
                                    ("image", t(IMG)),
                                    ("platform", t("namespaces")),
                                    ("runtime", t("namespaces")),
                                    ("route", t("fuse")),
                                    ("runtime_id", t("rt-worker-1")),
                                    ("existing", SdkValue::Bool(false)),
                                ]),
                            )])
                        }
                        "sandbox.list_workspaces" => SdkValue::map([(
                            "value",
                            SdkValue::map([
                                ("kind", t("workspaces")),
                                ("version", SdkValue::Int(1)),
                                ("workspaces", SdkValue::List(items.lock().unwrap().clone())),
                            ]),
                        )]),
                        other => SdkValue::map([(
                            "refused",
                            SdkValue::map([
                                ("code", t("Unsupported")),
                                ("message", t(&format!("mock worker has no {other}"))),
                                ("detail", SdkValue::Null),
                            ]),
                        )]),
                    };
                    if layerfs_api::worker::write_frame(&mut stream, &reply).is_err() {
                        return;
                    }
                }
            });
        }
    });
    address
}

fn sandbox_get(home: &Path) -> SdkValue {
    layerfs_api::call(
        Some(crate::root::root_of(home)),
        "sandbox.get",
        SdkValue::map([("sandbox", t("s1")), ("detail", SdkValue::Bool(true))]),
        &mut |_| {},
    )
    .unwrap_or_else(|e| panic!("sandbox.get refused: {e:?}"))
}

#[test]
fn sandbox_get_projects_a_stopped_fuse_mount_as_broken_without_fix() {
    let items = Arc::new(Mutex::new(vec![ws_item("w1", "idle", Some(true))]));
    let addr = mock_worker(items.clone());

    let home = tempdir("mountstopped");
    home::open(&home).unwrap();
    write_record(
        &paths::machine_record(&home, "box"),
        &SdkValue::map([
            ("name", t("box")),
            ("platform", t("lima")),
            ("vm_name", t("layerfs-00000000-box")),
            ("state", t("running")),
        ]),
    )
    .unwrap();
    write_record(
        &paths::worker_record(&home, "box"),
        &SdkValue::map([("address", t(&addr.to_string())), ("secret", t("5e"))]),
    )
    .unwrap();

    let created = layerfs_api::call(
        Some(crate::root::root_of(&home)),
        "sandbox.create",
        SdkValue::map([
            ("name", t("s1")),
            ("machine", t("box")),
            ("image", t(IMG)),
            ("detail", SdkValue::Bool(true)),
        ]),
        &mut |_| {},
    );
    let created = created.unwrap_or_else(|e| panic!("sandbox.create refused: {e:?}"));
    assert_eq!(created.get_text("state"), Some("ready"), "{created:?}");

    // A stopped FUSE mount answers activity `idle` on a healthy daemon, yet its row is broken.
    let got = sandbox_get(&home);
    let rows = match got.get("workspaces") {
        Some(SdkValue::List(rows)) => rows.clone(),
        other => panic!("no workspaces in {got:?}: {other:?}"),
    };
    assert_eq!(rows.len(), 1, "{got:?}");
    assert_eq!(rows[0].get_text("state"), Some("broken"), "{rows:?}");
    assert_eq!(rows[0].get_text("reason"), Some("failed"), "{rows:?}");
    assert!(
        matches!(rows[0].get("fix"), None | Some(SdkValue::Null)),
        "stopped mount must carry no force-unmount fix: {rows:?}"
    );

    // Guard of pre-existing behavior (also passes without the fix): an older daemon/worker without `mountStopped` still reads as ready.
    *items.lock().unwrap() = vec![ws_item("w1", "idle", None)];
    let older = sandbox_get(&home);
    let rows = match older.get("workspaces") {
        Some(SdkValue::List(rows)) => rows,
        other => panic!("no workspaces in {older:?}: {other:?}"),
    };
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].get_text("state"), Some("ready"), "{rows:?}");

    // Guard of pre-existing behavior (also passes without the fix): a serving mount with failed activity keeps its refusal and fix.
    *items.lock().unwrap() = vec![ws_item("w1", "failed", Some(false))];
    let failed = sandbox_get(&home);
    let rows = match failed.get("workspaces") {
        Some(SdkValue::List(rows)) => rows,
        other => panic!("no workspaces in {failed:?}: {other:?}"),
    };
    assert_eq!(rows[0].get_text("state"), Some("broken"), "{rows:?}");
    assert_eq!(rows[0].get_text("reason"), Some("failed"), "{rows:?}");
    assert!(
        rows[0].get_text("fix").is_some_and(|f| !f.is_empty()),
        "{rows:?}"
    );

    let _ = std::fs::remove_dir_all(&home);
}
