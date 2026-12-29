//! Step 7 Sandbox settlement contracts (LP224-B7D3):
//!
//! - dead/unknown `sandbox.create` and `sandbox.remove` `op`s never read as
//!   `unresolved` and settle into `last_op { outcome: "stopped" }` on the next
//!   write;
//! - `sandbox.create` rerun after a dead attempt restarts before the commit
//!   point, takes over cleanly past the commit point (`unchanged: true`), or
//!   refuses `Exists` with `layerfs sandbox remove <name>` when args differ or
//!   an older worker rejects it;
//! - cooperative `Stop` hits `sandbox.create` (`start`) and `sandbox.remove`
//!   (`stop`), preserving `last_op` and allowing clean retry.
use layerfs_api::home::{self, paths, write_entity};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT: AtomicU64 = AtomicU64::new(0);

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

fn list_of<'a>(v: &'a SdkValue, key: &str) -> &'a [SdkValue] {
    match v.get(key) {
        Some(SdkValue::List(items)) => items,
        other => panic!("expected list for {key}: {other:?} in {v:?}"),
    }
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

fn dead_pid() -> i64 {
    let mut ended = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(":")
        .spawn()
        .unwrap();
    let pid = i64::from(ended.id());
    ended.wait().unwrap();
    pid
}

fn dead_op(name: &str, phase: &str, args: SdkValue) -> SdkValue {
    SdkValue::map([
        ("id", t("op-00000000000000cc")),
        ("name", t(name)),
        ("phase", t(phase)),
        ("args", args),
        ("owner", SdkValue::map([("pid", SdkValue::Int(dead_pid()))])),
        ("started", SdkValue::Int(1)),
        ("updated", SdkValue::Int(2)),
        ("uncertain", SdkValue::Bool(true)),
    ])
}

fn host_sandbox_record(name: &str, extra: &[(&str, SdkValue)]) -> SdkValue {
    let mut fields = vec![
        ("layout".to_owned(), SdkValue::Int(5)),
        ("name".to_owned(), t(name)),
        ("machine".to_owned(), t(layerfs_home::names::HOST_MACHINE)),
    ];
    fields.extend(extra.iter().map(|(k, v)| ((*k).to_owned(), v.clone())));
    SdkValue::Map(fields)
}

fn init_shop_api(home: &Path, folder: &Path) {
    home::open(home).unwrap();
    std::fs::write(folder.join("README.md"), "hello\n").unwrap();
    ok(home, "store.create", &[("name", t("shop"))]);
    ok(
        home,
        "project.init",
        &[
            ("project", t("shop/api")),
            ("folder", t(&folder.display().to_string())),
        ],
    );
}

