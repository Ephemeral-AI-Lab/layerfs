//! Interrupted Sandbox create/remove behavior without persisted operation
//! intents: active runtimes survive fresh-create admission, and cooperative
//! stop happens before the worker request.
#![cfg(feature = "machine")]

use layerfs_api::home::{self, paths, write_entity, write_record};
use layerfs_api::{call_with_stop, Stop};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::net::{SocketAddr, TcpListener};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

static NEXT: AtomicU64 = AtomicU64::new(0);
const IMG: &str = "sha256:1111111111111111111111111111111111111111111111111111111111111111";

fn tempdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "lfs-sbs-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn t(s: &str) -> SdkValue {
    SdkValue::text(s)
}

fn read(path: &Path) -> SdkValue {
    home::read_record(path)
        .unwrap()
        .unwrap_or_else(|| panic!("missing record {}", path.display()))
}

fn call(home: &Path, name: &str, args: &[(&str, SdkValue)]) -> Result<SdkValue, SdkRefusal> {
    let args = SdkValue::Map(
        args.iter()
            .map(|(n, v)| ((*n).to_owned(), v.clone()))
            .collect(),
    );
    layerfs_api::call(Some(crate::root::root_of(home)), name, args, &mut |_| {})
}

fn ok(home: &Path, name: &str, args: &[(&str, SdkValue)]) -> SdkValue {
    call(home, name, args).unwrap_or_else(|e| panic!("{name}: {e:?}"))
}

struct WorkerState {
    started_record: bool,
    active_workspaces: usize,
    runtime_alive: bool,
    starts: usize,
    close_calls: usize,
    last_force: Option<bool>,
}

fn mock_worker(state: Arc<Mutex<WorkerState>>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let Some(_hello) = layerfs_api::worker::read_frame(&mut stream).unwrap() else {
                continue;
            };
            layerfs_api::worker::write_frame(
                &mut stream,
                &SdkValue::map([
                    ("ready", SdkValue::Bool(true)),
                    ("protocol", SdkValue::Int(layerfs_api::worker::PROTOCOL)),
                    ("bundle", SdkValue::Null),
                ]),
            )
            .unwrap();
            let Some(req) = layerfs_api::worker::read_frame(&mut stream).unwrap() else {
                continue;
            };
            if req.get_text("op") == Some("image.artifact") {
                let reply = SdkValue::map([(
                    "value",
                    SdkValue::map([
                        ("id", t(IMG)),
                        ("present", SdkValue::Bool(true)),
                        ("size", SdkValue::Int(1024)),
                    ]),
                )]);
                layerfs_api::worker::write_frame(&mut stream, &reply).unwrap();
                continue;
            }
            let args = req.get("args").cloned().unwrap_or(SdkValue::Null);
            let op = args.get_text("op").unwrap_or("");
            let more = args.get("more").cloned().unwrap_or(SdkValue::Null);
            let sb_name = more.get_text("sandbox").unwrap_or("sb").to_owned();
            let reply = match op {
                "sandbox.create" => {
                    let mut st = state.lock().unwrap();
                    st.starts += 1;
                    st.started_record = true;
                    st.runtime_alive = true;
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
                        ]),
                    )])
                }
                "sandbox.close" => {
                    let mut st = state.lock().unwrap();
                    st.close_calls += 1;
                    let force = more.get_bool("force");
                    st.last_force = Some(force);
                    if sb_name == "forgotten" {
                        assert_eq!(more.get_text("claim_generation"), Some("prior"));
                        SdkValue::map([(
                            "value",
                            SdkValue::map([
                                ("kind", t("Forgotten")),
                                ("left", SdkValue::List(vec![t("runtime still live")])),
                            ]),
                        )])
                    } else if !st.runtime_alive && more.get("claim_generation").is_some() {
                        SdkValue::map([("value", SdkValue::map([("kind", t("Closed"))]))])
                    } else if !st.runtime_alive || sb_name == "missing-keys" {
                        SdkValue::map([(
                            "refused",
                            SdkValue::map([
                                ("code", t("NoSuchSandbox")),
                                ("message", t("not started")),
                                ("detail", SdkValue::Null),
                            ]),
                        )])
                    } else if st.active_workspaces > 0 && !force {
                        SdkValue::map([(
                            "refused",
                            SdkValue::map([
                                ("code", t("MountsActive")),
                                ("message", t("Sandbox still holds a Workspace")),
                                ("detail", SdkValue::Null),
                            ]),
                        )])
                    } else {
                        st.runtime_alive = false;
                        st.started_record = false;
                        SdkValue::map([("value", SdkValue::map([("kind", t("Closed"))]))])
                    }
                }
                other => panic!("unexpected worker op: {other} ({req:?})"),
            };
            layerfs_api::worker::write_frame(&mut stream, &reply).unwrap();
        }
    });
    address
}

fn setup_box_home(tag: &str, state: Arc<Mutex<WorkerState>>) -> PathBuf {
    let home = tempdir(tag);
    home::open(&home).unwrap();
    let addr = mock_worker(state);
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
    home
}

fn incomplete(home: &Path, name: &str) {
    write_entity(
        &paths::sandbox_record(home, name),
        &SdkValue::map([
            ("layout", SdkValue::Int(5)),
            ("name", t(name)),
            ("machine", t("box")),
            ("generation", t("prior")),
        ]),
    )
    .unwrap();
}

