//! Start/stop dead `op` settlement into `last_op`, cooperative stop
//! checkpoints, and unowned uncertain failure convergence (#225 Step 7 PR1).
#![cfg(feature = "machine")]
use layerfs_api::home::{self, paths, read_record, write_record};
use layerfs_protocol::sdk::SdkValue;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

const DEFAULT_ID: &str = "sha256:1111111111111111111111111111111111111111111111111111111111111111";

fn t(s: &str) -> SdkValue {
    SdkValue::text(s)
}

fn call(home: &Path, name: &str, args: &[(&str, SdkValue)]) -> Result<SdkValue, (String, String)> {
    let args = SdkValue::Map(
        args.iter()
            .map(|(k, v)| ((*k).to_owned(), v.clone()))
            .chain([("detail".to_owned(), SdkValue::Bool(true))])
            .collect(),
    );
    layerfs_api::call(Some(crate::root::root_of(home)), name, args, &mut |_| {})
        .map_err(|r| (r.code, r.message))
}

struct EnvFixture {
    root: PathBuf,
    home: PathBuf,
    engine: Option<(Arc<AtomicBool>, std::thread::JoinHandle<()>)>,
    _env: crate::env::EnvTurn,
}

impl EnvFixture {
    fn new(tag: &str) -> Self {
        let env = crate::env_lock();
        let root = std::env::temp_dir().join(format!("lfs-settle-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let bin = root.join("bin");
        let home = root.join("home");
        let cache = root.join("cache");
        // a build folder: its bundle is `bundle/linux-<arch>/`
        let build = root.join("build");
        let bundle = (build.join("bundle")).join(format!("linux-{}", std::env::consts::ARCH));
        for dir in [&bin, &home, &cache, &bundle] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
        home::open(&home).unwrap();

        for name in ["layerfs", "layerfs-daemon", "layerfs-sandbox-helper"] {
            std::fs::write(bundle.join(name), b"").unwrap();
        }
        let manifest = format!(r#"{{"hash":"0123abcd","image":"{DEFAULT_ID}"}}"#);
        std::fs::write(bundle.join("bundle.json"), manifest).unwrap();

        let socket = root.join("engine.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = Arc::clone(&stop);
        let thread = std::thread::spawn(move || {
            while !stopping.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        if stopping.load(Ordering::SeqCst) {
                            break;
                        }
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
                        let mut buf = [0u8; 256];
                        let _ = stream.read(&mut buf);
                        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\n\r\nOK");
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        });

        std::env::set_var("PATH", &bin);
        std::env::set_var("LAYERFS_TOOL_FALLBACKS", "");
        std::env::set_var("LAYERFS_BUILD", &build);
        std::env::set_var("XDG_CACHE_HOME", &cache);
        std::env::set_var("DOCKER_HOST", format!("unix://{}", socket.display()));

        Self {
            root,
            home,
            engine: Some((stop, thread)),
            _env: env,
        }
    }

    fn write_tool(&self, name: &str, script: &str) {
        let path = self.root.join("bin").join(name);
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn calls(&self) -> String {
        std::fs::read_to_string(self.root.join("bin/calls.log")).unwrap_or_default()
    }
}

impl Drop for EnvFixture {
    fn drop(&mut self) {
        if let Some((stop, thread)) = self.engine.take() {
            stop.store(true, Ordering::SeqCst);
            let _ = UnixStream::connect(self.root.join("engine.sock"));
            let _ = thread.join();
        }
        // its build folder goes with it (the environment lock is still held)
        std::env::remove_var("LAYERFS_BUILD");
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn dead_op(name: &str, phase: &str, uncertain: bool) -> SdkValue {
    SdkValue::map([
        ("id", t("op-00000000000000b1")),
        ("name", t(name)),
        ("phase", t(phase)),
        ("owner", SdkValue::map([("pid", SdkValue::Int(0))])),
        ("started", SdkValue::Int(100)),
        ("uncertain", SdkValue::Bool(uncertain)),
    ])
}

#[test]
fn dead_start_and_stop_ops_settle_on_write_and_never_block() {
    let f = EnvFixture::new("dead");
    f.write_tool(
        "docker",
        r#"#!/bin/sh
echo "$*" >> "${0%/*}/calls.log"
case "$*" in
  *"--version"*) echo "Docker version 27.0.0";;
  *" version "*) echo "27.0.0";;
  *"image inspect"*|*"inspect"*) echo "Error: No such object" >&2; exit 1;;
  *) echo "unexpected docker: $*" >&2; exit 9;;
esac
"#,
    );
    f.write_tool(
        "limactl",
        r#"#!/bin/sh
echo "$*" >> "${0%/*}/calls.log"
case "$1" in
  list) printf 'Stopped\t/nonexistent\n';;
  *) echo "unexpected limactl: $*" >&2; exit 9;;
esac
"#,
    );

    // 1. Dead uncertain start op on built-in docker: reads ignore it, preserve op on disk, and
    //    `machine.update` settles it into `last_op`.
    call(&f.home, "machine.list", &[]).unwrap();
    let docker_path = paths::machine_record(&f.home, "docker");
    let base = read_record(&docker_path).unwrap().unwrap();
    let with_dead =
        layerfs_api::home::with_field(base, "op", dead_op("machine.start", "boot", true));
    write_record(&docker_path, &with_dead).unwrap();

    let got = call(&f.home, "machine.get", &[("machine", t("docker"))]).unwrap();
    assert_eq!(got.get_text("state"), Some("stopped"), "{got:?}");
    assert_eq!(got.get_text("reason"), None, "{got:?}");
    assert_eq!(got.get_text("fix"), None, "{got:?}");

    let doctor = call(&f.home, "machine.doctor", &[("machine", t("docker"))]).unwrap();
    assert_eq!(doctor.get_text("status"), Some("error"), "{doctor:?}");
    assert_eq!(
        doctor.get_text("check"),
        Some("machine.provider"),
        "{doctor:?}"
    );
    assert_eq!(
        doctor.get("evidence").and_then(|e| e.get_text("standing")),
        Some("unresolved"),
        "{doctor:?}"
    );
    assert!(
        matches!(doctor.get("fix"), None | Some(SdkValue::Null)),
        "{doctor:?}"
    );
    assert!(read_record(&docker_path)
        .unwrap()
        .unwrap()
        .get("op")
        .is_some());

    call(
        &f.home,
        "machine.update",
        &[("machine", t("docker")), ("image", t("/x.tar"))],
    )
    .unwrap();
    let settled = read_record(&docker_path).unwrap().unwrap();
    assert_eq!(settled.get("op"), None, "{settled:?}");
    let last = settled.get("last_op").expect("last_op");
    assert_eq!(last.get_text("name"), Some("machine.start"));
    assert_eq!(last.get_text("phase"), Some("boot"));
    assert_eq!(last.get_text("outcome"), Some("stopped"));
    assert!(last.get_int("at").is_some(), "{last:?}");

    // 2. Dead stop op on stopped docker machine: `machine.stop` settles it into `last_op`
    //    even when returning early (`unchanged`).
    let with_stop =
        layerfs_api::home::with_field(settled, "op", dead_op("machine.stop", "stop", true));
    write_record(&docker_path, &with_stop).unwrap();
    let stopped = call(&f.home, "machine.stop", &[("machine", t("docker"))]).unwrap();
    assert_eq!(
        stopped.get_text("outcome"),
        Some("unchanged"),
        "{stopped:?}"
    );
    let settled = read_record(&docker_path).unwrap().unwrap();
    assert_eq!(settled.get("op"), None, "{settled:?}");
    assert_eq!(
        settled.get("last_op").and_then(|v| v.get_text("name")),
        Some("machine.stop")
    );
    assert_eq!(
        settled.get("last_op").and_then(|v| v.get_text("outcome")),
        Some("stopped")
    );

    // Dead start op does not cause `Unresolved` when `sandbox.create` invokes `machine_of`.
    let docker_now = read_record(&docker_path).unwrap().unwrap();
    let with_start =
        layerfs_api::home::with_field(docker_now, "op", dead_op("machine.start", "boot", true));
    write_record(&docker_path, &with_start).unwrap();
    let err = call(
        &f.home,
        "sandbox.create",
        &[("name", t("sb")), ("machine", t("docker"))],
    )
    .unwrap_err();
    assert_ne!(err.0, "Unresolved", "{err:?}");
    let after_sb = read_record(&docker_path).unwrap().unwrap();
    assert_eq!(after_sb.get("op"), None, "{after_sb:?}");
    assert_eq!(
        after_sb.get("last_op").and_then(|v| v.get_text("name")),
        Some("machine.start")
    );
}

#[test]
fn cooperative_stop_before_commit_on_machine_start_and_stop() {
    let f = EnvFixture::new("coop");
    f.write_tool(
        "docker",
        r#"#!/bin/sh
echo "$*" >> "${0%/*}/calls.log"
case "$*" in
  *"inspect"*) echo "Error: No such object" >&2; exit 1;;
  *"run "*|*"start "*) echo "must not start after stop" >&2; exit 9;;
  *) exit 1;;
