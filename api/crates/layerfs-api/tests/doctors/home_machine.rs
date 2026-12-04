//! `home doctor` and `machine doctor` (layerfs-project#227 §3.2) on
//! temporary homes, with a stand-in `docker` whose state a file sets and a
//! stand-in worker, so this host's own Docker is never asked, and with a
//! stand-in Linux bundle, so none has to be installed: a clean home is
//! `{"ok":true}` alone on macOS and its long form is the home's node with
//! its machines; a Docker Engine that does not answer is the machine's
//! `machine.provider` error, and what depends on the machine is
//! `not_checked` with `blocked_by`, never probed; a worker of another build
//! is `worker.build` and blocks the Sandboxes on it, and is sent nothing
//! after its hello. One progress event goes out per finished node. These
//! reach the walk (S1 pieces B and C): built `--no-run` until integration.
#![cfg(feature = "machine")]
use crate::nodes::{
    blocked_by, call, check_root, list, long, node, progressed, short, status, t, FULL,
};
use layerfs_api::home::{paths, read_record, with_field, write_entity, write_record};
use layerfs_home::json;
use layerfs_protocol::sdk::SdkValue;
use std::io::Read;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// `docker version` answers unless the state is `down`; `docker inspect`
/// answers the state (no container when it is `missing`).
const STAND_IN: &str = r#"#!/bin/sh
state=$(cat "${0%/*}/state")
case "$*" in
  *version*) if [ "$state" = down ]; then echo 'Cannot connect to the Docker daemon' >&2; exit 1; fi; echo 29.0 ;;
  *inspect*) if [ "$state" = missing ]; then echo 'Error: No such object' >&2; exit 1; fi; printf '%s\tmachine-worker\n' "$state" ;;
  *) exit 71 ;;
esac
"#;