#[test]
#[cfg_attr(not(feature = "machine"), ignore = "needs the machine feature")]
fn dead_ops_do_not_block_reads_and_settle_into_last_op_on_write() {
    // Case 2 requires a missing daemon even when the test executable has
    // a sibling daemon. Keep that build override private to this case.
    const CHILD: &str = "LAYERFS_TEST_MISSING_DAEMON_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let _env = crate::env_lock();
        let empty = tempdir("empty-build");
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "settle::dead_ops_do_not_block_reads_and_settle_into_last_op_on_write",
            ])
            .env(CHILD, "1")
            .env("LAYERFS_BUILD", &empty)
            .status()
            .unwrap();
        std::fs::remove_dir(&empty).unwrap();
        assert!(status.success());
        return;
    }
    let home = tempdir("dead-ops");
    let folder = tempdir("folder");
    init_shop_api(&home, &folder);

    // 1. Dead uncertain `sandbox.remove` on an unstarted sandbox: reads stay
    // non-blocking, doctor emits notice without a fix, and `sandbox.remove`
    // converges cleanly.
    write_entity(
        &paths::sandbox_record(&home, "sr1"),
        &host_sandbox_record(
            "sr1",
            &[(
                "op",
                dead_op(
                    "sandbox.remove",
                    "stop",
                    SdkValue::map([("force", SdkValue::Bool(false))]),
                ),
            )],
        ),
    )
    .unwrap();

    let got = ok(
        &home,
        "sandbox.get",
        &[("sandbox", t("sr1")), ("detail", SdkValue::Bool(true))],
    );
    assert_eq!(got.get_text("state"), Some("broken"), "{got:?}");
    assert_ne!(got.get_text("reason"), Some("unresolved"), "{got:?}");

    let listed = ok(&home, "sandbox.list", &[]);
    assert!(
        list_of(&listed, "items")
            .iter()
            .any(|i| i.get_text("sandbox") == Some("sr1")),
        "{listed:?}"
    );

    let doc = ok(
        &home,
        "sandbox.doctor",
        &[("sandbox", t("sr1")), ("detail", SdkValue::Bool(true))],
    );
    assert_eq!(doc.get_text("sandbox"), Some("sr1"), "{doc:?}");
    assert_eq!(doc.get_text("status"), Some("error"), "{doc:?}");
    assert_eq!(doc.get_text("check"), Some("sandbox.runtime"), "{doc:?}");
    assert_eq!(
        doc.get("evidence").and_then(|e| e.get_text("runtime")),
        Some("none_recorded"),
        "{doc:?}"
    );
    assert!(
        matches!(doc.get("fix"), None | Some(SdkValue::Null)),
        "{doc:?}"
    );

    let hdoc = ok(&home, "home.doctor", &[("detail", SdkValue::Bool(true))]);
    assert_ne!(hdoc.get_text("state"), Some("broken"), "{hdoc:?}");
    assert_eq!(hdoc.get_text("status"), Some("error"), "{hdoc:?}");
    assert_eq!(hdoc.get_text("check"), Some("home.record"), "{hdoc:?}");

    let removed = ok(
        &home,
        "sandbox.remove",
        &[("sandbox", t("sr1")), ("detail", SdkValue::Bool(true))],
    );
    assert_eq!(
        removed.get_text("outcome"),
        Some("already_gone"),
        "{removed:?}"
    );

    // 2. Dead `sandbox.remove` on a record whose remove subsequently refuses:
    // `op` settles into `last_op { name: "sandbox.remove", outcome: "stopped" }` first.
    write_entity(
        &paths::sandbox_record(&home, "sr2"),
        &host_sandbox_record(
            "sr2",
            &[
                ("id", t("sb-keep-sr2")),
                ("started", SdkValue::Int(10)),
                (
                    "op",
                    dead_op(
                        "sandbox.remove",
                        "stop",
                        SdkValue::map([("force", SdkValue::Bool(false))]),
                    ),
                ),
            ],
        ),
    )
    .unwrap();
    let err = call(&home, "sandbox.remove", &[("sandbox", t("sr2"))]).unwrap_err();
    assert_ne!(err.code, "Unresolved", "{err:?}");
    let rec = read(&paths::sandbox_record(&home, "sr2"));
    assert!(rec.get("op").is_none(), "dead op must be cleared: {rec:?}");
    let last_op = rec.get("last_op").expect("last_op must be written");
    assert_eq!(last_op.get_text("name"), Some("sandbox.remove"));
    assert_eq!(last_op.get_text("phase"), Some("stop"));
    assert_eq!(last_op.get_text("outcome"), Some("stopped"));

    // 3. Dead `sandbox.create`: reads never say unresolved; `workspace.mount`
    // settles `op` into `last_op` and refuses `Unavailable` (never `Unresolved`)
    // with fix naming create and remove; `sandbox.remove` cleans it up.
    write_entity(
        &paths::sandbox_record(&home, "sc1"),
        &host_sandbox_record(
            "sc1",
            &[(
                "op",
                dead_op(
                    "sandbox.create",
                    "start",
                    SdkValue::map([
                        ("project", SdkValue::Null),
                        ("workspaces", SdkValue::List(vec![])),
                        ("image", SdkValue::Null),
                    ]),
                ),
            )],
        ),
    )
    .unwrap();
    let got = ok(&home, "sandbox.get", &[("sandbox", t("sc1"))]);
    assert_ne!(got.get_text("reason"), Some("unresolved"), "{got:?}");

    let sc1_doc = ok(
        &home,
        "sandbox.doctor",
        &[("sandbox", t("sc1")), ("detail", SdkValue::Bool(true))],
    );
    assert_eq!(sc1_doc.get_text("sandbox"), Some("sc1"), "{sc1_doc:?}");
    assert_eq!(sc1_doc.get_text("status"), Some("error"), "{sc1_doc:?}");
    assert_eq!(
        sc1_doc.get_text("check"),
        Some("sandbox.runtime"),
        "{sc1_doc:?}"
    );
    assert_eq!(
        sc1_doc.get("evidence").and_then(|e| e.get_text("runtime")),
        Some("none_recorded"),
        "{sc1_doc:?}"
    );
    assert!(
        matches!(sc1_doc.get("fix"), None | Some(SdkValue::Null)),
        "{sc1_doc:?}"
    );

    ok(
        &home,
        "branch.fork",
        &[
            ("project", t("shop/api")),
            ("name", t("work")),
            ("from", t("main")),
        ],
    );
    let mount_err = call(
        &home,
        "workspace.mount",
        &[
            ("project", t("shop/api")),
            ("branch", t("work")),
            ("sandbox", t("sc1")),
            ("name", t("w")),
        ],
    )
    .unwrap_err();
    assert_eq!(mount_err.code, "Unavailable", "{mount_err:?}");
    let fix = mount_err.detail.get_text("fix").unwrap_or("");
    assert!(
        fix.contains("layerfs sandbox create sc1") && fix.contains("layerfs sandbox remove sc1"),
        "missing create/remove fix: {mount_err:?}"
    );
    let rec = read(&paths::sandbox_record(&home, "sc1"));
    assert!(rec.get("op").is_none(), "dead create op cleared: {rec:?}");
    let last_op = rec.get("last_op").expect("last_op written");
    assert_eq!(last_op.get_text("name"), Some("sandbox.create"));
    assert_eq!(last_op.get_text("phase"), Some("start"));
    assert_eq!(last_op.get_text("outcome"), Some("stopped"));

    let rem_sc1 = ok(
        &home,
        "sandbox.remove",
        &[("sandbox", t("sc1")), ("detail", SdkValue::Bool(true))],
    );
    assert_eq!(
        rem_sc1.get_text("outcome"),
        Some("already_gone"),
        "{rem_sc1:?}"
    );

    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&folder);
}