#[test]
fn create_preserves_a_workers_started_runtime_with_an_active_workspace() {
    let state = Arc::new(Mutex::new(WorkerState {
        started_record: true,
        active_workspaces: 1,
        runtime_alive: true,
        starts: 0,
        close_calls: 0,
        last_force: None,
    }));
    let home = setup_box_home("active-restart", Arc::clone(&state));
    incomplete(&home, "live");

    let refusal = call(
        &home,
        "sandbox.create",
        &[
            ("name", t("live")),
            ("machine", t("box")),
            ("image", t(IMG)),
        ],
    )
    .unwrap_err();
    assert_eq!(refusal.code, "InUse", "{refusal:?}");
    assert_eq!(refusal.detail.get_text("code"), Some("MountsActive"));
    let st = state.lock().unwrap();
    assert_eq!(st.starts, 0, "a fresh runtime must not start");
    assert_eq!(st.close_calls, 1);
    assert_eq!(st.last_force, Some(false));
    assert!(st.runtime_alive && st.started_record);
    assert_eq!(st.active_workspaces, 1);
    drop(st);
    assert!(paths::sandbox_record(&home, "live").is_file());
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn cooperative_stop_on_sandbox_create_and_remove() {
    let state = Arc::new(Mutex::new(WorkerState {
        started_record: false,
        active_workspaces: 0,
        runtime_alive: false,
        starts: 0,
        close_calls: 0,
        last_force: None,
    }));
    let home = setup_box_home("coop-stop", Arc::clone(&state));

    let stop_create = Stop::new();
    let trigger = stop_create.clone();
    let refused_create = call_with_stop(
        Some(crate::root::root_of(&home)),
        "sandbox.create",
        SdkValue::map([("name", t("cs1")), ("machine", t("box")), ("image", t(IMG))]),
        &mut |event| {
            if let Some(p) = event.get("progress") {
                if p.get_text("phase") == Some("start") {
                    trigger.request();
                }
            }
        },
        &stop_create,
    )
    .unwrap_err();
    assert_eq!(refused_create.code, "Stopped", "{refused_create:?}");
    assert_eq!(refused_create.detail.get_text("phase"), Some("start"));
    assert_eq!(
        refused_create.detail.get("committed"),
        Some(&SdkValue::Bool(false))
    );
    assert_eq!(refused_create.detail.get_text("where"), Some("box"));
    assert_eq!(state.lock().unwrap().starts, 0);
    let rec = read(&paths::sandbox_record(&home, "cs1"));
    assert!(rec.get("op").is_none() && rec.get("last_op").is_none());

    let made = ok(
        &home,
        "sandbox.create",
        &[
            ("name", t("cs1")),
            ("machine", t("box")),
            ("image", t(IMG)),
            ("detail", SdkValue::Bool(true)),
        ],
    );
    assert_eq!(made.get_text("state"), Some("ready"), "{made:?}");
    assert_eq!(made.get("unchanged"), Some(&SdkValue::Bool(false)));
    assert_eq!(state.lock().unwrap().starts, 1);

    let closes_before = state.lock().unwrap().close_calls;
    let stop_remove = Stop::new();
    let trigger = stop_remove.clone();
    let refused_remove = call_with_stop(
        Some(crate::root::root_of(&home)),
        "sandbox.remove",
        SdkValue::map([("sandbox", t("cs1"))]),
        &mut |event| {
            if let Some(p) = event.get("progress") {
                if p.get_text("phase") == Some("stop") {
                    trigger.request();
                }
            }
        },
        &stop_remove,
    )
    .unwrap_err();
    assert_eq!(refused_remove.code, "Stopped", "{refused_remove:?}");
    assert_eq!(refused_remove.detail.get_text("phase"), Some("stop"));
    assert_eq!(
        refused_remove.detail.get("committed"),
        Some(&SdkValue::Bool(false))
    );
    assert_eq!(refused_remove.detail.get_text("where"), Some("box"));
    assert_eq!(state.lock().unwrap().close_calls, closes_before);
    let rec = read(&paths::sandbox_record(&home, "cs1"));
    assert!(rec.get("op").is_none() && rec.get("last_op").is_none());

    let removed = ok(
        &home,
        "sandbox.remove",
        &[("sandbox", t("cs1")), ("detail", SdkValue::Bool(true))],
    );
    assert_eq!(removed.get_text("outcome"), Some("removed"), "{removed:?}");
    assert_eq!(state.lock().unwrap().close_calls, closes_before + 1);
    assert!(!state.lock().unwrap().runtime_alive);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn an_unconfirmed_close_never_replaces_the_previous_runtime() {
    for name in ["forgotten", "missing-keys"] {
        let state = Arc::new(Mutex::new(WorkerState {
            started_record: true,
            active_workspaces: 0,
            runtime_alive: true,
            starts: 0,
            close_calls: 0,
            last_force: None,
        }));
        let home = setup_box_home(name, Arc::clone(&state));
        incomplete(&home, name);
        let refusal = call(
            &home,
            "sandbox.create",
            &[("name", t(name)), ("machine", t("box")), ("image", t(IMG))],
        )
        .unwrap_err();
        assert_eq!(refusal.code, "Busy", "{refusal:?}");
        let st = state.lock().unwrap();
        assert_eq!((st.close_calls, st.starts), (1, 0));
        assert!(st.runtime_alive);
        assert_eq!(
            read(&paths::sandbox_record(&home, name)).get_text("generation"),
            Some("prior")
        );
        let _ = std::fs::remove_dir_all(home);
    }
}
