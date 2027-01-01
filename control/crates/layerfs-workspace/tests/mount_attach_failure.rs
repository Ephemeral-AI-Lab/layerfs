//! A mount the daemon refused (#1342). A definite refusal means the daemon
//! undid the bind: the call answers `Failed` in the daemon's words and drops
//! the record it wrote. When the daemon says it could not undo the bind
//! (`released: false`), or the outcome is not known (`Unknown`, a lost
//! answer), the record stays and the refusal names the Workspace. One request
//! is sent in every case.
//!
//! Nothing runs: a stand-in daemon answers Hello, and the Mount as each case
//! says, recording what it was sent.
use layerfs_history::WorkspaceId;
use layerfs_home::disk::{paths, write_record};
use layerfs_home::secret::keys;
use layerfs_protocol::daemon::{
    Answer, Call as ControlCall, ControlCode, ControlRefusal, DaemonBuild, DaemonPhase,
    DaemonStatus, Reply, Request,
};
use layerfs_protocol::duplex;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_sandbox::lifecycle::registry::{SandboxState, ENVIRONMENTS, SANDBOXES};
use layerfs_sandbox::record::{discovery, DaemonRecord, Local, WorkspaceRecord};
use layerfs_sandbox::route::daemon::channel::pool::{Controls, Dial};
use layerfs_sandbox::route::machine::{Call, Deploy, Host, Message};
use layerfs_workspace::route::dispatch;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const CLIENT_PRIVATE: [u8; 32] = [2; 32];
const DAEMON_PRIVATE: [u8; 32] = [1; 32];
const DAEMON_INSTANCE: [u8; 32] = [3; 32];
/// The sha256 of an empty file: the build of the daemon `Deploy::daemon` names.
const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
const USERNAME: &str = "fusermount3: could not determine username";
/// What the daemon says of a mount point an earlier mount of that name left.
const POINT: &str = "Workspace mount point /workspaces/w is still there";
const ATTACH_REFUSED: &str = "stand-in refusal at attach:mount";

#[derive(Clone, Copy)]
enum Attach {
    Refused(ControlCode, &'static str, &'static str),
    Drop,
    /// The daemon could not undo the bind of a mount it cannot serve.
    Kept,
    /// The bind was refused with this detail.
    Unbound(&'static str),
    /// Never asked: the daemon already holds as many Workspaces as it may.
    Full,
}

/// The requests the stand-in was sent, in order, Hello and Status left out:
/// `MountNamed <id>`.
type Sent = Arc<Mutex<Vec<String>>>;

fn id(workspace: &WorkspaceId) -> String {
    layerfs_protocol::sdk::hex(&workspace.to_bytes())
}

/// One connection, until the far side closes it (bounded by its read wait).
fn serve(stream: TcpStream, attach: Attach, seen: &Sent) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let Ok(mut channel) = duplex::accept(
        stream,
        &DAEMON_PRIVATE,
        duplex::public_key(&CLIENT_PRIVATE).unwrap(),
    ) else {
        return;
    };
    while let Ok(bytes) = channel.receive.receive() {
        let Ok(call) = ControlCall::decode(bytes) else {
            break;
        };
        let refused = |code, phase: &str, detail: &str| {
            Reply::Refused(ControlRefusal {
                code,
                phase: phase.to_owned(),
                moved: None,
                published: None,
                detail: detail.to_owned(),
            })
        };
        let reply = match call.request {
            Request::Hello(_) => Reply::Hello(DaemonStatus {
                instance: DAEMON_INSTANCE,
                phase: DaemonPhase::ControlReady,
                store_session: layerfs_protocol::daemon::StoreSession::Unknown,
                build: DaemonBuild::parse(&format!("unknown {EMPTY_SHA256}")).unwrap(),
            }),
            Request::Mount { workspace, .. } => {
                seen.lock()
                    .unwrap()
                    .push(format!("MountNamed {}", id(&workspace)));
                match attach {
                    Attach::Unbound(detail) => refused(ControlCode::Failed, "bind", detail),
                    Attach::Refused(code, phase, detail) => refused(code, phase, detail),
                    Attach::Kept => Reply::SdkRefused(SdkRefusal {
                        code: "Unsupported".to_owned(),
                        message: ATTACH_REFUSED.to_owned(),
                        detail: SdkValue::map([
                            ("phase", SdkValue::text("attach:writeback")),
                            ("released", SdkValue::Bool(false)),
                        ]),
                    }),
                    Attach::Drop | Attach::Full => break,
                }
            }
            Request::EndSession => Reply::SessionEnded,
            _ => break,
        };
        let answer = Answer { id: call.id, reply }.encode().unwrap();
        if channel.send.send(&answer).is_err() {
            break;
        }
    }
}