#[cfg(feature = "machine")]
mod with_machine {
    use super::*;
    use layerfs_api::home::write_record;
    use layerfs_api::{call_with_stop, Stop};
    use std::net::{SocketAddr, TcpListener};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    const IMG: &str = "sha256:1111111111111111111111111111111111111111111111111111111111111111";

    #[derive(Clone, Copy)]
    enum CreateBehavior {
        Fresh,
        Existing,
        RefuseExists,
    }

    struct WorkerState {
        create: CreateBehavior,
        starts: usize,
        closes: usize,
        probes: usize,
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
                        match st.create {
                            CreateBehavior::Fresh | CreateBehavior::Existing => {
                                let existing = matches!(st.create, CreateBehavior::Existing);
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
                                        ("existing", SdkValue::Bool(existing)),
                                    ]),
                                )])
                            }
                            CreateBehavior::RefuseExists => SdkValue::map([(
                                "refused",
                                SdkValue::map([
                                    ("code", t("Exists")),
                                    ("message", t("Sandbox already exists on older worker")),
                                    ("detail", SdkValue::Null),
                                ]),
                            )]),
                        }
                    }
                    "sandbox.close" => {
                        state.lock().unwrap().closes += 1;
                        SdkValue::map([("value", SdkValue::map([("kind", t("Closed"))]))])
                    }
                    "sandbox.list_workspaces" => {
                        state.lock().unwrap().probes += 1;
                        SdkValue::map([(
                            "refused",
                            SdkValue::map([
                                ("code", t("NoSuchSandbox")),
                                ("message", t("not started")),
                                ("detail", SdkValue::Null),
                            ]),
                        )])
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

    #[test]
    fn sandbox_create_takeover_and_mismatch_on_worker() {
        let state = Arc::new(Mutex::new(WorkerState {
            create: CreateBehavior::Existing,
            starts: 0,
            closes: 0,
            probes: 0,
        }));
        let home = setup_box_home("worker-takeover", Arc::clone(&state));

        // 1. Dead `sandbox.create` past commit point with matching args:
        // worker answers `existing: true`; home preserves id/started, settles
        // `op` into `last_op { outcome: "unchanged" }`, and returns `unchanged: true`.
        write_entity(
            &paths::sandbox_record(&home, "tk1"),
            &SdkValue::map([
                ("layout", SdkValue::Int(5)),
                ("name", t("tk1")),
                ("machine", t("box")),
                (
                    "op",
                    dead_op(
                        "sandbox.create",
                        "start",
                        SdkValue::map([
                            ("project", SdkValue::Null),
                            ("workspaces", SdkValue::Null),
                            ("image", t(IMG)),
                        ]),
                    ),
                ),
            ]),
        )
        .unwrap();
        let taken = ok(
            &home,
            "sandbox.create",
            &[
                ("name", t("tk1")),
                ("machine", t("box")),
                ("image", t(IMG)),
                ("detail", SdkValue::Bool(true)),
            ],
        );
        assert_eq!(taken.get_text("state"), Some("ready"), "{taken:?}");
        assert_eq!(taken.get("unchanged"), Some(&SdkValue::Bool(true)));
        assert_eq!(taken.get_text("outcome"), Some("unchanged"));
        let rec = read(&paths::sandbox_record(&home, "tk1"));
        assert!(rec.get("op").is_none());
        let last = rec.get("last_op").expect("takeover sets last_op");
        assert_eq!(last.get_text("name"), Some("sandbox.create"));
        assert_eq!(last.get_text("outcome"), Some("stopped"));

        // 2. Dead `sandbox.create` past commit point with mismatched args (`workspaces`
        // differs): settles `op` into `last_op { outcome: "stopped" }`, refuses `Exists`
        // with `fix: layerfs sandbox remove tk2`, and preserves record.
        write_entity(
            &paths::sandbox_record(&home, "tk2"),
            &SdkValue::map([
                ("layout", SdkValue::Int(5)),
                ("name", t("tk2")),
                ("machine", t("box")),
                (
                    "op",
                    dead_op(
                        "sandbox.create",
                        "start",
                        SdkValue::map([
                            ("project", SdkValue::Null),
                            ("workspaces", SdkValue::Int(2)),
                            ("image", t(IMG)),
                        ]),
                    ),
                ),
            ]),
        )
        .unwrap();
        let err = call(
            &home,
            "sandbox.create",
            &[
                ("name", t("tk2")),
                ("machine", t("box")),
                ("image", t(IMG)),
                ("workspaces", SdkValue::Int(4)),
            ],
        )
        .unwrap_err();
        assert_eq!(err.code, "Exists", "{err:?}");
        assert!(
            err.detail
                .get_text("fix")
                .unwrap_or("")
                .contains("layerfs sandbox remove tk2"),
            "{err:?}"
        );
        let rec2 = read(&paths::sandbox_record(&home, "tk2"));
        assert!(rec2.get("op").is_none());
        assert_eq!(
            rec2.get("last_op").and_then(|v| v.get_text("outcome")),
            Some("stopped")
        );

        // 3. Dead `sandbox.create` before commit point (worker starts fresh):
        // returns `unchanged: false, outcome: "created"`.
        state.lock().unwrap().create = CreateBehavior::Fresh;
        write_entity(
            &paths::sandbox_record(&home, "tk3"),
            &SdkValue::map([
                ("layout", SdkValue::Int(5)),
                ("name", t("tk3")),
                ("machine", t("box")),
                (
                    "op",
                    dead_op(
                        "sandbox.create",
                        "start",
                        SdkValue::map([
                            ("project", SdkValue::Null),
                            ("workspaces", SdkValue::Null),
                            ("image", t(IMG)),
                        ]),
                    ),
                ),
            ]),
        )
        .unwrap();
        let fresh = ok(
            &home,
            "sandbox.create",
            &[
                ("name", t("tk3")),
                ("machine", t("box")),
                ("image", t(IMG)),
                ("detail", SdkValue::Bool(true)),
            ],
        );
        assert_eq!(
            fresh.get("unchanged"),
            Some(&SdkValue::Bool(false)),
            "{fresh:?}"
        );
        assert_eq!(fresh.get_text("outcome"), Some("created"));
        let rec3 = read(&paths::sandbox_record(&home, "tk3"));
        assert!(rec3.get("op").is_none());
        let last3 = rec3.get("last_op").expect("fresh rerun keeps last_op");
        assert_eq!(last3.get_text("name"), Some("sandbox.create"));
        assert_eq!(last3.get_text("phase"), Some("start"));
        assert_eq!(last3.get_text("outcome"), Some("stopped"));

        write_entity(
            &paths::sandbox_record(&home, "tk3c"),
            &SdkValue::map([
                ("layout", SdkValue::Int(5)),
                ("name", t("tk3c")),
                ("machine", t("box")),
                (
                    "op",
                    dead_op(
                        "sandbox.create",
                        "claim",
                        SdkValue::map([
                            ("project", SdkValue::Null),
                            ("workspaces", SdkValue::Null),
                            ("image", t(IMG)),
                        ]),
                    ),
                ),
            ]),
        )
        .unwrap();
        let fresh_claim = ok(
            &home,
            "sandbox.create",
            &[
                ("name", t("tk3c")),
                ("machine", t("box")),
                ("image", t(IMG)),
                ("detail", SdkValue::Bool(true)),
            ],
        );
        assert_eq!(fresh_claim.get_text("outcome"), Some("created"));
        let rec3c = read(&paths::sandbox_record(&home, "tk3c"));
        assert!(rec3c.get("op").is_none());
        let last3c = rec3c.get("last_op").expect("claim rerun keeps last_op");
        assert_eq!(last3c.get_text("name"), Some("sandbox.create"));
        assert_eq!(last3c.get_text("phase"), Some("claim"));
        assert_eq!(last3c.get_text("outcome"), Some("stopped"));

        // 4. Older worker refusing `Exists` keeps record when prior exists,
        // settles `op`, and attaches `layerfs sandbox remove <name>` fix.
        state.lock().unwrap().create = CreateBehavior::RefuseExists;
        write_entity(
            &paths::sandbox_record(&home, "old1"),
            &SdkValue::map([
                ("layout", SdkValue::Int(5)),
                ("name", t("old1")),
                ("machine", t("box")),
                (
                    "op",
                    dead_op(
                        "sandbox.create",
                        "start",
                        SdkValue::map([
                            ("project", SdkValue::Null),
                            ("workspaces", SdkValue::Null),
                            ("image", t(IMG)),
                        ]),
                    ),
                ),
            ]),
        )
        .unwrap();
        let old_err = call(
            &home,
            "sandbox.create",
            &[
                ("name", t("old1")),
                ("machine", t("box")),
                ("image", t(IMG)),
            ],
        )
        .unwrap_err();
        assert_eq!(old_err.code, "Exists", "{old_err:?}");
        assert!(
            old_err
                .detail
                .get_text("fix")
                .unwrap_or("")
                .contains("layerfs sandbox remove old1"),
            "{old_err:?}"
        );
        let old_rec = read(&paths::sandbox_record(&home, "old1"));
        assert!(old_rec.get("op").is_none());
        assert_eq!(
            old_rec.get("last_op").and_then(|v| v.get_text("outcome")),
            Some("stopped")
        );
        let closes_before = state.lock().unwrap().closes;
        let removed_old1 = ok(
            &home,
            "sandbox.remove",
            &[("sandbox", t("old1")), ("detail", SdkValue::Bool(true))],
        );
        assert_eq!(removed_old1.get_text("outcome"), Some("removed"));
        assert_eq!(state.lock().unwrap().closes, closes_before + 1);
        assert!(!paths::sandbox_record(&home, "old1").exists());

        let old_err2 = call(
            &home,
            "sandbox.create",
            &[
                ("name", t("old2")),
                ("machine", t("box")),
                ("image", t(IMG)),
            ],
        )
        .unwrap_err();
        assert_eq!(old_err2.code, "Exists", "{old_err2:?}");
        assert!(
            old_err2
                .detail
                .get_text("fix")
                .unwrap_or("")
                .contains("layerfs sandbox remove old2"),
            "{old_err2:?}"
        );

        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn cooperative_stop_on_sandbox_create_and_remove() {
        let state = Arc::new(Mutex::new(WorkerState {
            create: CreateBehavior::Fresh,
            starts: 0,
            closes: 0,
            probes: 0,
        }));
        let home = setup_box_home("coop-stop", Arc::clone(&state));

        // Stop `sandbox.create` when `start` phase begins (before calling worker):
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
        assert_eq!(
            state.lock().unwrap().starts,
            0,
            "cooperative stop must happen before entering worker start"
        );
        let rec = read(&paths::sandbox_record(&home, "cs1"));
        assert!(rec.get("op").is_none());
        let last_op = rec.get("last_op").expect("create stop writes last_op");
        assert_eq!(last_op.get_text("name"), Some("sandbox.create"));
        assert_eq!(last_op.get_text("phase"), Some("start"));
        assert_eq!(last_op.get_text("outcome"), Some("stopped"));

        // Rerun succeeds cleanly:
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
        assert_eq!(state.lock().unwrap().starts, 1);

        // Stop `sandbox.remove` right when `stop` phase is announced (before worker close):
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
        assert_eq!(state.lock().unwrap().closes, 0);

        let rec = read(&paths::sandbox_record(&home, "cs1"));
        assert!(rec.get("op").is_none());
        let last_op = rec.get("last_op").expect("remove stop writes last_op");
        assert_eq!(last_op.get_text("name"), Some("sandbox.remove"));
        assert_eq!(last_op.get_text("phase"), Some("stop"));
        assert_eq!(last_op.get_text("outcome"), Some("stopped"));

        // Rerun remove completes:
        let removed = ok(
            &home,
            "sandbox.remove",
            &[("sandbox", t("cs1")), ("detail", SdkValue::Bool(true))],
        );
        assert_eq!(removed.get_text("outcome"), Some("removed"), "{removed:?}");
        assert_eq!(state.lock().unwrap().closes, 1);
        let _ = std::fs::remove_dir_all(&home);
    }
}