fn tempdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("layerfs-dhm-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// A complete Linux bundle of this build in `dir`, all stand-ins: what
/// `home.bundle` reads, so the doctor needs none installed.
fn bundle_in(dir: &Path) -> PathBuf {
    let bundle = dir.join("bundle");
    std::fs::create_dir_all(&bundle).unwrap();
    for name in ["layerfs", "layerfs-daemon", "layerfs-sandbox-helper"] {
        let program = bundle.join(name);
        std::fs::write(&program, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    std::fs::write(bundle.join(layerfs_machine::IMAGE_ARCHIVE), b"").unwrap();
    let manifest = format!(
        r#"{{"version":"{}","platform":"linux-{}","hash":"{}"}}"#,
        env!("CARGO_PKG_VERSION"),
        std::env::consts::ARCH,
        "0".repeat(64)
    );
    std::fs::write(bundle.join("bundle.json"), manifest).unwrap();
    bundle
}

/// A home with its native daemon recorded as an executable file.
fn initialized(tag: &str) -> PathBuf {
    let home = tempdir(tag);
    crate::root::made(&home);
    short(&home, "home.init", &[]);
    let daemon = home.join("layerfs-daemon");
    std::fs::write(&daemon, "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(&daemon, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = paths::machine_record(&home, layerfs_home::names::HOST_MACHINE);
    let native = read_record(&path).unwrap().unwrap_or_else(|| {
        SdkValue::map([
            ("name", t(layerfs_home::names::HOST_MACHINE)),
            ("platform", t("host")),
        ])
    });
    let native = with_field(native, "daemon", t(&daemon.display().to_string()));
    write_entity(&path, &native).unwrap();
    home
}

/// A sqlite Store `cache` with project `site`, and a Sandbox `sb` of it,
/// on the built-in machine `docker`.
fn on_docker(home: &Path) {
    write_entity(
        &paths::store_record(home, "cache"),
        &SdkValue::map([
            ("name", t("cache")),
            ("kind", t("sqlite")),
            ("machine", t("docker")),
            ("binding", SdkValue::Bytes(vec![1; 16])),
            ("cursor", SdkValue::Bytes(vec![7; 32])),
        ]),
    )
    .unwrap();
    write_entity(
        &paths::project_record(home, "cache", "site"),
        &SdkValue::map([("name", t("site"))]),
    )
    .unwrap();
    write_entity(
        &paths::sandbox_record(home, "sb"),
        &SdkValue::map([
            ("name", t("sb")),
            ("project", t("cache/site")),
            ("machine", t("docker")),
            ("id", t("sb")),
        ]),
    )
    .unwrap();
}

/// A stand-in worker for `docker` that answers its hello as a worker of
/// another protocol and is sent nothing more.
fn old_worker(home: &Path) -> std::thread::JoinHandle<bool> {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    write_record(
        &paths::worker_record(home, "docker"),
        &SdkValue::map([
            ("address", t(&listener.local_addr().unwrap().to_string())),
            ("secret", t("5e")),
        ]),
    )
    .unwrap();
    listener.set_nonblocking(true).unwrap();
    std::thread::spawn(move || {
        let until = std::time::Instant::now() + Duration::from_secs(2);
        let mut greeted = 0;
        while greeted < 2 && std::time::Instant::now() < until {
            let (mut stream, _) = match listener.accept() {
                Ok(socket) => socket,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(2));
                    continue;
                }
                Err(_) => return false,
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            if layerfs_machine::route::read_frame(&mut stream)
                .unwrap()
                .is_none()
            {
                return false;
            }
            let hello = layerfs_machine::route::Hello {
                protocol: Some(layerfs_machine::route::PROTOCOL - 1),
                bundle: None,
            };
            layerfs_machine::route::write_frame(&mut stream, &hello.to_frame()).unwrap();
            // The machine disk and worker checks may each greet; neither may send a call.
            let mut more = [0u8; 1];
            if !matches!(stream.read(&mut more), Ok(0)) {
                return false;
            }
            greeted += 1;
        }
        greeted > 0
    })
}

// One test owns PATH: every case asks the stand-in `docker`.
#[test]
fn home_and_machine_doctors_answer_their_nodes() {
    let _env = crate::env_lock();
    let tools = tempdir("tools");
    std::fs::create_dir_all(&tools).unwrap();
    let docker = tools.join("docker");
    std::fs::write(&docker, STAND_IN).unwrap();
    std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o755)).unwrap();
    let state = |word: &str| std::fs::write(tools.join("state"), word).unwrap();
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut dirs = vec![tools.clone()];
    dirs.extend(std::env::split_paths(&path));
    std::env::set_var("PATH", std::env::join_paths(dirs).unwrap());
    std::env::set_var("LAYERFS_TOOL_FALLBACKS", "");
    std::env::set_var("LAYERFS_BUNDLE", bundle_in(&tools));
    let host = layerfs_home::names::HOST_MACHINE;

    // a clean home: docker never started (no container) is stopped, a
    // notice, which the short form does not show
    state("missing");
    let home = initialized("clean");
    let (answer, events) = call(&home, "home.doctor", &[]);
    let answer = answer.unwrap();
    let report = long(&home, "home.doctor", &[]);
    check_root("home.doctor", &report, "home");
    if cfg!(target_os = "macos") {
        assert_eq!(json::print(&answer), r#"{"ok":true}"#, "{report:?}");
    }
    let machines: Vec<&str> = (list(&report, "machines").iter())
        .filter_map(|m| m.get_text("machine"))
        .collect();
    assert_eq!(machines, ["docker", host]);
    let docker = node(&report, "machine:docker");
    assert_eq!(status(docker), "notice", "{docker:?}");
    assert_eq!(docker.get_text("check"), Some("machine.provider"));
    // one level: the home and its direct children, each one event
    let finished = progressed(&events);
    assert_eq!(finished.len(), 3, "{events:?}");
    assert!(report.get("rollup").is_some(), "{report:?}");

    // Docker is not running: the provider's error blocks what is on it
    on_docker(&home);
    state("down");
    let report = long(&home, "machine.doctor", &[("machine", t("docker"))]);
    check_root("machine.doctor", &report, "machine:docker");
    assert_eq!(status(&report), "error", "{report:?}");
    assert_eq!(report.get_text("check"), Some("machine.provider"));
    // no remedy is proven to start Docker: none, and the reason why
    assert_eq!(report.get("remedy"), Some(&SdkValue::Null));
    assert!(report.get_text("no_fix_reason").is_some(), "{report:?}");
    let sandbox = node(&report, "sandbox:sb");
    assert_eq!(status(sandbox), "not_checked", "{sandbox:?}");
    assert_eq!(
        blocked_by(sandbox),
        Some((
            "machine".to_owned(),
            "docker".to_owned(),
            "error".to_owned()
        ))
    );
    let answer = short(&home, "machine.doctor", &[("machine", t("docker"))]);
    assert_eq!(
        node(&answer, "machine:docker").get_text("check"),
        Some("machine.provider")
    );
    assert!(answer.get("ok").is_none(), "{answer:?}");
    // --full reaches no further below a node that is not usable
    let full = long(&home, "machine.doctor", &[("machine", t("docker")), FULL]);
    assert_eq!(status(node(&full, "sandbox:sb")), "not_checked");
    assert!(
        list(node(&full, "sandbox:sb"), "daemons").is_empty(),
        "{full:?}"
    );

    // a worker of another build: `worker.build`, which blocks its Sandboxes
    state("running");
    let record = paths::machine_record(&home, "docker");
    let docker = read_record(&record)
        .unwrap()
        .unwrap_or_else(|| SdkValue::map([("name", t("docker")), ("platform", t("docker"))]));
    write_entity(&record, &with_field(docker, "state", t("running"))).unwrap();
    let worker = old_worker(&home);
    let report = long(&home, "machine.doctor", &[("machine", t("docker"))]);
    assert!(worker.join().unwrap(), "a request followed the hello");
    let found = node(&report, "worker:docker");
    assert_eq!(status(found), "error", "{report:?}");
    assert_eq!(found.get_text("check"), Some("worker.build"));
    assert_eq!(
        blocked_by(node(&report, "sandbox:sb")),
        Some(("worker".to_owned(), "docker".to_owned(), "error".to_owned()))
    );

    let _ = std::fs::remove_dir_all(home);
    let _ = std::fs::remove_dir_all(tools);
}
