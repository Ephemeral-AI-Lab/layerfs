//! Host mode (H-2, H-5): `workspace mount --host [--path P]` mounts in the
//! built-in host environment with no `sandbox create`. Its refusals come
//! before any effect; the live half (LAYERFS_DAEMON, an ordinary user)
//! mounts at the default path and at `--path`, runs a command, commits,
//! unmounts, sees the host daemon end itself once idle and its Store then
//! free, and mounts again on a new daemon. Without LAYERFS_DAEMON the live
//! half says NOT_RUN.
use layerfs_api::home::{self, paths, read_record};
use layerfs_protocol::sdk::SdkValue;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

fn tempdir(tag: &str) -> PathBuf {
    // short: a macOS host daemon's NFS mount and sockets live under it
    let dir = PathBuf::from(format!("/tmp/lfs-hm-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn t(s: &str) -> SdkValue {
    SdkValue::text(s)
}

fn call(home: &Path, name: &str, args: &[(&str, SdkValue)]) -> Result<SdkValue, (String, String)> {
    let args = SdkValue::Map(
        args.iter()
            .map(|(n, v)| ((*n).to_owned(), v.clone()))
            .collect(),
    );
    layerfs_api::call(Some(crate::root::root_of(home)), name, args, &mut |_| {})
        .map_err(|r| (r.code, r.message))
}

fn ok(home: &Path, name: &str, args: &[(&str, SdkValue)]) -> SdkValue {
    call(home, name, args).unwrap_or_else(|e| panic!("{name}: {e:?}"))
}

fn refused(home: &Path, name: &str, args: &[(&str, SdkValue)]) -> (String, String) {
    match call(home, name, args) {
        Ok(value) => panic!("{name} answered {value:?}"),
        Err(refusal) => refusal,
    }
}

fn mount(extra: &[(&'static str, SdkValue)]) -> Vec<(&'static str, SdkValue)> {
    let mut args = vec![("project", t("shop/api")), ("branch", t("dev"))];
    args.extend(extra.iter().cloned());
    args
}

/// A home with Store `shop`, project `shop/api` and Branch `dev`.
fn home_with_project(tag: &str) -> PathBuf {
    let home = tempdir(tag);
    home::open(&home).unwrap();
    let folder = home.join("source");
    std::fs::create_dir(&folder).unwrap();
    std::fs::write(folder.join("README.md"), "on the host\n").unwrap();
    ok(&home, "store.create", &[("name", t("shop"))]);
    ok(
        &home,
        "project.init",
        &[
            ("project", t("shop/api")),
            ("folder", t(&folder.display().to_string())),
        ],
    );
    ok(
        &home,
        "branch.fork",
        &[
            ("project", t("shop/api")),
            ("name", t("dev")),
            ("from", t("main")),
        ],
    );
    home
}

#[test]
fn host_mount_refusals_come_before_any_effect() {
    let home = home_with_project("refusals");
    let host = paths::sandbox_dir(&home, "host");
    let (code, message) = refused(&home, "sandbox.create", &[("name", t("host"))]);
    assert_eq!(code, "InvalidInput", "{message}");
    assert!(message.contains("built-in host environment"), "{message}");
    let both = mount(&[("sandbox", t("s1")), ("host", SdkValue::Bool(true))]);
    assert_eq!(refused(&home, "workspace.mount", &both).0, "InvalidInput");
    assert_eq!(
        refused(&home, "workspace.mount", &mount(&[])).0,
        "InvalidInput"
    );
    let stray = mount(&[("sandbox", t("s1")), ("path", t("/tmp"))]);
    assert_eq!(refused(&home, "workspace.mount", &stray).0, "InvalidInput");
    // `--path` must be an existing empty directory the caller owns
    let full = home.join("full");
    std::fs::create_dir(&full).unwrap();
    std::fs::write(full.join("kept"), "x").unwrap();
    for path in [full.clone(), home.join("missing"), full.join("kept")] {
        let args = mount(&[
            ("host", SdkValue::Bool(true)),
            ("path", t(&path.display().to_string())),
        ]);
        let (code, message) = refused(&home, "workspace.mount", &args);
        assert_eq!(code, "InvalidInput", "{}: {message}", path.display());
    }
    assert_eq!(std::fs::read(full.join("kept")).unwrap(), b"x");
    // macOS serves host Workspaces over NFS: no writeback, refused first
    if cfg!(target_os = "macos") {
        let args = mount(&[
            ("host", SdkValue::Bool(true)),
            ("writeback", SdkValue::Bool(true)),
        ]);
        let (code, message) = refused(&home, "workspace.mount", &args);
        assert_eq!(code, "Unsupported", "{message}");
    }
    assert!(!host.exists(), "a refusal made the host environment");
    std::fs::remove_dir_all(&home).unwrap();
}

/// Waits up to `wait` for `done`.
fn until(wait: Duration, done: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + wait;
    while !done() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    true
}

fn daemon_pid(home: &Path) -> Option<u32> {
    let record = paths::sandbox_dir(home, "host").join("daemon/shop/record.json");
    let value = read_record(&record).ok().flatten()?;
    u32::try_from(value.get_int("pid")?).ok()
}

fn alive(pid: u32) -> bool {
    layerfs_os::process::LocalProcess::observe(pid).is_ok_and(|p| p.alive())
}

#[test]
fn host_mode_mounts_runs_commits_and_ends_idle() {
    let Ok(daemon) = std::env::var("LAYERFS_DAEMON") else {
        eprintln!("NOT_RUN: LAYERFS_DAEMON unset, no live host mount");
        return;
    };
    // the host daemon ends after 1.5 s idle here (hidden test knob)
    std::env::set_var("LAYERFS_TEST_HOST_IDLE_MS", "1500");
    let home = home_with_project("live");
    ok(
        &home,
        "machine.update",
        &[
            ("machine", t(layerfs_home::names::HOST_MACHINE)),
            ("daemon", t(&daemon)),
        ],
    );
    // the default path: <home>/sandbox/host/workspaces/<name>
    let mounted = ok(
        &home,
        "workspace.mount",
        &mount(&[("host", SdkValue::Bool(true)), ("name", t("work"))]),
    );
    assert_eq!(
        mounted.get_text("workspace"),
        Some("host:work"),
        "{mounted:?}"
    );
    let path = mounted.get_text("path").unwrap().to_owned();
    let expected = paths::sandbox_dir(&home, "host").join("workspaces/work");
    assert!(
        Path::new(&path).ends_with("sandbox/host/workspaces/work"),
        "{path} is not {}",
        expected.display()
    );
    // a second mount at an empty folder the caller owns
    let folder = home.join("checkout");
    std::fs::create_dir(&folder).unwrap();
    let at = ok(
        &home,
        "workspace.mount",
        &mount(&[
            ("host", SdkValue::Bool(true)),
            ("name", t("there")),
            ("path", t(&folder.display().to_string())),
        ]),
    );
    let real = folder.canonicalize().unwrap();
    assert_eq!(at.get_text("path"), Some(real.to_str().unwrap()), "{at:?}");
    assert_eq!(
        std::fs::read_to_string(real.join("README.md")).unwrap(),
        "on the host\n"
    );
    // one daemon of the Store holds both
    let pid = daemon_pid(&home).expect("a host daemon record");
    let ran = ok(
        &home,
        "workspace.exec",
        &[
            ("workspace", t("host:work")),
            ("command", t("cat README.md && echo made > NEW.md && id -u")),
        ],
    );
    assert_eq!(ran.get("exit_code"), Some(&SdkValue::Int(0)), "{ran:?}");
    let stdout = ran.get_text("stdout").unwrap_or_default().to_owned();
    let uid = layerfs_home::lock::flock::euid();
    assert_eq!(
        stdout,
        format!("on the host\n{uid}\n"),
        "commands run as the caller"
    );
    ok(
        &home,
        "workspace.commit",
        &[("workspace", t("host:work")), ("message", t("on the host"))],
    );
    // the host environment is built in: never removed
    let (code, message) = refused(&home, "sandbox.remove", &[("sandbox", t("host"))]);
    assert_eq!(code, "InvalidInput", "{message}");
    // the Store is in use while its host daemon runs
    let (code, message) = refused(&home, "store.remove", &[("store", t("shop"))]);
    assert_eq!(code, "InUse", "{message}");
    ok(&home, "workspace.unmount", &[("workspace", t("host:work"))]);
    ok(
        &home,
        "workspace.unmount",
        &[("workspace", t("host:there"))],
    );
    assert!(real.is_dir(), "the --path folder is the caller's and stays");
    assert_eq!(std::fs::read_dir(&real).unwrap().count(), 0);
    let read = ok(
        &home,
        "file.read",
        &[
            ("project", t("shop/api")),
            ("branch", t("dev")),
            ("path", t("/NEW.md")),
        ],
    );
    assert_eq!(read.get_text("text"), Some("made\n"));
    // idle: it ends itself and writes the marker
    assert!(
        until(Duration::from_secs(20), || !alive(pid)),
        "the host daemon {pid} did not end once idle"
    );
    // a new mount starts another daemon, and the ended one's records go
    ok(
        &home,
        "workspace.mount",
        &mount(&[("host", SdkValue::Bool(true)), ("name", t("again"))]),
    );
    let next = daemon_pid(&home).expect("a new host daemon record");
    assert_ne!(next, pid);
    ok(
        &home,
        "workspace.unmount",
        &[("workspace", t("host:again"))],
    );
    assert!(
        until(Duration::from_secs(20), || !alive(next)),
        "the second host daemon did not end once idle"
    );
    // ended idle, the host daemon holds its Store no longer
    ok(&home, "store.remove", &[("store", t("shop"))]);
    std::env::remove_var("LAYERFS_TEST_HOST_IDLE_MS");
    std::fs::remove_dir_all(&home).unwrap();
}