fn private(path: &Path) {
    std::fs::create_dir_all(path).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
}

/// The folders and records a running Sandbox `sandbox` with a daemon of
/// Store `shop` on `endpoint` leaves in `home`.
fn records(home: &Path, sandbox: &str, endpoint: SocketAddr) {
    let text = |value: &str| SdkValue::text(value);
    let directory = paths::sandbox_dir(home, sandbox);
    let daemon = discovery::daemon_dir(&directory, "shop");
    let run = home.join("run");
    for path in [&directory, &directory.join("daemon"), &daemon, &run] {
        private(path);
    }
    private(&directory.join("workspace"));
    keys::save_daemon_keys(
        &daemon,
        &SdkValue::map([
            ("endpoint", text(&endpoint.to_string())),
            ("secret", SdkValue::Bytes(CLIENT_PRIVATE.to_vec())),
            (
                "peer",
                SdkValue::Bytes(duplex::public_key(&DAEMON_PRIVATE).unwrap().to_vec()),
            ),
            ("instance", SdkValue::Bytes(DAEMON_INSTANCE.to_vec())),
        ]),
    )
    .unwrap();
    let local = DaemonRecord::local(Local {
        platform: "test".to_owned(),
        name: format!("layerfs-00000000-{sandbox}"),
        container: "ab".repeat(32),
        runtime: "process",
        uid: 1000,
        gid: 1000,
        directory: run.display().to_string(),
        process: None,
        port: None,
        image: "local".to_owned(),
        labels: Vec::new(),
        network: None,
    });
    // a process id alone, which says nothing of whose it is now: this test's
    let pid = SdkValue::Int(std::process::id().into());
    let served = local.clone().of_store("shop", 4).to_record();
    write_record(
        &daemon.join("record.json"),
        &layerfs_home::disk::with_field(served, "pid", pid),
    )
    .unwrap();
    write_record(
        &directory.join("record.json"),
        &SdkValue::map([
            ("layout", SdkValue::Int(5)),
            ("name", text(sandbox)),
            ("id", text(sandbox)),
            ("environment", local.to_record()),
            (
                "daemons",
                SdkValue::List(vec![SdkValue::map([
                    ("store", text("shop")),
                    ("workspaces", SdkValue::Int(4)),
                    ("state", text("started")),
                ])]),
            ),
            ("machine", text(layerfs_home::names::HOST_MACHINE)),
        ]),
    )
    .unwrap();
}

fn host(home: &Path, sandbox: &str, daemon: Option<String>) -> Host {
    Host {
        home: home.to_owned(),
        store: "shop".to_owned(),
        project: "api".to_owned(),
        sandbox: Some(sandbox.to_owned()),
        store_record: None,
        store_path: None,
        deploy: daemon.map(|daemon| Deploy {
            sandbox: None,
            local_dir: None,
            container_prefix: None,
            daemon: Some(daemon),
            image_archive: None,
            image: None,
            platform: None,
        }),
        postgresql: None,
        message: Message::Absent,
        reach_hint: None,
        others: Vec::new(),
    }
}

