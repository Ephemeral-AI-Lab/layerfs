//! Live `workspace.exec` root-exit behaviour (layerfs-project#212):
//! answering when the root exits while a background descendant holds stdout,
//! stderr or >64 KiB stdin, reporting `output_held`, keeping the descendant
//! running until `workspace.cancel` or `sandbox.remove` ends it.
#![cfg(feature = "machine")]
use layerfs_api::home;
use layerfs_os::process::LocalProcess;
use layerfs_protocol::sdk::SdkValue;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

fn tempdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("lfs-bg-{tag}-{}", std::process::id()));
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
        .map_err(|e| (e.code, e.message))
}

fn ok(home: &Path, name: &str, args: &[(&str, SdkValue)]) -> SdkValue {
    call(home, name, args).unwrap_or_else(|e| panic!("{name}: {e:?}"))
}

/// Drops test homes cleanly and kills any host daemon left under `--config <home>/`.
struct Cleanup {
    home: PathBuf,
    source: PathBuf,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        layerfs_api::close_idle(Duration::ZERO);
        let needle = format!("--config {}/", self.home.display());
        if let Ok(out) = std::process::Command::new("ps")
            .args(["-axww", "-o", "pid=,command="])
            .output()
        {
            for line in String::from_utf8_lossy(&out.stdout).lines() {
                if line.contains("layerfs-daemon") && line.contains(&needle) {
                    if let Some(pid) = line.split_whitespace().next() {
                        let _ = std::process::Command::new("kill")
                            .args(["-s", "KILL", pid])
                            .status();
                    }
                }
            }
        }
        let _ = std::fs::remove_dir_all(&self.home);
        let _ = std::fs::remove_dir_all(&self.source);
    }
}

