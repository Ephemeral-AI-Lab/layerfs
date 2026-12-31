//! The `fuse-user` route (host mode on Linux): the real daemon binary runs
//! as an ordinary user, mounts through the setuid `fusermount3` helper
//! without `allow_other` (with it only when asked and `/etc/fuse.conf`
//! allows it, #1207), serves commands of its own identity and detaches
//! with fusermount3 -u. A missing or denied abort control must unwind Attach.
//!
//! Needs `/dev/fuse` and `fusermount3` on `PATH` (package `fuse3`). Run as
//! an ordinary user, the daemon and every command are that user. Run as root
//! (the nightly mount lane), the test starts the daemon and its commands as
//! `nobody` (65534), mounts the shared `fusectl` tree first, and also checks
//! that root itself cannot enter the mount.
#![cfg(target_os = "linux")]

#[allow(dead_code)]
#[path = "../support/install/host.rs"]
mod host;

use layerfs_history::{BranchId, WorkspaceId};
use layerfs_protocol::{
    daemon::{
        Answer, Call, CommitControl, ControlCode, DaemonPhase, HelloRequest, ReadyMount, Reply,
        Request, WorkspaceToken,
    },
    duplex::{self, Connection},
    provision::daemon_setup::{DaemonLimits, DaemonSetup},
    sdk::SdkValue,
    DaemonStore, KernelRoute,
};
use nix::unistd::{chown, Gid, Uid};
use std::{
    fs::{self, File},
    io::{BufRead, BufReader},
    net::{SocketAddr, TcpStream},
    os::unix::{fs::PermissionsExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

const CLIENT_PRIVATE: [u8; 32] = [91; 32];
const SERVER_PRIVATE: [u8; 32] = [92; 32];
const NOBODY: u32 = 65534;

/// The identity the daemon and its commands run as.
fn user() -> (u32, u32) {
    if Uid::effective().is_root() {
        (NOBODY, NOBODY)
    } else {
        (Uid::effective().as_raw(), Gid::effective().as_raw())
    }
}
fn as_user(command: &mut Command) -> &mut Command {
    if Uid::effective().is_root() {
        let (uid, gid) = user();
        command.uid(uid).gid(gid);
    }
    command
}
/// A directory of the user's, `0700` unless `mode` says otherwise.
fn owned(path: &Path, mode: u32) {
    fs::create_dir_all(path).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    let (uid, gid) = user();
    chown(path, Some(uid.into()), Some(gid.into())).unwrap();
}
/// An ordinary command of the user's, launched by plain exec.
fn shell(script: &str) -> Output {
    as_user(Command::new("sh").args(["-c", script]))
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

struct Daemon {
    child: Child,
    address: Option<SocketAddr>,
    log: PathBuf,
    directory: PathBuf,
}
impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        // a mount the test left (a failed assertion) goes first
        if let Ok(table) = fs::read_to_string("/proc/self/mountinfo") {
            for point in table.lines().filter_map(|line| line.split(' ').nth(4)) {
                if Path::new(point).starts_with(&self.directory) {
                    let _ = Command::new(layerfs_fuse::fusermount::HELPER)
                        .args(["-u", "-z", point])
                        .output();
                }
            }
        }
        let _ = fs::remove_dir_all(&self.directory);
    }
}

/// A fresh daemon directory holding an installed Store, its setup on the
/// `fuse-user` route and `places/` for explicit targets.
fn prepared(label: &str, command: (u32, u32)) -> (PathBuf, DaemonSetup) {
    if Uid::effective().is_root() {
        host::shared_control();
    }
    let directory =
        std::env::temp_dir().join(format!("layerfs-fuse-user-{label}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&directory);
    owned(&directory, 0o755);
    owned(&directory.join("mounts"), 0o700);
    owned(&directory.join("places"), 0o755);
    owned(&directory.join("store"), 0o700);
    let store = directory.join("store/store.sqlite");
    let fixture = host::Fixture::new(&format!("fuse-user-{label}"), store.to_str());
    fs::copy(&fixture.project.store.path, &store).unwrap();
    let mut manifest = fixture.project.manifest.clone();
    manifest.daemon_sqlite = Some("3.50.4".to_owned());
    fixture.cleanup();
    fs::set_permissions(&store, fs::Permissions::from_mode(0o600)).unwrap();
    let (uid, gid) = user();
    chown(&store, Some(uid.into()), Some(gid.into())).unwrap();
    let setup = DaemonSetup {
        listen: "127.0.0.1:0".into(),
        private_key: SERVER_PRIVATE,
        control_peer: duplex::public_key(&CLIENT_PRIVATE).unwrap(),
        route: KernelRoute::FuseUser,
        overlay: directory
            .join("overlay/template.sqlite")
            .display()
            .to_string(),
        mounts: directory.join("mounts").display().to_string(),
        command_uid: command.0,
        command_gid: command.1,
        limits: DaemonLimits {
            connections: 8,
            handshake_ms: 10_000,
            cache_bytes: 8 * 1024 * 1024,
            namespaces: 16,
            pager_kib: 1024,
            serial_low_water: 256,
        },
        store: DaemonStore::Sqlite {
            locator: manifest.locator.clone(),
            install: Some(manifest),
        },
        idle_exit: None,
    };
    (directory, setup)
}
/// Starts the binary as the user; with `listening`, returns once it reported
/// its listener.
fn start(directory: PathBuf, setup: &DaemonSetup, listening: bool) -> Daemon {
    start_with(directory, setup, listening, None)
}
/// [`start`] with `helpers` first on the daemon's `PATH`.
fn start_with(
    directory: PathBuf,
    setup: &DaemonSetup,
    listening: bool,
    helpers: Option<&Path>,
) -> Daemon {
    owned(&directory.join("config"), 0o700);
    let config = directory.join("config/daemon.setup");
    fs::write(&config, setup.encode().unwrap()).unwrap();
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();
    let (uid, gid) = user();
    chown(&config, Some(uid.into()), Some(gid.into())).unwrap();
    let log = directory.join("daemon.log");
    let mut command = Command::new(env!("CARGO_BIN_EXE_layerfs-daemon"));
    if let Some(helpers) = helpers {
        let path = std::env::var("PATH").unwrap_or_default();
        command.env("PATH", format!("{}:{path}", helpers.display()));
    }
    let child = as_user(&mut command)
        .arg("--config")
        .arg(&config)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(File::create(&log).unwrap()))
        .spawn()
        .unwrap();
    let mut daemon = Daemon {
        child,
        address: None,
        log,
        directory,
    };
    if listening {
        let stdout = daemon.child.stdout.take().unwrap();
        let (send, receive) = mpsc::sync_channel(1);
        thread::spawn(move || {
            let mut line = String::new();
            let _ = send.send(BufReader::new(stdout).read_line(&mut line).map(|_| line));
        });
        match receive.recv_timeout(Duration::from_secs(20)) {
            Ok(Ok(line)) if line.starts_with("LAYERFS_DAEMON_LISTEN ") => {
                daemon.address = line["LAYERFS_DAEMON_LISTEN ".len()..].trim().parse().ok();
            }
            other => panic!(
                "no listener ({other:?}); log:\n{}",
                fs::read_to_string(&daemon.log).unwrap_or_default()
            ),
        }
    }
    daemon
}
struct Control {
    connection: Connection,
    next: u64,
}
impl Control {
    fn new(daemon: &Daemon) -> Self {
        let stream =
            TcpStream::connect_timeout(&daemon.address.unwrap(), Duration::from_secs(2)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let server = duplex::public_key(&SERVER_PRIVATE).unwrap();
        let mut control = Self {
            connection: duplex::initiate(stream, &CLIENT_PRIVATE, server).unwrap(),
            next: 1,
        };
        match control.call(Request::Hello(HelloRequest {
            expected_instance: None,
            wait_for_store: false,
        })) {
            Reply::Hello(status) => assert_eq!(status.phase, DaemonPhase::ControlReady),
            other => panic!("{other:?}"),
        }
        control
    }
    fn call(&mut self, request: Request) -> Reply {
        let call = Call {
            id: self.next,
            request,
        };
        self.next += 1;
        self.connection.send.send(&call.encode().unwrap()).unwrap();
        Answer::decode(self.connection.receive.receive().unwrap())
            .unwrap()
            .reply
    }
    fn bind(&mut self, tag: u8) -> WorkspaceToken {
        match self.call(Request::Mount {
            workspace: WorkspaceId::from_authority([tag; 32]).unwrap(),
            target: layerfs_protocol::daemon::BindTarget::Id(BranchId::from_authority([55; 16])),
            place: layerfs_protocol::daemon::MountPlace::default(),
        }) {
            Reply::Bound { token, .. } => token,
            other => panic!("{other:?}"),
        }
    }
    fn attach(
        &mut self,
        token: WorkspaceToken,
        writeback: bool,
        name: Option<&str>,
        target: Option<&Path>,
    ) -> Reply {
        self.call(Request::Attach {
            token,
            writeback,
            name: name.map(str::to_owned),
            target: target.map(|path| path.display().to_string()),
            allow_other: false,
        })
    }
    /// A user mount requires a writable abort control. Check disposal and
    /// release the bind if this host does not expose it to the user.
    fn ready(&mut self, token: WorkspaceToken, reply: Reply, point: &Path) -> Option<ReadyMount> {
        match reply {
            Reply::Ready(ready) => {
                assert!(ready.receipt.abort_bound, "{:?}", ready.receipt);
                Some(*ready)
            }
            Reply::Refused(refusal) => {
                assert_eq!(refusal.code, ControlCode::Failed, "{refusal:?}");
                assert_eq!(refusal.phase, "attach:abort", "{refusal:?}");
                assert!(
                    refusal.detail.contains("Permission denied")
                        || refusal.detail.contains("FUSE abort control unavailable"),
                    "{refusal:?}"
                );
                assert!(row(point).is_none(), "failed attach left a mount");
                assert_eq!(
                    self.call(Request::ReleaseUnattached(token)),
                    Reply::Unmounted(token, layerfs_protocol::daemon::CommitKnowledge::Absent)
                );
                eprintln!("NOT_RUN: serving requires a writable abort control: {refusal:?}");
                None
            }
            other => panic!("{other:?}"),
        }
    }
    fn commit(&mut self, token: WorkspaceToken) {
        match self.call(Request::Commit(
            CommitControl {
                caller: None,
                token,
                force: false,
                message: Some("host mode".into()),
                expected: None,
            },
            None,
        )) {
            Reply::Committed {
                merged: None,
                folded: false,
                ..
            } => {}
            other => panic!("{other:?}"),
        }
    }
    fn unmount(&mut self, token: WorkspaceToken) {
        let Reply::Revoked(generation, ticket) = self.call(Request::RevokeForUnmount(token)) else {
            panic!("failed to revoke {token:?}");
        };
        assert_eq!(generation, token);
        let done = self.call(Request::DetachRevoked(token, ticket));
        assert!(
            matches!(&done, Reply::ForceUnmounted(closed) if closed.token == token),
            "{done:?}"
        );
    }
}
/// The mount-table row at exactly `point`: (type, source, super options).
fn row(point: &Path) -> Option<(String, String, String)> {
    let table = fs::read_to_string("/proc/self/mountinfo").unwrap();
    table.lines().rev().find_map(|line| {
        let fields: Vec<&str> = line.split(' ').collect();
        if Path::new(fields.get(4)?) != point {
            return None;
        }
        let dash = fields.iter().position(|field| *field == "-")?;
        Some((
            fields.get(dash + 1)?.to_string(),
            fields.get(dash + 2)?.to_string(),
            fields.get(dash + 3)?.to_string(),
        ))
    })
}
fn written(point: &Path, name: &str, text: &str) {
    let file = point.join(name);
    let out = shell(&format!(
        "printf '%s' '{text}' > '{}' && cat '{}'",
        file.display(),
        file.display()
    ));
    assert!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), text);
}
fn deadline_ok(started: Instant) {
    assert!(
        started.elapsed() < Duration::from_secs(100),
        "test ran too long"
    );
}

/// An explicit empty target is adopted, served to the user's commands
/// without `allow_other`, committed, and kept empty after unmount.
#[test]
fn a_user_daemon_mounts_at_an_explicit_target_and_commits() {
    let started = Instant::now();
    let (directory, setup) = prepared("target", user());
    let target = directory.join("places/work");
    owned(&target, 0o755);
    let daemon = start(directory, &setup, true);
    let mut control = Control::new(&daemon);
    let token = control.bind(1);
    let reply = control.attach(token, false, Some("named"), Some(&target));
    let Some(ready) = control.ready(token, reply, &target) else {
        assert_eq!(fs::read_dir(&target).unwrap().count(), 0);
        return;
    };
    let point = fs::canonicalize(&target).unwrap();
    assert_eq!(Path::new(&ready.directory), point);
    let (kind, source, options) = row(&point).expect("mounted at the target");
    assert_eq!((kind.as_str(), source.as_str()), ("fuse", "layerfs"));
    assert!(
        options.contains(&format!("user_id={}", user().0)),
        "{options}"
    );
    assert!(!options.contains("allow_other"), "{options}");
    written(&point, "hello.txt", "hello from host mode");
    if Uid::effective().is_root() {
        // without allow_other the kernel refuses every other identity
        let refused = fs::metadata(point.join("hello.txt")).unwrap_err();
        assert_eq!(refused.raw_os_error(), Some(nix::libc::EACCES), "{refused}");
    }
    control.commit(token);
    control.unmount(token);
    assert!(row(&point).is_none(), "detached");
    assert!(point.is_dir(), "an adopted target is kept");
    assert_eq!(fs::read_dir(&point).unwrap().count(), 0);
    assert_eq!(
        fs::read_dir(daemon.directory.join("mounts"))
            .unwrap()
            .count(),
        0
    );
    deadline_ok(started);
}

/// Without a target the mount is the home's named folder, removed at
/// unmount; the writeback cache is negotiated on this route too.
#[test]
fn a_user_daemon_mounts_in_its_home_with_writeback() {
    let started = Instant::now();
    let (directory, setup) = prepared("home", user());
    let daemon = start(directory, &setup, true);
    let mut control = Control::new(&daemon);
    let token = control.bind(2);
    let point = daemon.directory.join("mounts/named");
    let reply = control.attach(token, true, Some("named"), None);
    let Some(ready) = control.ready(token, reply, &point) else {
        assert!(!point.exists());
        return;
    };
    assert_eq!(Path::new(&ready.directory), point);
    assert!(ready.receipt.writeback(), "{:?}", ready.receipt);
    written(&point, "cached.txt", "through the page cache");
    control.commit(token);
    control.unmount(token);
    assert!(row(&point).is_none());
    assert!(!point.exists(), "the home's folder goes with the mount");
    deadline_ok(started);
}

/// A non-empty target is refused before any mount. A valid target detaches.
#[test]
fn a_user_daemon_refuses_a_full_target_and_forces_when_it_can() {
    let started = Instant::now();
    let (directory, setup) = prepared("force", user());
    let full = directory.join("places/full");
    owned(&full, 0o755);
    fs::write(full.join("note"), b"x").unwrap();
    let daemon = start(directory, &setup, true);
    let mut control = Control::new(&daemon);
    let token = control.bind(3);
    match control.attach(token, false, None, Some(&full)) {
        Reply::Refused(refusal) => {
            assert_eq!(refusal.code, ControlCode::Invalid);
            assert_eq!(refusal.phase, "attach:target");
        }
        other => panic!("{other:?}"),
    }
    assert!(row(&full).is_none());
    let point = daemon.directory.join("mounts/named");
    let reply = control.attach(token, false, Some("named"), None);
    let Some(ready) = control.ready(token, reply, &point) else {
        assert!(!point.exists());
        return;
    };
    assert_eq!(Path::new(&ready.directory), point);
    control.unmount(token);
    assert!(row(&point).is_none());
    deadline_ok(started);
}

/// A new empty folder on a writable 9p filesystem (a WSL2 Windows drive under
/// `/mnt`), or none where this machine has no such drive.
fn on_a_windows_drive(label: &str) -> Option<PathBuf> {
    let mounts = fs::read_to_string("/proc/self/mounts").ok()?;
    for line in mounts.lines() {
        let mut fields = line.split(' ');
        let (Some(_), Some(point), Some("9p")) = (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        for parent in [Path::new(point).join("Users/Public"), PathBuf::from(point)] {
            let target = parent.join(format!("layerfs-{label}-{}", std::process::id()));
            if fs::create_dir(&target).is_ok() {
                return Some(target);
            }
        }
    }
    None
}

/// A target on 9p (a WSL2 Windows drive) is refused `Invalid` at
/// `attach:target`, before fusermount3 runs, naming its place (#1206).
#[test]
fn a_user_daemon_refuses_a_target_on_a_windows_drive() {
    let Some(target) = on_a_windows_drive("9p") else {
        eprintln!("NOT_RUN: no writable 9p mount (a WSL2 Windows drive) on this machine");
        return;
    };
    let started = Instant::now();
    let (directory, setup) = prepared("9p", user());
    let daemon = start(directory, &setup, true);
    let mut control = Control::new(&daemon);
    let token = control.bind(4);
    let reply = control.attach(token, false, None, Some(&target));
    let mounted = row(&target);
    fs::remove_dir(&target).unwrap();
    match reply {
        Reply::Refused(refusal) => {
            assert_eq!(refusal.code, ControlCode::Invalid);
            assert_eq!(refusal.phase, "attach:target");
            assert!(
                refusal.detail.contains("is on a 9p filesystem"),
                "{refusal:?}"
            );
        }
        other => panic!("{other:?}"),
    }
    assert!(mounted.is_none());
    deadline_ok(started);
}

/// `allow_other` (#1207) only when asked, and only when `/etc/fuse.conf`
/// allows it. With `user_allow_other` the mount carries it, is served and
/// committed as usual, and (as root, the daemon being `nobody`) another
/// identity enters under permission checks. Without it the Attach is
/// refused `Unsupported` before any mount, its bind released. Which of the
/// two runs is this host's setting; both leave the target empty.
#[test]
fn a_user_daemon_shares_its_mount_only_when_asked_and_allowed() {
    let started = Instant::now();
    let (directory, setup) = prepared("share", user());
    let target = directory.join("places/shared");
    owned(&target, 0o755);
    let daemon = start(directory, &setup, true);
    let mut control = Control::new(&daemon);
    let token = control.bind(5);
    let allowed = layerfs_os::share::allows_other_here().unwrap();
    let point = fs::canonicalize(&target).unwrap();
    let shared = control.call(Request::Attach {
        token,
        writeback: false,
        name: Some("shared".into()),
        target: Some(point.display().to_string()),
        allow_other: true,
    });
    match shared {
        reply if allowed => {
            let Some(ready) = control.ready(token, reply, &point) else {
                assert_eq!(fs::read_dir(&point).unwrap().count(), 0);
                return;
            };
            assert_eq!(Path::new(&ready.directory), point);
            let (_, _, options) = row(&point).expect("mounted at the target");
            assert!(options.contains("allow_other"), "{options}");
            written(&point, "shared.txt", "seen by others");
            if Uid::effective().is_root() {
                // root is not the mount owner (`nobody` is): it enters now
                let text = fs::read_to_string(point.join("shared.txt")).unwrap();
                assert_eq!(text, "seen by others");
            }
            control.commit(token);
            control.unmount(token);
            assert!(row(&point).is_none(), "detached");
        }
        Reply::SdkRefused(refusal) if !allowed => {
            assert_eq!(refusal.code, "Unsupported", "{refusal:?}");
            assert_eq!(
                refusal.detail.get("phase"),
                Some(&SdkValue::text("attach:allow-other"))
            );
            assert!(refusal.message.contains("user_allow_other"), "{refusal:?}");
            assert_eq!(refusal.detail.get("released"), Some(&SdkValue::Bool(true)));
            assert!(row(&point).is_none(), "nothing mounted");
        }
        other => panic!("user_allow_other {allowed}: {other:?}"),
    }
    assert_eq!(fs::read_dir(&point).unwrap().count(), 0);
    deadline_ok(started);
}

/// On this route commands must share the daemon's identity: another
/// command identity refuses startup before anything is served.
#[test]
fn a_user_daemon_refuses_another_command_identity() {
    let (uid, gid) = user();
    let (directory, setup) = prepared("identity", (uid + 1, gid));
    let mut daemon = start(directory, &setup, false);
    let deadline = Instant::now() + Duration::from_secs(20);
    let status = loop {
        if let Some(status) = daemon.child.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "daemon did not refuse");
        thread::sleep(Duration::from_millis(20));
    };
    assert!(!status.success());
    let log = fs::read_to_string(&daemon.log).unwrap();
    assert!(log.contains("fuse-user route"), "{log}");
}

/// A `fusermount3` first on the daemon's `PATH`: `script` serves a mount,
/// while `-u` goes to the real helper.
fn fake_helper(directory: &Path, script: &str) -> PathBuf {
    let helpers = directory.join("helpers");
    owned(&helpers, 0o755);
    let fake = helpers.join(layerfs_fuse::fusermount::HELPER);
    fs::write(&fake, script).unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    helpers
}
/// A helper returns a real FUSE descriptor but mounts a different source.
/// Attach must keep custody without ever calling the detach helper.
#[test]
fn attach_does_not_detach_a_foreign_mount() {
    let (directory, setup) = prepared("foreign", user());
    let target = directory.join("places/foreign");
    owned(&target, 0o755);
    let helpers = fake_helper(
        &directory,
        r#"#!/bin/sh
if [ "$1" = -u ]; then touch "$(dirname "$0")/detached"; exit 1; fi
options=$(printf '%s' "$2" | sed 's/fsname=layerfs/fsname=foreign/')
exec /usr/bin/fusermount3 -o "$options" -- "$4"
"#,
    );
    let daemon = start_with(directory, &setup, true, Some(&helpers));
    let mut control = Control::new(&daemon);
    let token = control.bind(6);
    let reply = control.attach(token, false, None, Some(&target));
    assert!(
        matches!(
            &reply,
            Reply::Refused(refusal)
                if refusal.code == ControlCode::Unknown && refusal.phase == "unmount:still_mounted"
        ),
        "{reply:?}"
    );
    assert_eq!(row(&target).unwrap().1, "foreign");
    assert!(!helpers.join("detached").exists());
    // Only the fixture owns the mount and may remove it.
    let status = as_user(Command::new("/usr/bin/fusermount3").arg("-u").arg(&target))
        .status()
        .unwrap();
    assert!(status.success());
    assert!(row(&target).is_none());
}

/// One attach through a fake helper: refused `Failed` at `attach:mount`,
/// in about the helper deadline, with the words of `expected`; the entry
/// returns to Unattached, nothing is mounted at the target and the
/// binding unmounts.
fn helper_refusal(label: &str, script: &str, expected: &[&str]) {
    let started = Instant::now();
    let (directory, setup) = prepared(label, user());
    let target = directory.join("places/work");
    owned(&target, 0o755);
    let helpers = fake_helper(&directory, script);
    let daemon = start_with(directory, &setup, true, Some(&helpers));
    let mut control = Control::new(&daemon);
    let token = control.bind(4);
    let asked = Instant::now();
    match control.attach(token, false, None, Some(&target)) {
        Reply::Refused(refusal) => {
            assert_eq!(
                (refusal.code, refusal.phase.as_str()),
                (ControlCode::Failed, "attach:mount"),
                "{refusal:?}"
            );
            for words in expected {
                assert!(refusal.detail.contains(words), "{words}: {refusal:?}");
            }
        }
        other => panic!("{other:?}"),
    }
    let took = asked.elapsed();
    let wait = layerfs_fuse::fusermount::HELPER_WAIT;
    assert!(took >= wait && took < wait * 2, "{took:?}");
    let target = fs::canonicalize(&target).unwrap();
    assert!(row(&target).is_none(), "{:?}", row(&target));
    assert_eq!(fs::read_dir(&target).unwrap().count(), 0);
    assert_eq!(
        control.call(Request::ReleaseUnattached(token)),
        Reply::Unmounted(token, layerfs_protocol::daemon::CommitKnowledge::Absent)
    );
    deadline_ok(started);
}

/// A helper that never answers is killed at its deadline and reaped; the
/// mount table shows nothing at the target, so the attach is refused as
/// one that mounted nothing.
#[test]
fn a_stalled_helper_is_killed_at_its_deadline() {
    helper_refusal(
        "stalled",
        "#!/bin/sh\nif [ \"$1\" = -u ]; then exec /usr/bin/fusermount3 \"$@\"; fi\nexec sleep 600\n",
        &["no answer in", "killed", "reaped", "nothing mounted at the target"],
    );
}

/// A helper that mounts but whose device never reaches the daemon (this
/// one keeps it and stalls): past the deadline it is killed and reaped,
/// the mount it left is found in the mount table and detached once, and
/// the refusal says so.
#[test]
fn a_mount_left_by_a_failed_helper_is_detached_once() {
    helper_refusal(
        "left",
        "#!/usr/bin/python3\n\
         import os, socket, subprocess, sys, time\n\
         if sys.argv[1] == '-u':\n    \
             os.execv('/usr/bin/fusermount3', ['fusermount3'] + sys.argv[1:])\n\
         mine, theirs = socket.socketpair()\n\
         subprocess.run(['/usr/bin/fusermount3'] + sys.argv[1:], stdin=theirs,\n    \
             env=dict(os.environ, _FUSE_COMMFD='0'), check=True)\n\
         held = socket.recv_fds(mine, 1, 1)\n\
         time.sleep(600)\n",
        &[
            "no answer in",
            "killed",
            "reaped",
            "the mount it left was detached",
        ],
    );
}

/// The helper mounted successfully but lost the device, and its one cleanup
/// attempt failed. The daemon cannot release this binding as unattached.
#[test]
fn an_unsettled_helper_keeps_the_binding_and_is_not_replayed() {
    let (directory, setup) = prepared("unsettled", user());
    let target = directory.join("places/work");
    owned(&target, 0o755);
    let helpers = fake_helper(
        &directory,
        r#"#!/usr/bin/python3
import os, socket, subprocess, sys
with open(os.path.join(os.path.dirname(__file__), "calls"), "a") as log:
    print(sys.argv[1], file=log)
if sys.argv[1] != "-o":
    sys.exit(1)
mine, theirs = socket.socketpair()
subprocess.run(['/usr/bin/fusermount3'] + sys.argv[1:], stdin=theirs,
               env=dict(os.environ, _FUSE_COMMFD='0'), check=True)
theirs.close()
socket.recv_fds(mine, 1, 1)
"#,
    );
    let daemon = start_with(directory, &setup, true, Some(&helpers));
    let mut control = Control::new(&daemon);
    let token = control.bind(7);
    let reply = control.attach(token, false, None, Some(&target));
    assert!(
        matches!(&reply, Reply::Refused(refusal)
        if refusal.code == ControlCode::Failed && refusal.phase == "attach:mount"
        && refusal.detail.contains("the mount it left remains")),
        "{reply:?}"
    );
    assert_eq!(row(&target).unwrap().1, "layerfs");
    assert!(matches!(
        control.call(Request::ReleaseUnattached(token)),
        Reply::Refused(_)
    ));
    assert!(matches!(
        control.attach(token, false, None, Some(&target)),
        Reply::Refused(_)
    ));
    assert_eq!(
        fs::read_to_string(helpers.join("calls")).unwrap(),
        "-o\n-u\n"
    );
    assert!(
        as_user(Command::new("/usr/bin/fusermount3").arg("-u").arg(&target))
            .status()
            .unwrap()
            .success()
    );
    assert!(row(&target).is_none());
}
