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

/// What a live test leaves when it fails midway, undone when it ends either
/// way: each daemon still running with the home in its command line (its
/// `--config` is under the home, whether or not a record still names it) is
/// killed, each mount under the home is forced off (`umount -f` on macOS,
/// `fusermount3 -uz` on Linux), and the home goes.
struct Leftovers(PathBuf);

impl Drop for Leftovers {
    fn drop(&mut self) {
        let home = &self.0;
        let named = format!("--config {}/", home.display());
        let listed = std::process::Command::new("ps")
            .args(["-axww", "-o", "pid=,command="])
            .output();
        let listed = listed.map(|out| out.stdout).unwrap_or_default();
        for line in String::from_utf8_lossy(&listed).lines() {
            let mut words = line.split_whitespace();
            let Some(pid) = words.next() else { continue };
            if line.contains("layerfs-daemon") && line.contains(&named) {
                let _ = std::process::Command::new("kill")
                    .args(["-s", "KILL", pid])
                    .status();
            }
        }
        let real = home.canonicalize().unwrap_or_else(|_| home.clone());
        for point in mount_points_under(&real) {
            let _ = match cfg!(target_os = "linux") {
                true => std::process::Command::new("fusermount3")
                    .args(["-uz", &point])
                    .status(),
                false => std::process::Command::new("/sbin/umount")
                    .args(["-f", &point])
                    .status(),
            };
        }
        let _ = std::fs::remove_dir_all(home);
    }
}

/// The mount points in this process's mount table under `root`.
fn mount_points_under(root: &Path) -> Vec<String> {
    let root = root.display().to_string();
    let points: Vec<String> = if cfg!(target_os = "linux") {
        let table = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
        (table.lines())
            .filter_map(|line| line.split(' ').nth(4).map(str::to_owned))
            .collect()
    } else {
        let listing = std::process::Command::new("/sbin/mount").output();
        let listing = listing.map(|out| out.stdout).unwrap_or_default();
        (String::from_utf8_lossy(&listing).lines())
            .filter_map(|line| Some(line.split(" on ").nth(1)?.split(" (").next()?.to_owned()))
            .collect()
    };
    (points.into_iter())
        .filter(|point| point.starts_with(&format!("{root}/")))
        .collect()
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
    let _leftovers = Leftovers(home.clone());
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
    // ended idle, the host daemon holds its Store no longer, nor its
    // machine: the daemons' K can change
    ok(&home, "store.remove", &[("store", t("shop"))]);
    ok(
        &home,
        "machine.update",
        &[
            ("machine", t(layerfs_home::names::HOST_MACHINE)),
            ("workspaces", SdkValue::Int(8)),
        ],
    );
    // the removed Store's ended daemon is forgotten: the host environment
    // reads no Store that is gone
    ok(&home, "sandbox.get", &[("sandbox", t("host"))]);
    let listed = ok(&home, "sandbox.list", &[]);
    assert!(!format!("{listed:?}").contains("shop"), "{listed:?}");
    // nor lists it: its run folder went too, so with Store mall mounted the
    // host environment's one log is mall's, read without --store
    let gone = paths::sandbox_dir(&home, "host").join("daemon/shop");
    assert!(!gone.exists(), "{}", gone.display());
    ok(&home, "store.create", &[("name", t("mall"))]);
    let source = home.join("source");
    ok(
        &home,
        "project.init",
        &[
            ("project", t("mall/web")),
            ("folder", t(&source.display().to_string())),
        ],
    );
    ok(
        &home,
        "branch.fork",
        &[
            ("project", t("mall/web")),
            ("name", t("dev")),
            ("from", t("main")),
        ],
    );
    ok(
        &home,
        "workspace.mount",
        &[
            ("project", t("mall/web")),
            ("branch", t("dev")),
            ("host", SdkValue::Bool(true)),
            ("name", t("mall")),
        ],
    );
    let log = call(&home, "sandbox.log", &[("sandbox", t("host"))]);
    ok(&home, "workspace.unmount", &[("workspace", t("host:mall"))]);
    let log = log.expect("the host environment's one log, mall's");
    assert!(
        format!("{log:?}").contains("LAYERFS_DAEMON_LISTEN"),
        "{log:?}"
    );
    std::env::remove_var("LAYERFS_TEST_HOST_IDLE_MS");
}