fn setup_project(tag: &str, daemon: &Path) -> (Cleanup, PathBuf, PathBuf) {
    let home = tempdir(&format!("{tag}-home"));
    let source = tempdir(&format!("{tag}-src"));
    std::fs::write(source.join("README.md"), "hello\n").unwrap();
    home::open(&home).unwrap();
    ok(
        &home,
        "machine.update",
        &[
            ("machine", t(layerfs_home::names::HOST_MACHINE)),
            ("daemon", t(&daemon.display().to_string())),
        ],
    );
    ok(&home, "store.create", &[("name", t("shop"))]);
    ok(
        &home,
        "project.init",
        &[
            ("project", t("shop/api")),
            ("folder", t(&source.display().to_string())),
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
    let cleanup = Cleanup {
        home: home.clone(),
        source: source.clone(),
    };
    (cleanup, home, source)
}

fn daemon_path() -> Option<PathBuf> {
    if let Ok(path) =
        std::env::var("LAYERFS_DAEMON").or_else(|_| std::env::var("LAYERFS_TEST_DAEMON"))
    {
        let path = PathBuf::from(path);
        return path.is_file().then_some(path);
    }
    let exe = std::env::current_exe().ok()?;
    let target = exe.parent()?.parent()?;
    let candidate = target.join("layerfs-daemon");
    candidate.is_file().then_some(candidate)
}

#[cfg(target_os = "linux")]
fn has_fusermount3() -> bool {
    std::env::var_os("PATH").is_some_and(|paths| {
        std::env::split_paths(&paths).any(|dir| dir.join("fusermount3").is_file())
    })
}

#[cfg(not(target_os = "linux"))]
fn has_fusermount3() -> bool {
    true
}

/// Why this user cannot open `/dev/fuse` (missing, or a container that does not
/// pass it through or lets only root open it), or None when it can. fusermount3
/// opens it as the calling user, so an unprivileged host mount needs exactly
/// this; opening it and closing the descriptor at once mounts nothing.
#[cfg(target_os = "linux")]
fn fuse_unopenable() -> Option<String> {
    let opened = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/fuse");
    opened.err().map(|error| error.to_string())
}

#[cfg(not(target_os = "linux"))]
fn fuse_unopenable() -> Option<String> {
    None
}

#[test]
fn workspace_exec_answers_on_root_exit_reports_output_held_and_cancel_ends_descendant() {
    if cfg!(target_os = "linux") && nix::unistd::Uid::effective().is_root() {
        eprintln!("NOT_RUN: workspace.mount --host refuses root; run as an ordinary user with fusermount3");
        return;
    }
    if cfg!(target_os = "linux") && !has_fusermount3() {
        eprintln!("NOT_RUN: fusermount3 is not installed for unprivileged host FUSE mounts");
        return;
    }
    if let Some(why) = fuse_unopenable() {
        eprintln!("NOT_RUN: this user cannot open /dev/fuse for a host FUSE mount: {why}");
        return;
    }
    let Some(daemon) = daemon_path() else {
        eprintln!("NOT_RUN: layerfs-daemon binary not found");
        return;
    };
    let (_cleanup, home, _source) = setup_project("host", &daemon);
    let mounted = ok(
        &home,
        "workspace.mount",
        &[
            ("project", t("shop/api")),
            ("host", SdkValue::Bool(true)),
            ("branch", t("dev")),
            ("name", t("one")),
        ],
    );
    let ws = mounted.get_text("workspace").unwrap().to_owned();
    let ws_path = PathBuf::from(mounted.get_text("path").unwrap());

    // 1. Clean command: short form omits output_held, long form sets it false.
    let clean_short = ok(
        &home,
        "workspace.exec",
        &[("workspace", t(&ws)), ("command", t("echo ok"))],
    );
    assert_eq!(clean_short.get_int("exit_code"), Some(0));
    assert_eq!(clean_short.get_text("stdout"), Some("ok\n"));
    assert_eq!(clean_short.get("output_held"), None, "{clean_short:?}");

    let clean_long = ok(
        &home,
        "workspace.exec",
        &[
            ("workspace", t(&ws)),
            ("command", t("echo ok")),
            ("detail", SdkValue::Bool(true)),
        ],
    );
    assert_eq!(
        clean_long.get("output_held"),
        Some(&SdkValue::Bool(false)),
        "{clean_long:?}"
    );

    // 2. Background descendant holding stdout/stderr: answers well before sleep N ends,
    // reports output_held: true, keeps child alive, and workspace.cancel ends it.
    let sleep_secs = layerfs_sandbox::spawn::POST_EXIT_DRAIN.as_secs() + 6;
    let cmd = format!("sleep {sleep_secs} & echo $! > bg.pid && echo hi");
    let started = Instant::now();
    let held = ok(
        &home,
        "workspace.exec",
        &[("workspace", t(&ws)), ("command", t(&cmd))],
    );
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(sleep_secs - 2),
        "workspace.exec waited for background sleep: {elapsed:?}"
    );
    assert_eq!(held.get_int("exit_code"), Some(0), "{held:?}");
    assert_eq!(held.get_text("stdout"), Some("hi\n"), "{held:?}");
    assert_eq!(
        held.get("output_held"),
        Some(&SdkValue::Bool(true)),
        "{held:?}"
    );

    let bg_pid: u32 = std::fs::read_to_string(ws_path.join("bg.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let bg_proc = LocalProcess::observe(bg_pid).unwrap();
    assert!(
        bg_proc.alive(),
        "background child must stay running after workspace.exec answers"
    );

    let cancelled = ok(&home, "workspace.cancel", &[("workspace", t(&ws))]);
    assert!(
        cancelled.get_text("signal").is_some(),
        "expected cancel to signal background child: {cancelled:?}"
    );
    assert!(
        !bg_proc.alive(),
        "workspace.cancel must end background descendant"
    );
    let second_cancel = ok(&home, "workspace.cancel", &[("workspace", t(&ws))]);
    assert_eq!(
        second_cancel.get("already_ended"),
        Some(&SdkValue::Bool(true)),
        "{second_cancel:?}"
    );

    // 3. >64 KiB stdin while a descendant explicitly holds fd 3 with stdout/stderr redirected:
    // answers immediately with output_held omitted (false), unforced unmount refuses Busy,
    // and forced unmount ends the lingering descendant.
    let stdin_cmd = format!(
        "exec 3<&0; (sleep {sleep_secs}; cat <&3 >/dev/null) </dev/null >/dev/null 2>&1 & echo $! > stdin.pid && echo hi"
    );
    let started = Instant::now();
    let held_stdin = ok(
        &home,
        "workspace.exec",
        &[
            ("workspace", t(&ws)),
            ("command", t(&stdin_cmd)),
            ("stdin", SdkValue::Bytes(vec![b'z'; 128 * 1024])),
        ],
    );
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(sleep_secs - 2),
        "workspace.exec blocked on >64 KiB stdin: {elapsed:?}"
    );
    assert_eq!(held_stdin.get_int("exit_code"), Some(0), "{held_stdin:?}");
    assert_eq!(
        held_stdin.get_text("stdout"),
        Some("hi\n"),
        "{held_stdin:?}"
    );
    assert_eq!(
        held_stdin.get("output_held"),
        None,
        "redirected background child holding only stdin must omit output_held: {held_stdin:?}"
    );

    let stdin_pid: u32 = std::fs::read_to_string(ws_path.join("stdin.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let stdin_proc = LocalProcess::observe(stdin_pid).unwrap();
    assert!(
        stdin_proc.alive(),
        "stdin background child must stay running until unmount"
    );

    let (busy_code, _) = call(
        &home,
        "workspace.unmount",
        &[("workspace", t(&ws)), ("discard", SdkValue::Bool(true))],
    )
    .unwrap_err();
    assert_eq!(busy_code, "Busy", "unforced unmount must refuse Busy");

    ok(
        &home,
        "workspace.unmount",
        &[
            ("workspace", t(&ws)),
            ("discard", SdkValue::Bool(true)),
            ("force", SdkValue::Bool(true)),
        ],
    );
    assert!(
        !stdin_proc.alive(),
        "forced unmount must end lingering background descendant"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn sandbox_remove_force_ends_lingering_descendant() {
    let Some(daemon) = daemon_path() else {
        eprintln!("NOT_RUN: layerfs-daemon binary not found");
        return;
    };
    let (_cleanup, home, _source) = setup_project("sbx", &daemon);
    ok(
        &home,
        "sandbox.create",
        &[
            ("name", t("bg")),
            ("machine", t(layerfs_home::names::HOST_MACHINE)),
        ],
    );
    let mounted = ok(
        &home,
        "workspace.mount",
        &[
            ("project", t("shop/api")),
            ("sandbox", t("bg")),
            ("branch", t("dev")),
            ("name", t("one")),
        ],
    );
    let ws = mounted.get_text("workspace").unwrap().to_owned();
    let ws_path = PathBuf::from(mounted.get_text("path").unwrap());

    let sleep_secs = layerfs_sandbox::spawn::POST_EXIT_DRAIN.as_secs() + 6;
    let stdin_cmd = format!(
        "exec 3<&0; (sleep {sleep_secs}; cat <&3 >/dev/null) </dev/null >/dev/null 2>&1 & echo $! > stdin.pid && echo hi"
    );
    let started = Instant::now();
    let held = ok(
        &home,
        "workspace.exec",
        &[
            ("workspace", t(&ws)),
            ("command", t(&stdin_cmd)),
            ("stdin", SdkValue::Bytes(vec![b'z'; 128 * 1024])),
        ],
    );
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(sleep_secs - 2),
        "workspace.exec blocked on >64 KiB stdin: {elapsed:?}"
    );
    assert_eq!(held.get_int("exit_code"), Some(0), "{held:?}");
    assert_eq!(held.get("output_held"), None, "{held:?}");

    let stdin_pid: u32 = std::fs::read_to_string(ws_path.join("stdin.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let stdin_proc = LocalProcess::observe(stdin_pid).unwrap();
    assert!(stdin_proc.alive());

    ok(
        &home,
        "sandbox.remove",
        &[("sandbox", t("bg")), ("force", SdkValue::Bool(true))],
    );
    assert!(
        !stdin_proc.alive(),
        "sandbox.remove --force must end lingering background descendant"
    );
}
