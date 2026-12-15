//! Dead/uncertain `machine.create` and `machine.remove` settlement via the
//! provider, non-blocking reads (`broken` `failed` for dead `create`, ignored
//! for dead `remove`), cooperative stop, and D-M1/D-M2 `machine.create` rerun
//! convergence (#225 Step 7 PR2 + PR4).
#![cfg(all(unix, feature = "machine"))]
use layerfs_api::home::{self, paths, read_record, write_record};
use layerfs_home::disk;
use layerfs_machine::record::machine::MachineRecord;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;

struct EnvFixture {
    root: PathBuf,
    home: PathBuf,
    id: String,
    sock: PathBuf,
    engine_stop: Option<Arc<AtomicBool>>,
    engine_thread: Option<JoinHandle<()>>,
    _env: crate::env::EnvTurn,
}

impl EnvFixture {
    fn new(tag: &str) -> Self {
        let env_guard = crate::env_lock();
        let root = std::env::temp_dir().join(format!("lfs-msp2-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let home = root.join("home");
        home::open(&home).unwrap();
        let id = disk::opened(&home).unwrap().id;

        let sock = root.join("e.sock");
        let _ = std::fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            for conn in listener.incoming() {
                if stopping.load(Ordering::Acquire) {
                    break;
                }
                if let Ok(mut stream) = conn {
                    let mut buf = [0u8; 256];
                    let _ = stream.read(&mut buf);
                    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nOK");
                }
            }
        });

        std::env::set_var("PATH", format!("{}:/bin:/usr/bin", bin.display()));
        std::env::set_var("LAYERFS_TOOL_FALLBACKS", "");
        std::env::set_var("DOCKER_HOST", format!("unix://{}", sock.display()));

        Self {
            root,
            home,
            id,
            sock,
            engine_stop: Some(stop),
            engine_thread: Some(handle),
            _env: env_guard,
        }
    }