esac
"#,
    );
    f.write_tool(
        "limactl",
        r#"#!/bin/sh
echo "$*" >> "${0%/*}/calls.log"
case "$1" in
  list) printf 'Running\t/nonexistent\n';;
  *) echo "must not stop after cooperative stop: $*" >&2; exit 9;;
esac
"#,
    );

    let root = crate::root::root_of(&f.home);

    // 1. Cooperative stop on `machine.start` during `bundle` phase (before `image` / `boot`).
    let stop_start = layerfs_api::Stop::new();
    let refused = layerfs_api::call_with_stop(
        Some(root),
        "machine.start",
        SdkValue::map([("machine", t("docker"))]),
        &mut |ev| {
            if ev.get("progress").and_then(|p| p.get_text("phase")) == Some("bundle") {
                stop_start.request();
            }
        },
        &stop_start,
    )
    .unwrap_err();
    assert_eq!(refused.code, "Stopped", "{refused:?}");
    assert_eq!(refused.detail.get_text("phase"), Some("bundle"));
    assert_eq!(
        refused.detail.get("committed"),
        Some(&SdkValue::Bool(false))
    );
    assert_eq!(refused.detail.get_text("where"), Some("docker"));

    let docker = read_record(&paths::machine_record(&f.home, "docker"))
        .unwrap()
        .unwrap();
    assert_eq!(docker.get("op"), None, "{docker:?}");
    let last = docker.get("last_op").expect("last_op");
    assert_eq!(last.get_text("name"), Some("machine.start"));
    assert_eq!(last.get_text("phase"), Some("bundle"));
    assert_eq!(last.get_text("outcome"), Some("stopped"));
    assert!(!f.calls().contains("run "), "{}", f.calls());

    // 2. Cooperative stop on `machine.stop` and `machine.stop --force` at `check` phase.
    let dev_path = paths::machine_record(&f.home, "dev");
    for force in [false, true] {
        write_record(
            &dev_path,
            &SdkValue::map([
                ("name", t("dev")),
                ("platform", t("lima")),
                ("vm_name", t("layerfs-00000000-dev")),
                ("state", t("running")),
            ]),
        )
        .unwrap();
        let stop_call = layerfs_api::Stop::new();
        let refused = layerfs_api::call_with_stop(
            Some(root),
            "machine.stop",
            SdkValue::map([("machine", t("dev")), ("force", SdkValue::Bool(force))]),
            &mut |ev| {
                if ev.get("progress").and_then(|p| p.get_text("phase")) == Some("check") {
                    stop_call.request();
                }
            },
            &stop_call,
        )
        .unwrap_err();
        assert_eq!(refused.code, "Stopped", "force={force}: {refused:?}");
        assert_eq!(refused.detail.get_text("phase"), Some("check"));
        assert_eq!(
            refused.detail.get("committed"),
            Some(&SdkValue::Bool(false))
        );
        assert_eq!(refused.detail.get_text("where"), Some("dev"));
        let dev = read_record(&dev_path).unwrap().unwrap();
        assert_eq!(dev.get("op"), None, "{dev:?}");
        let last = dev.get("last_op").expect("last_op");
        assert_eq!(last.get_text("name"), Some("machine.stop"));
        assert_eq!(last.get_text("phase"), Some("check"));
        assert_eq!(last.get_text("outcome"), Some("stopped"));
        assert!(!f.calls().contains("stop"), "{}", f.calls());
    }
}