/// Whether `point` is a mount point in this process's mount table: Linux
/// reads `/proc/self/mountinfo`, macOS `mount`'s listing. Neither enters
/// the point, which a dead daemon's mount would hold.
fn mounted(point: &Path) -> bool {
    // the table names the real path (macOS: `/tmp` is `/private/tmp`)
    let real = (point.parent().and_then(|parent| parent.canonicalize().ok()))
        .zip(point.file_name())
        .map_or(point.to_path_buf(), |(parent, name)| parent.join(name));
    let point = real.display().to_string();
    if cfg!(target_os = "linux") {
        let table = std::fs::read_to_string("/proc/self/mountinfo").unwrap();
        table
            .lines()
            .any(|line| line.split(' ').nth(4) == Some(point.as_str()))
    } else {
        let listing = std::process::Command::new("/sbin/mount").output().unwrap();
        String::from_utf8_lossy(&listing.stdout).contains(&format!(" on {point} "))
    }
}

/// A host daemon killed behind control's back (H-5) is lost, not ended: it
/// wrote no idle marker. The next mount reclaims it, and the mounts it
/// left in this kernel's mount table (`fusermount3 -uz` on Linux, `umount
/// -f` on macOS) are cleared with their folders in the mount home; a new
/// daemon serves the mount. On Linux the host mount may ask for the
/// kernel's writeback cache (`--writeback`), which macOS refuses first.
#[test]
fn a_killed_host_daemon_s_mounts_are_cleared_and_writeback_runs_on_linux() {
    let Ok(daemon) = std::env::var("LAYERFS_DAEMON") else {
        eprintln!("NOT_RUN: LAYERFS_DAEMON unset, no live host mount");
        return;
    };
    let home = home_with_project("killed");
    let _leftovers = Leftovers(home.clone());
    ok(
        &home,
        "machine.update",
        &[
            ("machine", t(layerfs_home::names::HOST_MACHINE)),
            ("daemon", t(&daemon)),
        ],
    );
    let writeback = cfg!(target_os = "linux");
    let mounted_at = ok(
        &home,
        "workspace.mount",
        &mount(&[
            ("host", SdkValue::Bool(true)),
            ("name", t("wb")),
            ("writeback", SdkValue::Bool(writeback)),
        ]),
    );
    let point = PathBuf::from(mounted_at.get_text("path").unwrap());
    assert!(mounted(&point), "{} is not mounted", point.display());
    let ran = ok(
        &home,
        "workspace.exec",
        &[
            ("workspace", t("host:wb")),
            ("command", t("echo cached > CACHED.md && cat CACHED.md")),
        ],
    );
    assert_eq!(ran.get_text("stdout"), Some("cached\n"), "{ran:?}");
    ok(
        &home,
        "workspace.commit",
        &[("workspace", t("host:wb")), ("message", t("writeback"))],
    );
    let read = ok(
        &home,
        "file.read",
        &[
            ("project", t("shop/api")),
            ("branch", t("dev")),
            ("path", t("/CACHED.md")),
        ],
    );
    assert_eq!(read.get_text("text"), Some("cached\n"));
    // the daemon killed behind control's back
    let pid = daemon_pid(&home).expect("a host daemon record");
    let killed = std::process::Command::new("kill")
        .args(["-s", "KILL", &pid.to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
    assert!(
        until(Duration::from_secs(10), || !alive(pid)),
        "the host daemon {pid} outlived KILL"
    );
    // its mount stays in the table until the next placement reclaims it
    assert!(mounted(&point), "the dead daemon's mount went by itself");
    ok(
        &home,
        "workspace.mount",
        &mount(&[("host", SdkValue::Bool(true)), ("name", t("after"))]),
    );
    assert!(!mounted(&point), "the dead daemon's mount stays");
    assert!(!point.exists(), "its folder in the mount home stays");
    let next = daemon_pid(&home).expect("a new host daemon record");
    assert_ne!(next, pid);
    ok(
        &home,
        "workspace.unmount",
        &[("workspace", t("host:after"))],
    );
    // stop the new daemon now instead of waiting for its idle exit
    let _ = std::process::Command::new("kill")
        .args(["-TERM", &next.to_string()])
        .status();
    assert!(until(Duration::from_secs(10), || !alive(next)));
}

/// A host daemon folder its record no longer names (a start killed between
/// its spawn and the save of its record): the next mount of that Store
/// stops the daemon the folder notes and starts a new one, and once no
/// daemon runs and no start holds the folder's turn the entry holds the
/// Store no longer, so `store remove` is not refused `InUse` forever.
#[test]
fn an_unrecorded_host_daemon_is_reclaimed_and_holds_its_store_no_longer() {
    let Ok(daemon) = std::env::var("LAYERFS_DAEMON") else {
        eprintln!("NOT_RUN: LAYERFS_DAEMON unset, no live host mount");
        return;
    };
    let home = home_with_project("orphan");
    let _leftovers = Leftovers(home.clone());
    ok(
        &home,
        "machine.update",
        &[
            ("machine", t(layerfs_home::names::HOST_MACHINE)),
            ("daemon", t(&daemon)),
        ],
    );
    let folder = paths::sandbox_dir(&home, "host");
    let records = folder.join("daemon/shop");
    // the records go, and so does what this process keeps of the daemon:
    // the next call is as a new process's
    let forget = || {
        std::fs::remove_dir_all(&records).unwrap();
        layerfs_sandbox::lifecycle::registry::forget(&folder).unwrap();
    };
    ok(
        &home,
        "workspace.mount",
        &mount(&[("host", SdkValue::Bool(true)), ("name", t("one"))]),
    );
    ok(&home, "workspace.unmount", &[("workspace", t("host:one"))]);
    let first = daemon_pid(&home).expect("a host daemon record");
    // its record gone, its run folder and process kept
    forget();
    ok(
        &home,
        "workspace.mount",
        &mount(&[("host", SdkValue::Bool(true)), ("name", t("two"))]),
    );
    let second = daemon_pid(&home).expect("a new host daemon record");
    assert_ne!(second, first);
    assert!(!alive(first), "the unrecorded daemon {first} still runs");
    ok(&home, "workspace.unmount", &[("workspace", t("host:two"))]);
    // record gone again, and the start's `daemon.process` too: the daemon
    // is found by its exact command line, and a decoy that names the same
    // setup with one more argument after it is left alone
    forget();
    let environment = read_record(&folder.join("record.json")).unwrap().unwrap();
    let environment = environment.get("environment").unwrap();
    let run = Path::new(environment.get_text("directory").unwrap()).join("daemon/shop");
    std::fs::remove_file(run.join("daemon.process")).unwrap();
    let setup = run.join("config/daemon.setup").display().to_string();
    let listed = std::process::Command::new("ps")
        .args(["-ww", "-o", "command=", "-p", &second.to_string()])
        .output()
        .unwrap();
    let command = String::from_utf8_lossy(&listed.stdout).into_owned();
    assert!(command.contains(&format!("--config {setup}")), "{command}");
    // `read` is a shell builtin, so the decoy is one process with no child
    // left behind once it is killed; it waits on a pipe never written
    let mut decoy = std::process::Command::new("sh")
        .args(["-c", "read line", "decoy", "--config", &setup, "extra"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let three = call(
        &home,
        "workspace.mount",
        &mount(&[("host", SdkValue::Bool(true)), ("name", t("three"))]),
    );
    let decoy_ran = decoy.try_wait().unwrap().is_none();
    let _ = decoy.kill();
    let _ = decoy.wait();
    assert!(three.is_ok(), "{three:?}");
    assert!(decoy_ran, "the decoy was signalled");
    assert!(!alive(second), "the unrecorded daemon {second} still runs");
    let third = daemon_pid(&home).expect("a third host daemon record");
    ok(
        &home,
        "workspace.unmount",
        &[("workspace", t("host:three"))],
    );
    // record gone again, and now its daemon too: nothing holds the Store
    forget();
    let _ = std::process::Command::new("kill")
        .args(["-s", "KILL", &third.to_string()])
        .status();
    assert!(until(Duration::from_secs(10), || !alive(third)));
    ok(&home, "store.remove", &[("store", t("shop"))]);
}

/// Two first host mounts at once on a fresh home: one makes the built-in
/// host environment, the other waits for that create on the same turn and
/// mounts in it, rather than being refused `Busy` while it is made.
#[test]
fn two_first_host_mounts_at_once_both_mount() {
    let Ok(daemon) = std::env::var("LAYERFS_DAEMON") else {
        eprintln!("NOT_RUN: LAYERFS_DAEMON unset, no live host mount");
        return;
    };
    let home = home_with_project("first");
    let _leftovers = Leftovers(home.clone());
    ok(
        &home,
        "machine.update",
        &[
            ("machine", t(layerfs_home::names::HOST_MACHINE)),
            ("daemon", t(&daemon)),
        ],
    );
    assert!(!paths::sandbox_dir(&home, "host").exists());
    let start = std::sync::Arc::new(std::sync::Barrier::new(2));
    let mounts: Vec<_> = ["a", "b"]
        .into_iter()
        .map(|name| {
            let (home, start) = (home.clone(), start.clone());
            std::thread::spawn(move || {
                start.wait();
                call(
                    &home,
                    "workspace.mount",
                    &mount(&[("host", SdkValue::Bool(true)), ("name", t(name))]),
                )
            })
        })
        .collect();
    // both end before either is judged, so neither outlives the home
    let mounted: Vec<_> = mounts.into_iter().map(|m| m.join().unwrap()).collect();
    for mounted in mounted {
        assert!(mounted.is_ok(), "{mounted:?}");
    }
    for name in ["host:a", "host:b"] {
        ok(&home, "workspace.unmount", &[("workspace", t(name))]);
    }
    if let Some(pid) = daemon_pid(&home) {
        let _ = std::process::Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .status();
        assert!(until(Duration::from_secs(10), || !alive(pid)));
    }
}

/// Every page of `workspace.changes` with `limit` rows (and `path`, when
/// given), in order: each page's items as `(path, change, type)`.
fn pages(home: &Path, limit: i64, path: Option<&str>) -> Vec<Vec<(String, String, String)>> {
    let mut pages = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let mut args = vec![
            ("workspace", t("host:pages")),
            ("limit", SdkValue::Int(limit)),
        ];
        args.extend(path.map(|path| ("path", t(path))));
        args.extend(cursor.as_deref().map(|cursor| ("cursor", t(cursor))));
        let page = ok(home, "workspace.changes", &args);
        // the short form: `partial` only when true, `type` only when not a file
        assert_eq!(page.get("partial"), None, "{page:?}");
        let Some(SdkValue::List(items)) = page.get("items") else {
            panic!("{page:?}");
        };
        let text = |item: &SdkValue, key: &str, usual: &str| {
            item.get_text(key).unwrap_or(usual).to_owned()
        };
        pages.push(
            (items.iter())
                .map(|item| {
                    let path = text(item, "path", "");
                    (path, text(item, "change", ""), text(item, "type", "file"))
                })
                .collect(),
        );
        assert!(pages.len() < 1000, "the cursor does not end");
        match page.get_text("next_cursor") {
            Some(next) => cursor = Some(next.to_owned()),
            None => return pages,
        }
    }
}

#[test]
fn workspace_changes_pages_every_change_once() {
    let Ok(daemon) = std::env::var("LAYERFS_DAEMON") else {
        eprintln!("NOT_RUN: LAYERFS_DAEMON unset, no live host mount");
        return;
    };
    let home = home_with_project("pages");
    let _leftovers = Leftovers(home.clone());
    ok(
        &home,
        "machine.update",
        &[
            ("machine", t(layerfs_home::names::HOST_MACHINE)),
            ("daemon", t(&daemon)),
        ],
    );
    ok(
        &home,
        "workspace.mount",
        &mount(&[("host", SdkValue::Bool(true)), ("name", t("pages"))]),
    );
    // a base file changed, and new folders three deep whose files' names
    // sort after their folders' own bindings: a small page holds a file
    // whose folder was made on an earlier page
    let made = "echo more >> README.md && mkdir -p a/b/c z \
        && for i in $(seq 1 40); do echo $i > a/b/c/f$i; done \
        && for i in $(seq 1 30); do echo $i > z/g$i; done";
    let ran = ok(
        &home,
        "workspace.exec",
        &[("workspace", t("host:pages")), ("command", t(made))],
    );
    assert_eq!(ran.get("exit_code"), Some(&SdkValue::Int(0)), "{ran:?}");
    let mut expected = vec![
        (
            "/README.md".to_owned(),
            "modified".to_owned(),
            "file".to_owned(),
        ),
        ("/a".to_owned(), "added".to_owned(), "dir".to_owned()),
        ("/a/b".to_owned(), "added".to_owned(), "dir".to_owned()),
        ("/a/b/c".to_owned(), "added".to_owned(), "dir".to_owned()),
        ("/z".to_owned(), "added".to_owned(), "dir".to_owned()),
    ];
    for i in 1..=40 {
        expected.push((
            format!("/a/b/c/f{i}"),
            "added".to_owned(),
            "file".to_owned(),
        ));
    }
    for i in 1..=30 {
        expected.push((format!("/z/g{i}"), "added".to_owned(), "file".to_owned()));
    }
    expected.sort();
    // one page holds every row
    let whole = pages(&home, 1000, None);
    assert_eq!(whole.len(), 1, "{whole:?}");
    let mut listed = whole.concat();
    listed.sort();
    assert_eq!(listed, expected);
    // pages of 7 rows name the same changes, each once, every page in path
    // order of its own
    let small = pages(&home, 7, None);
    assert!(small.len() > 10, "{} pages", small.len());
    for page in &small {
        assert!(page.len() <= 7, "{page:?}");
    }
    let mut listed = small.concat();
    listed.sort();
    assert_eq!(listed, expected, "pages of 7");
    // under one folder: the same changes there, page by page
    let mut under = pages(&home, 5, Some("/a/b")).concat();
    under.sort();
    let wanted: Vec<_> = (expected.iter())
        .filter(|(path, _, _)| path.starts_with("/a/b/") || path == "/a/b")
        .cloned()
        .collect();
    assert_eq!(under, wanted);
    // a cursor carries its filter: another path is refused, none is its own
    let first = ok(
        &home,
        "workspace.changes",
        &[
            ("workspace", t("host:pages")),
            ("limit", SdkValue::Int(5)),
            ("path", t("/a")),
        ],
    );
    let cursor = first
        .get_text("next_cursor")
        .expect("more pages")
        .to_owned();
    let (code, message) = refused(
        &home,
        "workspace.changes",
        &[
            ("workspace", t("host:pages")),
            ("path", t("/z")),
            ("cursor", t(&cursor)),
        ],
    );
    assert_eq!(code, "InvalidInput", "{message}");
    ok(
        &home,
        "workspace.changes",
        &[("workspace", t("host:pages")), ("cursor", t(&cursor))],
    );
    ok(
        &home,
        "workspace.unmount",
        &[
            ("workspace", t("host:pages")),
            ("discard", SdkValue::Bool(true)),
        ],
    );
}

#[cfg(target_os = "macos")]
#[test]
fn host_apfsx_preserves_open_fd_pwrite_restricted_dirs_and_user_fseventsd() {
    let Ok(daemon) = std::env::var("LAYERFS_DAEMON") else {
        eprintln!("NOT_RUN: LAYERFS_DAEMON unset, no live host mount");
        return;
    };
    let home = home_with_project("apfsx-r1");
    let _guard = Leftovers(home.clone());
    ok(
        &home,
        "machine.update",
        &[
            ("machine", t(layerfs_home::names::HOST_MACHINE)),
            ("daemon", t(&daemon)),
        ],
    );
    let ws = home.join("r1-ws");
    std::fs::create_dir(&ws).unwrap();
    let mounted = ok(
        &home,
        "workspace.mount",
        &mount(&[
            ("name", t("r1")),
            ("host", SdkValue::Bool(true)),
            ("path", t(&ws.display().to_string())),
        ]),
    );
    assert_eq!(
        mounted.get_text("workspace"),
        Some("host:r1"),
        "{mounted:?}"
    );

    std::fs::create_dir(ws.join(".fseventsd")).unwrap();
    std::fs::write(ws.join(".fseventsd/no_log"), b"keep\n").unwrap();
    std::fs::create_dir_all(ws.join("p1/p2")).unwrap();
    std::fs::write(ws.join("p1/p2/g.txt"), b"v1\n").unwrap();
    std::fs::write(ws.join("a.txt"), vec![b'f'; 8192]).unwrap();
    ok(
        &home,
        "workspace.commit",
        &[("workspace", t("host:r1")), ("message", t("seed"))],
    );

    std::thread::sleep(Duration::from_millis(5));
    std::fs::write(ws.join("p1/p2/g.txt"), b"v2-changed\n").unwrap();
    std::fs::set_permissions(ws.join("p1"), std::fs::Permissions::from_mode(0o644)).unwrap();

    use std::io::{Seek, Write};
    let mut held = std::fs::OpenOptions::new()
        .write(true)
        .open(ws.join("a.txt"))
        .unwrap();
    held.seek(std::io::SeekFrom::Start(0)).unwrap();
    held.write_all(&[b'Q'; 4096]).unwrap();
    held.flush().unwrap();

    let changes = ok(&home, "workspace.changes", &[("workspace", t("host:r1"))]);
    let SdkValue::List(items) = changes.get("items").unwrap() else {
        panic!("expected items list: {changes:?}");
    };
    let paths: Vec<&str> = items.iter().filter_map(|i| i.get_text("path")).collect();
    assert!(
        paths.contains(&"/p1/p2/g.txt"),
        "missed /p1/p2/g.txt: {paths:?}"
    );
    assert!(
        paths.contains(&"/a.txt"),
        "missed open-fd overwrite /a.txt: {paths:?}"
    );

    let committed = ok(
        &home,
        "workspace.commit",
        &[
            ("workspace", t("host:r1")),
            ("message", t("open-fd-and-644")),
        ],
    );
    assert_ne!(
        committed.get("unchanged"),
        Some(&SdkValue::Bool(true)),
        "{committed:?}"
    );
    assert!(committed.get_text("commit").is_some(), "{committed:?}");
    drop(held);

    let read_a = ok(
        &home,
        "file.read",
        &[
            ("project", t("shop/api")),
            ("branch", t("dev")),
            ("path", t("/a.txt")),
        ],
    );
    assert!(
        read_a.get_text("text").unwrap().starts_with("QQQQQQ"),
        "open-fd overwrite missing from commit"
    );
    let read_g = ok(
        &home,
        "file.read",
        &[
            ("project", t("shop/api")),
            ("branch", t("dev")),
            ("path", t("/p1/p2/g.txt")),
        ],
    );
    assert_eq!(read_g.get_text("text"), Some("v2-changed\n"));
    let read_fse = ok(
        &home,
        "file.read",
        &[
            ("project", t("shop/api")),
            ("branch", t("dev")),
            ("path", t("/.fseventsd/no_log")),
        ],
    );
    assert_eq!(read_fse.get_text("text"), Some("keep\n"));

    let _ = std::fs::set_permissions(ws.join("p1"), std::fs::Permissions::from_mode(0o755));
    ok(
        &home,
        "workspace.unmount",
        &[
            ("workspace", t("host:r1")),
            ("discard", SdkValue::Bool(true)),
        ],
    );
}
