//! Live native machine force stop and Sandbox force close with mounted, executing Workspaces.
#![cfg(all(target_os = "macos", feature = "machine"))]
use layerfs_api::home::{self, paths, read_record, write_record};
use layerfs_os::process::LocalProcess;
use layerfs_protocol::sdk::SdkValue;
use std::{
    path::Path,
    process::{Child, Command},
    time::{Duration, Instant},
};
fn t(value: &str) -> SdkValue {
    SdkValue::text(value)
}
fn call(home: &Path, name: &str, args: &[(&str, SdkValue)]) -> SdkValue {
    layerfs_api::call(
        Some(crate::root::root_of(home)),
        name,
        SdkValue::Map(
            args.iter()
                .map(|(name, value)| ((*name).to_owned(), value.clone()))
                .collect(),
        ),
        &mut |_| {},
    )
    .unwrap_or_else(|error| panic!("{name}: {error:?}"))
}
struct Helper(Child);
impl Drop for Helper {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}
#[test]
fn exec_helper() {
    let Ok(home) = std::env::var("LAYERFS_FORCE_NATIVE_HELPER") else {
        return;
    };
    let home = Path::new(&home);
    let name = std::env::var("LAYERFS_FORCE_NATIVE_NAME").unwrap();
    let _ = layerfs_api::call(
        Some(crate::root::root_of(home)),
        "workspace.exec",
        SdkValue::map([
            ("workspace", t(&format!("{name}:work"))),
            (
                "command",
                t(&format!(
                    "printf dirty > pending.txt; echo $$ > '{}'; sleep 60",
                    home.join(format!("{name}.pid")).display()
                )),
            ),
        ]),
        &mut |_| {},
    );
}
/// `machine.stop native --force`, its long answer: a forced stop, and
/// `native` stays `ready` (the host itself never stops).
fn forced_stop(home: &Path) -> SdkValue {
    let stopped = call(
        home,
        "machine.stop",
        &[
            ("machine", t(layerfs_home::names::HOST_MACHINE)),
            ("force", SdkValue::Bool(true)),
            ("detail", SdkValue::Bool(true)),
        ],
    );
    assert_eq!(
        stopped.get_text("machine"),
        Some(layerfs_home::names::HOST_MACHINE),
        "{stopped:?}"
    );
    assert_eq!(stopped.get("forced"), Some(&SdkValue::Bool(true)));
    let record = read_record(&paths::machine_record(
        home,
        layerfs_home::names::HOST_MACHINE,
    ))
    .unwrap()
    .unwrap();
    assert_eq!(record.get_text("state"), Some("stopped"));
    stopped
}
/// The record of Sandbox `sandbox`'s daemon of Store `shop` (records
/// layout 4: `daemon/<store>/record.json` in its folder).
fn daemon_record(home: &Path, sandbox: &str) -> std::path::PathBuf {
    paths::sandbox_dir(home, sandbox).join("daemon/shop/record.json")
}
fn live_case(home: &Path, name: &str, machine: bool) {
    call(
        home,
        "sandbox.create",
        &[
            ("name", t(name)),
            ("machine", t(layerfs_home::names::HOST_MACHINE)),
        ],
    );
    // records layout 4: the mount starts Store shop's daemon in it
    let mounted = call(
        home,
        "workspace.mount",
        &[
            ("project", t("shop/app")),
            ("branch", t("work")),
            ("sandbox", t(name)),
            ("name", t("work")),
        ],
    );
    let mount = mounted.get_text("path").unwrap().to_owned();
    let daemon = read_record(&daemon_record(home, name)).unwrap().unwrap();
    let process = LocalProcess::observe(daemon.get_int("pid").unwrap() as u32).unwrap();
    let mut helper = Helper(
        Command::new(std::env::current_exe().unwrap())
            .args(["force_native::exec_helper", "--exact", "--nocapture"])
            .env("LAYERFS_FORCE_NATIVE_HELPER", home)
            .env("LAYERFS_FORCE_NATIVE_NAME", name)
            .spawn()
            .unwrap(),
    );
    let marker = home.join(format!("{name}.pid"));
    let until = Instant::now() + Duration::from_secs(10);
    while !marker.exists() {
        assert!(Instant::now() < until, "exec never became ready");
        std::thread::sleep(Duration::from_millis(20));
    }
    let command = LocalProcess::observe(
        std::fs::read_to_string(marker)
            .unwrap()
            .trim()
            .parse()
            .unwrap(),
    )
    .unwrap();
    assert!(process.alive() && command.alive());
    if machine {
        let stopped = forced_stop(home);
        assert_eq!(
            stopped.get("stopped_sandboxes"),
            Some(&SdkValue::List(vec![t(name)])),
            "{stopped:?}"
        );
        assert_eq!(
            call(home, "sandbox.get", &[("sandbox", t(name))]).get_text("reason"),
            Some("missing")
        );
        // An explicit second stop of retained terminal records is an idempotent no-op.
        forced_stop(home);
    } else {
        let closed = call(
            home,
            "sandbox.remove",
            &[("sandbox", t(name)), ("force", SdkValue::Bool(true))],
        );
        assert!(!paths::sandbox_record(home, name).exists());
        assert!(
            closed.get("unmounted").is_some(),
            "the Workspaces the remove ended are named"
        );
    }
    assert!(
        !process.alive() && !command.alive(),
        "exact daemon and command processes ended"
    );
    let until = Instant::now() + Duration::from_secs(5);
    while helper.0.try_wait().unwrap().is_none() {
        assert!(Instant::now() < until, "exec helper remained live");
        std::thread::sleep(Duration::from_millis(20));
    }
    let mounts = Command::new("/sbin/mount").output().unwrap();
    assert!(
        !String::from_utf8_lossy(&mounts.stdout).contains(&format!(" on {mount} ")),
        "native mount remains attached"
    );
    assert!(paths::store_file(home, "shop").exists());
    assert!(paths::machine_record(home, layerfs_home::names::HOST_MACHINE).exists());
    if machine {
        call(
            home,
            "machine.start",
            &[("machine", t(layerfs_home::names::HOST_MACHINE))],
        );
    }
    let saved = call(
        home,
        "file.read",
        &[
            ("project", t("shop/app")),
            ("branch", t("work")),
            ("path", t("/README.md")),
        ],
    );
    assert_eq!(saved.get_text("text"), Some("saved\n"));
}
/// A recorded pid that now names an unrelated live process: the forced stop
/// refuses that Sandbox before any signal, leaves no op on `native`, and
/// signals neither process.
fn identity_case(home: &Path) {
    call(
        home,
        "sandbox.create",
        &[
            ("name", t("moved")),
            ("machine", t(layerfs_home::names::HOST_MACHINE)),
        ],
    );
    // records layout 4: its Store's daemon starts with its first mount
    call(
        home,
        "workspace.mount",
        &[
            ("project", t("shop/app")),
            ("branch", t("work")),
            ("sandbox", t("moved")),
            ("name", t("moved")),
        ],
    );
    let path = daemon_record(home, "moved");
    let original = read_record(&path).unwrap().unwrap();
    let real = LocalProcess::observe(original.get_int("pid").unwrap() as u32).unwrap();
    let mut other = Helper(Command::new("/bin/sleep").arg("30").spawn().unwrap());
    let moved = home::with_field(
        original.clone(),
        "pid",
        SdkValue::Int(i64::from(other.0.id())),
    );
    write_record(&path, &moved).unwrap();
    let refused = layerfs_api::call(
        Some(crate::root::root_of(home)),
        "machine.stop",
        SdkValue::map([
            ("machine", t(layerfs_home::names::HOST_MACHINE)),
            ("force", SdkValue::Bool(true)),
        ]),
        &mut |_| {},
    )
    .unwrap_err();
    assert_eq!(
        refused.detail.get("refused_sandboxes"),
        Some(&SdkValue::List(vec![t("moved")])),
        "{refused:?}"
    );
    assert!(
        other.0.try_wait().unwrap().is_none(),
        "the unrelated process was signalled"
    );
    assert!(real.alive(), "the real daemon was signalled");
    let op = read_record(&paths::machine_record(
        home,
        layerfs_home::names::HOST_MACHINE,
    ))
    .unwrap()
    .and_then(|record| record.get("op").cloned());
    assert!(
        op.is_none(),
        "a refusal before any signal left {op:?} on native"
    );
    write_record(&path, &original).unwrap();
    call(
        home,
        "sandbox.remove",
        &[("sandbox", t("moved")), ("force", SdkValue::Bool(true))],
    );
    assert!(!real.alive(), "the restored record's daemon ended");
}
#[test]
fn native_force_stops_live_daemon_and_command_and_detaches_mount_without_opening_store() {
    let _env = crate::env_lock();
    let Ok(daemon) = std::env::var("LAYERFS_DAEMON") else {
        eprintln!("NOT_RUN: explicit LAYERFS_DAEMON required for live native force proof");
        return;
    };
    // An SDK app manages the host worker through the matching `layerfs` on
    // PATH: this build's, beside this test's binaries.
    let debug = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../target/debug");
    assert!(
        debug.join("layerfs").is_file(),
        "build the layerfs CLI first"
    );
    let path = std::env::var_os("PATH").unwrap_or_default();
    let path = std::env::join_paths(
        std::iter::once(debug.canonicalize().unwrap()).chain(std::env::split_paths(&path)),
    )
    .unwrap();
    std::env::set_var("PATH", path);
    // short: `machine start` binds the host worker's sockets under the home
    let home = std::path::PathBuf::from(format!("/tmp/lfs-nf-{}", std::process::id()));
    home::open(&home).unwrap();
    let source = home.join("source");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join("README.md"), b"saved\n").unwrap();
    call(&home, "store.create", &[("name", t("shop"))]);
    assert_eq!(
        read_record(&paths::store_record(&home, "shop"))
            .unwrap()
            .unwrap()
            .get_text("profile"),
        Some("normal")
    );
    call(
        &home,
        "project.init",
        &[
            ("project", t("shop/app")),
            ("folder", t(&source.display().to_string())),
        ],
    );
    call(
        &home,
        "branch.fork",
        &[
            ("project", t("shop/app")),
            ("name", t("work")),
            ("from", t("main")),
        ],
    );
    // the native machine's daemon is a setting of its record
    layerfs_api::call(
        Some(crate::root::root_of(&home)),
        "machine.update",
        SdkValue::map([
            ("machine", SdkValue::text(layerfs_home::names::HOST_MACHINE)),
            ("daemon", SdkValue::text(daemon.as_str())),
        ]),
        &mut |_| {},
    )
    .unwrap();
    live_case(&home, "live", true);
    live_case(&home, "close", false);
    identity_case(&home);
    call(
        &home,
        "machine.stop",
        &[("machine", t(layerfs_home::names::HOST_MACHINE))],
    );
    std::fs::remove_dir_all(&home).unwrap();
}