#[test]
fn uncertain_force_stop_leaves_unowned_op_and_converges_on_rerun() {
    let f = EnvFixture::new("uncertain");
    f.write_tool(
        "limactl",
        r#"#!/bin/sh
d=${0%/*}
echo "$*" >> "$d/calls.log"
case "$1" in
  list) printf 'Running\t/nonexistent\n';;
  stop) test ! -f "$d/refuse" || exit 18;;
  *) exit 17;;
esac
"#,
    );
    std::fs::write(f.root.join("bin/refuse"), b"fail").unwrap();

    let dev_path = paths::machine_record(&f.home, "dev");
    write_record(
        &dev_path,
        &SdkValue::map([
            ("name", t("dev")),
            ("platform", t("lima")),
            ("vm_name", t("layerfs-00000000-dev")),
            ("state", t("running")),
        ]),
    )
    .unwrap();

    let err = call(
        &f.home,
        "machine.stop",
        &[("machine", t("dev")), ("force", SdkValue::Bool(true))],
    )
    .unwrap_err();
    assert_eq!(err.0, "Failed", "{err:?}");

    let dev = read_record(&dev_path).unwrap().unwrap();
    let op = dev.get("op").expect("uncertain op kept");
    assert_eq!(op.get("uncertain"), Some(&SdkValue::Bool(true)), "{op:?}");
    assert_eq!(op.get("owner"), Some(&SdkValue::Null), "{op:?}");

    // Read calls see non-blocking `ready`, never `Busy` or `broken unresolved`.
    let got = call(&f.home, "machine.get", &[("machine", t("dev"))]).unwrap();
    assert_eq!(got.get_text("state"), Some("ready"), "{got:?}");

    // Rerun settles `op` and converges to `stopped`.
    std::fs::remove_file(f.root.join("bin/refuse")).unwrap();
    let done = call(
        &f.home,
        "machine.stop",
        &[("machine", t("dev")), ("force", SdkValue::Bool(true))],
    )
    .unwrap();
    assert_eq!(done.get_text("outcome"), Some("stopped"), "{done:?}");
    let dev = read_record(&dev_path).unwrap().unwrap();
    assert_eq!(dev.get("op"), None, "{dev:?}");
    let got = call(&f.home, "machine.get", &[("machine", t("dev"))]).unwrap();
    assert_eq!(got.get_text("state"), Some("stopped"), "{got:?}");
}