    fn write_tool(&self, name: &str, body: &str) {
        let path = self.root.join("bin").join(name);
        let script = format!("#!/bin/sh\n{body}\n");
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn docker_script(&self, inspect_arm: &str) {
        let calls = self.root.join("docker.calls");
        self.write_tool(
            "docker",
            &format!(
                "echo \"$*\" >> '{}'\ncase \"$*\" in\n\
                 *version*) echo 29.0 ;;\n\
                 *inspect*) {inspect_arm} ;;\n\
                 *) echo \"unexpected docker: $*\" >&2; exit 9 ;;\n\
                 esac",
                calls.display(),
            ),
        );
    }

    fn docker_calls(&self) -> String {
        std::fs::read_to_string(self.root.join("docker.calls")).unwrap_or_default()
    }

    fn clear_docker_calls(&self) {
        let _ = std::fs::remove_file(self.root.join("docker.calls"));
    }
}

impl Drop for EnvFixture {
    fn drop(&mut self) {
        if let Some(stop) = self.engine_stop.take() {
            stop.store(true, Ordering::Release);
            let _ = UnixStream::connect(&self.sock);
        }
        if let Some(handle) = self.engine_thread.take() {
            let _ = handle.join();
        }
        // its build folder goes with it (the environment lock is still held)
        std::env::remove_var("LAYERFS_BUILD");
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn t(s: &str) -> SdkValue {
    SdkValue::text(s)
}

fn call(
    home: &Path,
    name: &str,
    args: &[(&str, SdkValue)],
    on_event: &mut impl FnMut(SdkValue),
) -> Result<SdkValue, SdkRefusal> {
    let mut fields: Vec<(String, SdkValue)> = args
        .iter()
        .map(|(n, v)| ((*n).to_owned(), v.clone()))
        .collect();
    fields.push(("detail".to_owned(), SdkValue::Bool(true)));
    layerfs_api::call(
        Some(crate::root::root_of(home)),
        name,
        SdkValue::Map(fields),
        on_event,
    )
}

fn dead_op(name: &str, phase: &str, uncertain: bool) -> SdkValue {
    SdkValue::map([
        ("id", t("op-00000000000000bb")),
        ("name", t(name)),
        ("phase", t(phase)),
        ("args", SdkValue::Null),
        ("owner", SdkValue::map([("pid", SdkValue::Int(0))])),
        ("started", SdkValue::Int(1)),
        ("updated", SdkValue::Int(1)),
        ("uncertain", SdkValue::Bool(uncertain)),
    ])
}

fn write_machine(home: &Path, name: &str, more: &[(&str, SdkValue)]) {
    let mut fields = vec![
        ("v".to_owned(), SdkValue::Int(disk::RECORD_VERSION)),
        ("name".to_owned(), t(name)),
    ];
    fields.extend(more.iter().map(|(k, v)| ((*k).to_owned(), v.clone())));
    write_record(&paths::machine_record(home, name), &SdkValue::Map(fields)).unwrap();
}

/// A build folder `build` (named by `LAYERFS_BUILD`) holding a complete
/// Linux bundle of this build, `bundle/linux-<arch>/`, all stand-ins: a
/// worker machine's doctor checks `machine.bundle` before
/// `machine.provider`, so without one (a host or container with no bundle
/// installed) it answers the bundle and never reaches the provider.
fn complete_bundle(build: &Path) {
    let bundle = (build.join("bundle")).join(format!("linux-{}", std::env::consts::ARCH));
    let dir = bundle.as_path();
    std::fs::create_dir_all(dir).unwrap();
    for name in ["layerfs", "layerfs-daemon", "layerfs-sandbox-helper"] {
        let program = dir.join(name);
        std::fs::write(&program, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    std::fs::write(dir.join(layerfs_machine::IMAGE_ARCHIVE), b"").unwrap();
    let manifest = format!(
        r#"{{"version":"{}","platform":"linux-{}","hash":"{}"}}"#,
        env!("CARGO_PKG_VERSION"),
        std::env::consts::ARCH,
        "0".repeat(64)
    );
    std::fs::write(dir.join("bundle.json"), manifest).unwrap();
    std::env::set_var("LAYERFS_BUILD", build);
}

#[test]
fn dead_create_and_remove_reads_doctor_and_provider_unavailable() {
    let f = EnvFixture::new("reads-doctor");
    complete_bundle(&f.root.join("build"));
    let vm = layerfs_machine::vm_name(&f.id, "docker");

    // 1. Dead uncertain `machine.create` reads as `broken` `failed`, keeps `op` untouched,
    // reports an unresolved `machine.provider` / `home.record` error in doctors, and fails `machine_of` with `Unavailable`.
    let claim_docker = [
        ("platform", t("docker")),
        ("vm_name", t(&vm)),
        ("op", dead_op("machine.create", "boot", true)),
    ];
    write_machine(&f.home, "docker", &claim_docker);

    f.docker_script("echo 'Error: No such object' >&2; exit 1");

    for extra in [&[][..], &[("with", SdkValue::List(vec![t("live")]))][..]] {
        let mut args = vec![("machine", t("docker"))];
        args.extend_from_slice(extra);
        let got = call(&f.home, "machine.get", &args, &mut |_| {}).unwrap();
        assert_eq!(got.get_text("state"), Some("broken"), "{got:?}");
        assert_eq!(got.get_text("reason"), Some("failed"), "{got:?}");
        assert_eq!(got.get_text("fix"), None, "no runnable fix (review F5)");
        assert!(
            got.get_text("message")
                .is_some_and(|m| m.contains("stopped in boot") && m.contains("settles it")),
            "{got:?}"
        );
    }
    // Live read must not invoke provider or drop dead `create` op.
    assert!(f.docker_calls().is_empty(), "{}", f.docker_calls());
    let raw = read_record(&paths::machine_record(&f.home, "docker"))
        .unwrap()
        .unwrap();
    assert!(raw.get("op").is_some(), "read dropped op: {raw:?}");

    let not_held_err = layerfs_machine::machine_of(&f.home, "docker").unwrap_err();
    assert_eq!(not_held_err.code, "Unavailable");
    assert_eq!(
        not_held_err.detail.get_text("fix"),
        Some("layerfs machine start docker")
    );
    assert!(f.docker_calls().is_empty());

    // Uncertain dead `create` reports `machine.provider` / `home.record` error without dropping `op`;
    // killed-certain (`uncertain: false`) dead `create` is ignored by `home.record` and probes `machine.provider`.
    for uncertain in [true, false] {
        write_machine(
            &f.home,
            "docker",
            &[
                ("platform", t("docker")),
                ("vm_name", t(&vm)),
                ("op", dead_op("machine.create", "boot", uncertain)),
            ],
        );

        let doc = call(
            &f.home,
            "machine.doctor",
            &[("machine", t("docker"))],
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(doc.get_text("check"), Some("machine.provider"), "{doc:?}");
        let standing = doc.get("evidence").and_then(|e| e.get_text("standing"));
        if uncertain {
            assert_eq!(doc.get_text("status"), Some("error"), "{doc:?}");
            assert_eq!(standing, Some("unresolved"), "{doc:?}");
        } else {
            assert_eq!(doc.get_text("status"), Some("notice"), "{doc:?}");
            assert_ne!(standing, Some("unresolved"), "{doc:?}");
            assert_eq!(
                doc.get("evidence").and_then(|e| e.get_text("state")),
                Some("stopped"),
                "{doc:?}"
            );
        }

        let home_doc = call(&f.home, "home.doctor", &[], &mut |_| {}).unwrap();
        let has_docker_op_err = home_doc
            .get("evidence")
            .and_then(|e| e.get("problems"))
            .and_then(|p| match p {
                SdkValue::List(items) => Some(items),
                _ => None,
            })
            .is_some_and(|items| {
                items.iter().any(|x| {
                    x.get_text("kind") == Some("machine") && x.get_text("name") == Some("docker")
                })
            });
        if uncertain {
            assert_eq!(home_doc.get_text("status"), Some("error"), "{home_doc:?}");
            assert_eq!(
                home_doc.get_text("check"),
                Some("home.record"),
                "{home_doc:?}"
            );
            assert!(
                has_docker_op_err,
                "expected home.record error for docker: {home_doc:?}"
            );
        } else {
            assert!(
                !has_docker_op_err,
                "unexpected home.record error: {home_doc:?}"
            );
        }
    }

    // 2. Dead `machine.remove` is ignored on cached read (keeps `stopped`), never
    // `unresolved`; explicit `--with live` still probes the provider while
    // preserving `op` and without settling into `last_op`.
    write_machine(
        &f.home,
        "vm",
        &[
            ("platform", t("lima")),
            ("vm_name", t("layerfs-00000000-vm")),
            ("state", t("stopped")),
            ("op", dead_op("machine.remove", "delete", true)),
            ("error", t("lost reply")),
        ],
    );
    let cached = call(&f.home, "machine.get", &[("machine", t("vm"))], &mut |_| {}).unwrap();
    assert_eq!(cached.get_text("state"), Some("stopped"), "{cached:?}");
    assert!(
        cached.get("reason").is_none() || cached.get("reason") == Some(&SdkValue::Null),
        "{cached:?}"
    );
    f.clear_docker_calls();
    f.docker_script("printf 'dead\\tmachine-worker\\n'");
    write_machine(
        &f.home,
        "docker",
        &[
            ("platform", t("docker")),
            ("vm_name", t(&vm)),
            ("state", t("stopped")),
            ("op", dead_op("machine.remove", "delete", false)),
        ],
    );
    let live_remove = call(
        &f.home,
        "machine.get",
        &[
            ("machine", t("docker")),
            ("with", SdkValue::List(vec![t("live")])),
        ],
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(
        live_remove.get_text("state"),
        Some("broken"),
        "{live_remove:?}"
    );
    assert_eq!(
        live_remove.get_text("reason"),
        Some("failed"),
        "{live_remove:?}"
    );
    assert!(f.docker_calls().contains("inspect"), "{}", f.docker_calls());
    let live_raw = read_record(&paths::machine_record(&f.home, "docker"))
        .unwrap()
        .unwrap();
    assert_eq!(
        live_raw.get("op").and_then(|o| o.get_text("name")),
        Some("machine.remove")
    );
    assert!(live_raw.get("last_op").is_none(), "{live_raw:?}");
    let vm_doc = call(
        &f.home,
        "machine.doctor",
        &[("machine", t("vm"))],
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(vm_doc.get_text("status"), Some("error"), "{vm_doc:?}");
    assert_eq!(
        vm_doc.get_text("check"),
        Some("machine.provider"),
        "{vm_doc:?}"
    );
    assert_eq!(
        vm_doc.get("evidence").and_then(|e| e.get_text("standing")),
        Some("unresolved"),
        "{vm_doc:?}"
    );

    // 3. When provider cannot answer (`Cannot connect` on docker), settlement refuses `Unavailable`
    // with `layerfs machine doctor` fix and keeps `op` untouched.
    f.docker_script("echo 'boom' >&2; exit 255");
    write_machine(&f.home, "docker", &claim_docker);
    let err = call(
        &f.home,
        "machine.update",
        &[("machine", t("docker")), ("image", t("/img.tar"))],
        &mut |_| {},
    )
    .unwrap_err();
    assert_eq!(err.code, "Unavailable", "{err:?}");
    assert_eq!(
        err.detail.get_text("fix"),
        Some("layerfs machine doctor docker")
    );
    let untouched = read_record(&paths::machine_record(&f.home, "docker"))
        .unwrap()
        .unwrap();
    assert_eq!(
        untouched.get("op").and_then(|o| o.get_text("name")),
        Some("machine.create")
    );
}

#[test]
fn provider_probe_settles_dead_create_and_remove_into_last_op() {
    let f = EnvFixture::new("provider-settle");
    let vm = layerfs_machine::vm_name(&f.id, "docker");

    // Case A: Dead `create` + provider reports `Missing` -> `reason: missing` + `last_op`.
    f.docker_script("echo 'Error: No such object' >&2; exit 1");
    write_machine(
        &f.home,
        "docker",
        &[
            ("platform", t("docker")),
            ("vm_name", t(&vm)),
            ("op", dead_op("machine.create", "boot", true)),
        ],
    );
    call(
        &f.home,
        "machine.update",
        &[("machine", t("docker")), ("image", t("/a.tar"))],
        &mut |_| {},
    )
    .unwrap();
    let rec = MachineRecord::of(&f.home, "docker").unwrap();
    assert!(rec.op().is_none());
    assert_eq!(rec.last_op_name(), Some("machine.create"));
    let last = rec.field("last_op").unwrap();
    assert_eq!(last.get_text("phase"), Some("boot"));
    assert_eq!(last.get_text("outcome"), Some("stopped"));
    assert_eq!(rec.text("reason"), Some("missing"));
    assert!(!f.docker_calls().is_empty());

    // Subsequent write does NOT probe provider again.
    f.clear_docker_calls();
    call(
        &f.home,
        "machine.update",
        &[("machine", t("docker")), ("image", t("/b.tar"))],
        &mut |_| {},
    )
    .unwrap();
    assert!(f.docker_calls().is_empty(), "{}", f.docker_calls());

    // Case B: Dead `create` + provider reports container exists -> `state: failed`, `reason: failed`, `last_op`.
    f.docker_script("printf 'exited\\tmachine-worker\\n'");
    write_machine(
        &f.home,
        "docker",
        &[
            ("platform", t("docker")),
            ("vm_name", t(&vm)),
            ("op", dead_op("machine.create", "worker", false)),
        ],
    );
    call(
        &f.home,
        "machine.update",
        &[("machine", t("docker")), ("image", t("/c.tar"))],
        &mut |_| {},
    )
    .unwrap();
    let rec = MachineRecord::of(&f.home, "docker").unwrap();
    assert!(rec.op().is_none());
    assert_eq!(rec.recorded_state(), Some("failed"));
    assert_eq!(rec.text("reason"), Some("failed"));
    assert_eq!(rec.last_op_name(), Some("machine.create"));
    assert_eq!(
        rec.field("last_op").unwrap().get_text("phase"),
        Some("worker")
    );

    // Case C: Dead `remove` + provider reports `Missing` -> `reason: missing` + `last_op`.
    f.docker_script("echo 'Error: No such object' >&2; exit 1");
    write_machine(
        &f.home,
        "docker",
        &[
            ("platform", t("docker")),
            ("vm_name", t(&vm)),
            ("state", t("stopped")),
            ("op", dead_op("machine.remove", "delete", true)),
            ("error", t("timed out")),
        ],
    );
    call(
        &f.home,
        "machine.update",
        &[("machine", t("docker")), ("image", t("/d.tar"))],
        &mut |_| {},
    )
    .unwrap();
    let rec = MachineRecord::of(&f.home, "docker").unwrap();
    assert!(rec.op().is_none());
    assert_eq!(rec.text("reason"), Some("missing"));
    assert_eq!(rec.last_op_name(), Some("machine.remove"));

    // Case D: Dead `remove` + provider reports container still exists -> prior `stopped` preserved, `last_op` written.
    f.docker_script("printf 'exited\\tmachine-worker\\n'");
    write_machine(
        &f.home,
        "docker",
        &[
            ("platform", t("docker")),
            ("vm_name", t(&vm)),
            ("state", t("stopped")),
            ("op", dead_op("machine.remove", "delete", true)),
            ("error", t("timed out")),
        ],
    );
    call(
        &f.home,
        "machine.update",
        &[("machine", t("docker")), ("image", t("/e.tar"))],
        &mut |_| {},
    )
    .unwrap();
    let rec = MachineRecord::of(&f.home, "docker").unwrap();
    assert!(rec.op().is_none());
    assert_eq!(rec.recorded_state(), Some("stopped"));
    assert_eq!(rec.text("reason"), None);
    assert_eq!(rec.text("error"), None);
    assert_eq!(rec.last_op_name(), Some("machine.remove"));
}

#[test]
fn remove_cooperative_stop_before_delete_writes_last_op_and_leaves_vm() {
    let f = EnvFixture::new("remove-coop");
    write_machine(
        &f.home,
        "dev",
        &[
            ("platform", t("lima")),
            ("vm_name", t(&layerfs_machine::vm_name(&f.id, "dev"))),
            ("state", t("stopped")),
        ],
    );

    let stop = layerfs_home::reply::events::Stop::new();
    let trigger = stop.clone();
    let mut phases = Vec::new();
    let mut fields: Vec<(String, SdkValue)> = vec![("machine".into(), t("dev"))];
    fields.push(("detail".into(), SdkValue::Bool(true)));
    let err = layerfs_api::call_with_stop(
        Some(crate::root::root_of(&f.home)),
        "machine.remove",
        SdkValue::Map(fields),
        &mut |event| {
            if let Some(p) = event.get("progress").and_then(|p| p.get_text("phase")) {
                phases.push(p.to_owned());
                if p == "check" {
                    trigger.request();
                }
            }
        },
        &stop,
    )
    .unwrap_err();
    assert_eq!(err.code, "Stopped", "{err:?}");
    assert_eq!(err.detail.get_text("phase"), Some("check"), "{err:?}");
    assert_eq!(err.detail.get("committed"), Some(&SdkValue::Bool(false)));
    assert_eq!(err.detail.get_text("where"), Some("dev"));
    assert_eq!(phases, ["check"], "{phases:?}");

    let rec = MachineRecord::of(&f.home, "dev").unwrap();
    assert!(rec.op().is_none());
    assert_eq!(rec.recorded_state(), Some("stopped"));
    let last = rec.field("last_op").unwrap();
    assert_eq!(last.get_text("name"), Some("machine.remove"));
    assert_eq!(last.get_text("phase"), Some("check"));
    assert_eq!(last.get_text("outcome"), Some("stopped"));
}

#[cfg(target_os = "macos")]
mod macos_lima_takeover {
    use super::*;

    fn sealed_fake_bundle(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("layerfs"), "").unwrap();
        std::fs::write(dir.join("layerfs-daemon"), "").unwrap();
        std::fs::write(dir.join("layerfs-sandbox-helper"), "").unwrap();
        std::fs::write(dir.join("sandbox-image.tar"), "").unwrap();
        let arch = if cfg!(target_arch = "aarch64") {
            "aarch64"
        } else {
            "x86_64"
        };
        let manifest = SdkValue::map([
            ("version", t(env!("CARGO_PKG_VERSION"))),
            ("arch", t(&format!("linux-{arch}"))),
            (
                "files",
                SdkValue::map([
                    (
                        "layerfs",
                        t("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"),
                    ),
                    (
                        "layerfs-daemon",
                        t("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"),
                    ),
                    (
                        "layerfs-sandbox-helper",
                        t("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"),
                    ),
                    (
                        "sandbox-image.tar",
                        t("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"),
                    ),
                ]),
            ),
        ]);
        std::fs::write(dir.join("bundle.json"), layerfs_api::json::print(&manifest)).unwrap();
    }

    #[test]
    fn dead_create_dm1_and_dm2_param_convergence_with_standin_lima() {
        let f = EnvFixture::new("lima-dm");
        // a build folder: its bundle is `bundle/linux-<arch>/`
        let build = f.root.join("build");
        let bundle = (build.join("bundle")).join(format!("linux-{}", std::env::consts::ARCH));
        sealed_fake_bundle(&bundle);
        std::env::set_var("LAYERFS_BUILD", &build);
        f.write_tool(
            "limactl",
            &format!(
                "echo \"$*\" >> '{}'\n\
                 case \"$1\" in\n\
                   --version) echo 'limactl version 1.0.0' ;;\n\
                   list) echo 'Error: No instance found' >&2; exit 1 ;;\n\
                   disk) : ;;\n\
                   *) echo 'stop' >&2; exit 2 ;;\n\
                 esac",
                f.root.join("lima.calls").display(),
            ),
        );

        let vm = layerfs_machine::vm_name(&f.id, "dev");
        // D-M1: uncommitted dead create settles to `missing`, then rerun cleans disk and creates.
        write_machine(
            &f.home,
            "dev",
            &[
                ("platform", t("lima")),
                ("vm_name", t(&vm)),
                ("cpus", SdkValue::Int(2)),
                ("memory", SdkValue::Int(4 << 30)),
                ("disk", SdkValue::Int(20 << 30)),
                ("op", dead_op("machine.create", "boot", true)),
            ],
        );
        let _ = call(
            &f.home,
            "machine.create",
            &[
                ("name", t("dev")),
                ("platform", t("lima")),
                ("cpus", SdkValue::Int(4)),
            ],
            &mut |_| {},
        );
        let lima_log = std::fs::read_to_string(f.root.join("lima.calls")).unwrap_or_default();
        assert!(lima_log.contains("disk delete"), "{lima_log}");

        // D-M2: committed dead create with different params refuses `Exists` naming changed param.
        f.write_tool(
            "limactl",
            "case \"$1\" in --version) echo 'limactl version 1.0.0';; list) echo 'dev Stopped';; *) exit 2;; esac",
        );
        write_machine(
            &f.home,
            "dev",
            &[
                ("platform", t("lima")),
                ("vm_name", t(&vm)),
                ("cpus", SdkValue::Int(2)),
                ("memory", SdkValue::Int(4 << 30)),
                ("disk", SdkValue::Int(20 << 30)),
                ("op", dead_op("machine.create", "boot", true)),
            ],
        );
        let diff = call(
            &f.home,
            "machine.create",
            &[
                ("name", t("dev")),
                ("platform", t("lima")),
                ("cpus", SdkValue::Int(4)),
            ],
            &mut |_| {},
        )
        .unwrap_err();
        assert_eq!(diff.code, "Exists", "{diff:?}");
        assert!(diff.message.contains("cpus"), "{diff:?}");
    }
}