/// `workspace.mount` in Sandbox `sandbox` against the stand-in: the home it
/// ran in, what the stand-in was sent, and the call's answer.
fn mount(
    tag: &str,
    sandbox: &str,
    attach: Attach,
) -> (PathBuf, Sent, Result<SdkValue, SdkRefusal>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = listener.local_addr().unwrap();
    let sent: Sent = Arc::default();
    let seen = sent.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { return };
            let seen = seen.clone();
            std::thread::spawn(move || serve(stream, attach, &seen));
        }
    });
    let home = std::env::temp_dir().join(format!("lfs-attfail-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    private(&home);
    records(&home, sandbox, endpoint);
    let held = match attach {
        Attach::Full => 4,
        _ => 0,
    };
    for n in 1..=held {
        let (id, folder) = (format!("{n:064x}"), paths::sandbox_dir(&home, sandbox));
        let (name, point) = (format!("w{n}"), format!("/workspaces/w{n}"));
        let place = ("dev", point.as_str());
        WorkspaceRecord::mounted(id.clone(), Some(&name), ("api", "shop"), place, 1)
            .write(&folder.join("workspace").join(format!("{id}.json")))
            .unwrap();
    }
    // a host mount compares the answering daemon's build with the executable
    // `deploy.daemon` names: here an empty file, whose sha256 the Hello carries
    let empty = home.join("daemon");
    let daemon = layerfs_sandbox::record::built_ins::is_host(sandbox).then(|| {
        std::fs::write(&empty, b"").unwrap();
        empty.display().to_string()
    });
    let host = host(&home, sandbox, daemon);
    let directory = discovery::sandbox_dir(&host).unwrap();
    let dial = Dial {
        endpoint,
        secret: CLIENT_PRIVATE,
        peer: duplex::public_key(&DAEMON_PRIVATE).unwrap(),
        instance: DAEMON_INSTANCE,
    };
    SANDBOXES.lock().unwrap().insert(
        (directory.clone(), "shop".to_owned()),
        Arc::new(SandboxState {
            id: sandbox.to_owned(),
            store: "shop".to_owned(),
            name: format!("layerfs-00000000-{sandbox}"),
            directory: directory.clone(),
            runtime: None,
            daemon: None,
            workspaces: 4,
            identity: layerfs_sandbox::CommandIdentity {
                uid: 1000,
                gid: 1000,
            },
            controls: Controls::new(dial.open().unwrap(), dial),
        }),
    );
    let environment = layerfs_sandbox::backend::process::Sandbox::reopen_environment(
        home.join("run"),
        layerfs_sandbox::ContainerId::parse(&"ab".repeat(32)).unwrap(),
        Vec::new(),
    )
    .unwrap();
    ENVIRONMENTS.lock().unwrap().insert(
        directory.clone(),
        Arc::new(layerfs_sandbox::Sandbox::Process(environment)),
    );
    let answer = dispatch::call(
        host,
        Call::Mount {
            branch: Some("dev".to_owned()),
            name: None,
            writeback: false,
            allow_other: false,
            workspaces: None,
            target: Some(home.join("checkout").display().to_string()),
            force: false,
            caller: None,
        },
    );
    SANDBOXES
        .lock()
        .unwrap()
        .remove(&(directory.clone(), "shop".to_owned()));
    ENVIRONMENTS.lock().unwrap().remove(&directory);
    (home, sent, answer)
}

/// What the stand-in was sent, and the Workspace it bound.
fn asked(sent: &Sent) -> (Vec<String>, String) {
    let sent = sent.lock().unwrap().clone();
    let id = sent[0].strip_prefix("MountNamed ").unwrap().to_owned();
    (sent, id)
}

/// The daemon definitely refused the attach and undid the bind: the call
/// answers `Failed` in the daemon's words and phase, whatever the daemon's own
/// control code, with no `fix`, and no record of the Workspace is left.
#[test]
fn a_refused_attach_releases_the_workspace_the_mount_just_bound() {
    for (tag, sandbox, code, phase, said) in [
        (
            "release",
            "s1",
            ControlCode::Failed,
            "attach:mount",
            USERNAME,
        ),
        (
            "release-host",
            "host",
            ControlCode::Failed,
            "attach:mount",
            USERNAME,
        ),
        (
            "release-busy",
            "s1",
            ControlCode::Busy,
            "attach:directory",
            POINT,
        ),
    ] {
        let (home, sent, answer) = mount(tag, sandbox, Attach::Refused(code, phase, said));
        let refused = answer.expect_err("the mount is refused");
        let (sent, id) = asked(&sent);
        assert_eq!(sent, [format!("MountNamed {id}")], "{tag}");
        assert_eq!(
            (
                refused.code.as_str(),
                refused.detail.get_text("phase"),
                refused.detail.get("daemon"),
            ),
            ("Failed", Some(phase), Some(&SdkValue::Bool(true))),
            "{tag}: {refused:?}"
        );
        assert!(
            refused.message.contains(said) && !refused.message.contains("stays bound"),
            "{tag}: {refused:?}"
        );
        assert_eq!(refused.detail.get_text("fix"), None, "{tag}: {refused:?}");
        assert_eq!(refused.detail.get("placed"), None, "retired: {refused:?}");
        assert!(discovery::workspaces(&paths::sandbox_dir(&home, sandbox))
            .unwrap()
            .is_empty());
        std::fs::remove_dir_all(home).unwrap();
    }
}

/// The daemon could not undo the bind: the refusal says the Workspace stays
/// bound and names it, with the `fix` that ends it in a Sandbox; the host
/// environment is never removed, so its refusal has no such `fix`. The record
/// stays, so `workspace unmount` finds the Workspace.
#[test]
fn a_bind_the_daemon_could_not_undo_names_the_workspace_that_stays_bound() {
    for (tag, sandbox) in [("kept", "s1"), ("kept-host", "host")] {
        let (home, sent, answer) = mount(tag, sandbox, Attach::Kept);
        let refused = answer.expect_err("the mount is refused");
        let (sent, id) = asked(&sent);
        assert_eq!(sent, [format!("MountNamed {id}")], "{tag}");
        assert_eq!(refused.code, "Unsupported", "{tag}: {refused:?}");
        assert!(
            refused.message.contains(ATTACH_REFUSED) && refused.message.contains("stays bound"),
            "{tag}: {refused:?}"
        );
        let next = refused.detail.get("next").expect("next");
        assert_eq!(next.get_text("workspace"), Some(id.as_str()), "{tag}");
        let fix = format!("layerfs workspace unmount {sandbox}:{id}");
        assert_eq!(refused.detail.get_text("fix"), Some(&*fix), "{tag}");
        let rows = discovery::workspaces(&paths::sandbox_dir(&home, sandbox)).unwrap();
        assert_eq!(rows.len(), 1, "{tag}");
        assert_eq!(rows[0].1.id(), Some(id.as_str()), "{tag}");
        std::fs::remove_dir_all(home).unwrap();
    }
}

/// If Mount answers `Unknown` or its reply is lost, the Workspace may own a
/// kernel mount: its record stays, the refusal names it, and no second
/// request is sent. A lost reply says `attempted: true` in `detail` and `next`.
#[test]
fn an_unknown_attach_sends_no_unmount() {
    let unknown = Attach::Refused(ControlCode::Unknown, "attach:mount", ATTACH_REFUSED);
    for (tag, sandbox, attach) in [
        ("unknown", "s1", unknown),
        ("unknown-host", "host", unknown),
        ("drop", "s1", Attach::Drop),
    ] {
        let (home, sent, answer) = mount(tag, sandbox, attach);
        let refused = answer.expect_err("the mount is refused");
        let (sent, id) = asked(&sent);
        assert_eq!(sent, [format!("MountNamed {id}")], "{tag}");
        assert!(refused.message.contains("stay bound"), "{tag}: {refused:?}");
        // the recorded pid is not known to be the daemon's
        assert!(!refused.message.contains("`kill "), "{tag}: {refused:?}");
        let next = refused.detail.get("next").expect("next");
        assert_eq!(next.get_text("workspace"), Some(id.as_str()), "{tag}");
        let dir = paths::sandbox_dir(&home, sandbox);
        let rows = discovery::workspaces(&dir).unwrap();
        assert_eq!(
            rows.len(),
            1,
            "pending record must stay on unknown outcome ({tag})"
        );
        assert_eq!(rows[0].1.id(), Some(id.as_str()), "{tag}");
        if matches!(attach, Attach::Drop) {
            assert_eq!(
                (refused.detail.get("attempted"), next.get("attempted")),
                (Some(&SdkValue::Bool(true)), Some(&SdkValue::Bool(true))),
                "{tag}: {refused:?}"
            );
        }
        std::fs::remove_dir_all(home).unwrap();
    }
}

/// Ephemeral-AI-Lab/layerfs#1277: a daemon that could make no session to its
/// PostgreSQL server refuses the bind in its engine's text. The call says it
/// plainly, `Unavailable`, with the check to run; any other refusal of a bind
/// is answered as it came.
#[test]
fn a_bind_refused_for_want_of_a_session_is_said_plainly() {
    let engine = [
        (
            "closed",
            "Store port: Storage(Io(Custom { kind: Other, error: Refused { status: \"Closed\" } }))",
            "could not reach the server",
        ),
        (
            "rejected",
            "Store port: Storage(Io(Custom { kind: Other, error: Refused { status: \"Rejected\" } }))",
            "refused its login",
        ),
    ];
    for (tag, detail, said) in engine {
        let (home, sent, answer) = mount(tag, "dev", Attach::Unbound(detail));
        let refusal = answer.unwrap_err();
        assert_eq!(refusal.code, "Unavailable", "{refusal:?}");
        assert!(refusal.message.contains(said), "{refusal:?}");
        assert!(!format!("{refusal:?}").contains("Refused {"), "{refusal:?}");
        let fix = refusal.detail.get_text("fix");
        assert_eq!(fix, Some("layerfs store get shop --with live"));
        assert!(refusal.detail.get_bool("daemon"), "{refusal:?}");
        assert_eq!(refusal.detail.get("placed"), None, "retired: {refusal:?}");
        assert_eq!(sent.lock().unwrap().len(), 1, "the bind alone was sent");
        let _ = std::fs::remove_dir_all(home);
    }
    let other = "stand-in refusal at bind";
    let (home, _, answer) = mount("other", "dev", Attach::Unbound(other));
    let refusal = answer.unwrap_err();
    assert_eq!(refusal.code, "Failed", "{refusal:?}");
    assert!(refusal.message.contains(other), "{refusal:?}");
    let _ = std::fs::remove_dir_all(home);
}

/// A full daemon the mount was placed on says that it runs in the refusal,
/// in a Sandbox and in the host environment: its caller then keeps its
/// entry.
#[test]
fn a_mount_refused_for_capacity_was_placed() {
    for (tag, sandbox) in [("full", "s1"), ("full-host", "host")] {
        let (home, sent, answer) = mount(tag, sandbox, Attach::Full);
        let refusal = answer.unwrap_err();
        assert_eq!(refusal.code, "Capacity", "{refusal:?}");
        assert!(refusal.detail.get_bool("daemon"), "{refusal:?}");
        assert_eq!(refusal.detail.get("placed"), None, "retired: {refusal:?}");
        assert!(sent.lock().unwrap().is_empty(), "nothing was bound");
        std::fs::remove_dir_all(home).unwrap();
    }
}

#[test]
fn a_failed_attach_with_a_live_mount_keeps_the_exact_cleanup_record() {
    let (home, sent, answer) = mount(
        "still-mounted",
        "s1",
        Attach::Refused(
            ControlCode::Unknown,
            "unmount:still_mounted",
            ATTACH_REFUSED,
        ),
    );
    let (calls, id) = asked(&sent);
    assert_eq!(calls.len(), 1, "{calls:?}");
    let error = answer.unwrap_err();
    let dir = paths::sandbox_dir(&home, "s1");
    let rows = layerfs_sandbox::record::discovery::workspaces(&dir).unwrap();
    assert_eq!(rows.len(), 1, "{error:?}");
    assert_eq!(rows[0].1.id(), Some(id.as_str()));
    assert_eq!(rows[0].1.path(), home.join("checkout").to_str());
    assert!(!rows[0].0.with_extension("unmount").exists());
    assert!(!rows[0].0.with_extension("unmount-lock").exists());
    assert!(!rows[0].0.with_extension("release").exists());
    assert_eq!(
        layerfs_home::disk::read_record(&rows[0].0)
            .unwrap()
            .unwrap()
            .get_text("instance"),
        Some(layerfs_protocol::sdk::hex(&DAEMON_INSTANCE).as_str())
    );
    std::fs::remove_dir_all(home).unwrap();
}
