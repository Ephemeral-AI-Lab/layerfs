//! A mount whose attach the daemon refused (#1342). The Workspace the call
//! just bound was never mounted and holds no work. When the daemon's
//! refusal is definite, the call sends one revoke and detach for it and
//! answers `Failed` in the daemon's words: nothing stays bound that no
//! Workspace handle names. When that unmount is refused too, or the attach's
//! outcome is not known (`Unknown`, custody the daemon kept), nothing more
//! is sent, and the refusal says the Workspace stays bound and names it.
//!
//! Nothing runs: a stand-in daemon answers Hello, binds, and answers the
//! Attach and the Unmount as each case says, recording what it was sent.
use layerfs_content::ObjectId;
use layerfs_history::{
    BranchId, BranchRecord, BranchSnapshot, HistoryName, LayerId, LayerStackId, WorkspaceId,
};
use layerfs_home::disk::{paths, write_record};
use layerfs_home::secret::keys;
use layerfs_protocol::daemon::{
    Answer, Call as ControlCall, ControlCode, ControlRefusal, DaemonBuild, DaemonPhase,
    DaemonStatus, Reply, Request, TeardownCustody, TeardownStage, WorkspaceToken,
};
use layerfs_protocol::duplex;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_sandbox::lifecycle::registry::{SandboxState, ENVIRONMENTS, SANDBOXES};
use layerfs_sandbox::record::{discovery, DaemonRecord, Local, WorkspaceRecord};
use layerfs_sandbox::route::daemon::channel::pool::{Controls, Dial};
use layerfs_sandbox::route::machine::{Call, Deploy, Host, Message};
use layerfs_sandbox::route::place::PLACED;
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
const RELEASE_REFUSED: &str = "stand-in refusal at unmount:admission";

/// How the stand-in answers the Attach: a refusal with `detail`, custody
/// it kept, or dropping the connection before answering.
#[derive(Clone, Copy)]
enum Attach {
    Refused(ControlCode, &'static str, &'static str),
    Retained,
    Drop,
    /// Never asked: the bind before it was refused with this detail.
    Unbound(&'static str),
    /// Never asked: the daemon already holds as many Workspaces as it may.
    Full,
}

/// How the stand-in answers the follow-up revoke and detach.
#[derive(Clone, Copy)]
enum Release {
    Ok,
    /// `Missing` at admission: the daemon holds no such Workspace.
    Absent,
    Refused,
    Drop,
}

/// The requests the stand-in was sent, in order, Hello and Status left out:
/// `MountNamed <id>`, `AttachWith`, `Release <id>`.
type Sent = Arc<Mutex<Vec<String>>>;

fn id(workspace: &WorkspaceId) -> String {
    layerfs_protocol::sdk::hex(&workspace.to_bytes())
}

/// The Workspace the stand-in binds: Branch `branch` over one root.
fn bound(branch: &str) -> BranchSnapshot {
    let root = ObjectId::for_bytes(b"a refused attach's root");
    BranchSnapshot {
        branch: BranchRecord {
            forked_from: None,
            id: BranchId::from_authority([1; 16]),
            stack: LayerStackId::from_authority([2; 16]),
            name: HistoryName::new(branch).unwrap(),
            base_layer: LayerId::from_bytes([0x32; 33]).unwrap(),
            head_commit: None,
        },
        head_root: Some(root),
        base_root: root,
        effective_root: root,
        scope: ObjectId::for_bytes(b"scope"),
        profile: layerfs_content::filesystem::profile_id(),
    }
}

/// One connection, until the far side closes it (bounded by its read wait).
fn serve(stream: TcpStream, attach: Attach, release: Release, seen: &Sent) {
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
                overlay_sqlite: Some("3.51.0".into()),
                store_sqlite: Some("3.51.0".into()),
                store_session: layerfs_protocol::daemon::StoreSession::Unknown,
                build: DaemonBuild::parse(&format!("unknown {EMPTY_SHA256}")).unwrap(),
            }),
            Request::MountNamedPlaced {
                workspace, branch, ..
            } => {
                seen.lock()
                    .unwrap()
                    .push(format!("MountNamed {}", id(&workspace)));
                match attach {
                    Attach::Unbound(detail) => refused(ControlCode::Failed, "bind", detail),
                    _ => Reply::Bound {
                        token: WorkspaceToken {
                            workspace,
                            namespace: 7,
                        },
                        binding: bound(&branch),
                    },
                }
            }
            Request::AttachWith { token, .. } => {
                seen.lock().unwrap().push("AttachWith".to_owned());
                match attach {
                    Attach::Refused(code, phase, detail) => refused(code, phase, detail),
                    Attach::Retained => Reply::Retained(Box::new(TeardownCustody {
                        token,
                        stage: TeardownStage::Detach,
                        detached: false,
                        work: None,
                        detail: "stand-in custody".to_owned(),
                        forced: None,
                        force_admitted: false,
                    })),
                    Attach::Drop | Attach::Unbound(_) | Attach::Full => break,
                }
            }
            Request::ReleaseUnattached(token) => {
                seen.lock()
                    .unwrap()
                    .push(format!("Release {}", id(&token.workspace)));
                match release {
                    Release::Ok => Reply::Unmounted(token),
                    Release::Absent => {
                        refused(ControlCode::Missing, "admission", "Workspace absent")
                    }
                    Release::Refused => {
                        refused(ControlCode::Failed, "unmount:admission", RELEASE_REFUSED)
                    }
                    Release::Drop => break,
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
    write_record(
        &daemon.join("record.json"),
        &local.clone().of_store("shop", 4).to_record(),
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
    release: Release,
) -> (PathBuf, Sent, Result<SdkValue, SdkRefusal>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = listener.local_addr().unwrap();
    let sent: Sent = Arc::default();
    let seen = sent.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { return };
            let seen = seen.clone();
            std::thread::spawn(move || serve(stream, attach, release, &seen));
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
            mounts: Default::default(),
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

/// The daemon definitely refused the attach: the call releases the Workspace
/// it just bound with one discarding unmount and answers `Failed` in the
/// daemon's words and phase, whatever the daemon's own control code, without
/// the Workspace staying bound or the refusal saying so. An unmount the
/// daemon refuses `Missing` at admission found nothing bound and answers the
/// same, with no `fix`.
#[test]
fn a_refused_attach_releases_the_workspace_the_mount_just_bound() {
    for (tag, sandbox, code, phase, said, release) in [
        (
            "release",
            "s1",
            ControlCode::Failed,
            "attach:mount",
            USERNAME,
            Release::Ok,
        ),
        (
            "release-host",
            "host",
            ControlCode::Failed,
            "attach:mount",
            USERNAME,
            Release::Ok,
        ),
        (
            "release-busy",
            "s1",
            ControlCode::Busy,
            "attach:directory",
            POINT,
            Release::Ok,
        ),
        (
            "release-absent",
            "s1",
            ControlCode::Failed,
            "attach:mount",
            USERNAME,
            Release::Absent,
        ),
    ] {
        let (home, sent, answer) = mount(tag, sandbox, Attach::Refused(code, phase, said), release);
        let refused = answer.expect_err("the mount is refused");
        let (sent, id) = asked(&sent);
        assert_eq!(
            sent,
            [
                format!("MountNamed {id}"),
                "AttachWith".to_owned(),
                format!("Release {id}")
            ],
            "{tag}"
        );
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
        assert!(refused.detail.get_bool(PLACED), "{tag}: {refused:?}");
        assert_eq!(refused.detail.get_text("fix"), None, "{tag}: {refused:?}");
        assert!(discovery::workspaces(&paths::sandbox_dir(&home, sandbox))
            .unwrap()
            .is_empty());
        std::fs::remove_dir_all(home).unwrap();
    }
}

/// The daemon refused the release too, or dropped the connection before
/// answering it: one unmount, none repeated. The refusal says the Workspace
/// stays bound and names it, with the `fix` that ends it in a Sandbox; the
/// host environment is never removed, so its refusal has no such `fix`. A
/// dropped release preserves `attempted: true` in `detail` and `next`.
#[test]
fn a_refused_release_names_the_workspace_that_stays_bound() {
    for (tag, sandbox, release) in [
        ("kept", "s1", Release::Refused),
        ("kept-host", "host", Release::Refused),
        ("kept-drop", "s1", Release::Drop),
    ] {
        let (home, sent, answer) = mount(
            tag,
            sandbox,
            Attach::Refused(ControlCode::Failed, "attach:mount", ATTACH_REFUSED),
            release,
        );
        let refused = answer.expect_err("the mount is refused");
        let (sent, id) = asked(&sent);
        assert_eq!(
            sent,
            [
                format!("MountNamed {id}"),
                "AttachWith".to_owned(),
                format!("Release {id}")
            ],
            "{tag}"
        );
        assert_eq!(refused.code, "Failed", "{tag}: {refused:?}");
        assert!(
            refused.message.contains("stays bound"),
            "{tag}: {refused:?}"
        );
        let next = refused.detail.get("next").expect("next");
        assert_eq!(next.get_text("workspace"), Some(id.as_str()), "{tag}");
        match release {
            Release::Refused => {
                assert!(
                    refused.message.contains(RELEASE_REFUSED),
                    "{tag}: {refused:?}"
                );
                assert_eq!(refused.detail.get("attempted"), None, "{tag}: {refused:?}");
            }
            Release::Drop => {
                assert!(
                    refused.message.contains("outcome is unknown"),
                    "{tag}: {refused:?}"
                );
                assert_eq!(
                    (refused.detail.get("attempted"), next.get("attempted")),
                    (Some(&SdkValue::Bool(true)), Some(&SdkValue::Bool(true))),
                    "{tag}: {refused:?}"
                );
            }
            Release::Ok | Release::Absent => unreachable!(),
        }
        let fix = refused.detail.get_text("fix");
        if sandbox == "host" {
            assert!(
                fix.is_none() && !refused.message.contains("sandbox remove host"),
                "{refused:?}"
            );
        } else {
            assert_eq!(fix, Some("layerfs sandbox remove s1 --force"));
        }
        std::fs::remove_dir_all(home).unwrap();
    }
}

/// An attach whose outcome the daemon does not settle (`Unknown`), whose
/// custody it kept (`Retained`), or whose reply was lost (`Drop`): no unmount
/// is sent for a Workspace that may own a kernel mount, and the refusal says
/// it stays bound and names it.
#[test]
fn an_unknown_or_retained_attach_sends_no_unmount() {
    for (tag, attach) in [
        (
            "unknown",
            Attach::Refused(ControlCode::Unknown, "attach:mount", ATTACH_REFUSED),
        ),
        ("retained", Attach::Retained),
        ("drop", Attach::Drop),
    ] {
        let (home, sent, answer) = mount(tag, "s1", attach, Release::Ok);
        let refused = answer.expect_err("the mount is refused");
        let (sent, id) = asked(&sent);
        assert_eq!(
            sent,
            [format!("MountNamed {id}"), "AttachWith".to_owned()],
            "{tag}"
        );
        assert!(
            refused.message.contains("stays bound"),
            "{tag}: {refused:?}"
        );
        let next = refused.detail.get("next").expect("next");
        assert_eq!(next.get_text("workspace"), Some(id.as_str()), "{tag}");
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
        let (home, sent, answer) = mount(tag, "dev", Attach::Unbound(detail), Release::Ok);
        let refusal = answer.unwrap_err();
        assert_eq!(refusal.code, "Unavailable", "{refusal:?}");
        assert!(refusal.message.contains(said), "{refusal:?}");
        assert!(!format!("{refusal:?}").contains("Refused {"), "{refusal:?}");
        let fix = refusal.detail.get_text("fix");
        assert_eq!(fix, Some("layerfs store get shop --with live"));
        assert!(refusal.detail.get_bool(PLACED), "{refusal:?}");
        assert_eq!(sent.lock().unwrap().len(), 1, "the bind alone was sent");
        let _ = std::fs::remove_dir_all(home);
    }
    let other = "stand-in refusal at bind";
    let (home, _, answer) = mount("other", "dev", Attach::Unbound(other), Release::Ok);
    let refusal = answer.unwrap_err();
    assert_eq!(refusal.code, "Failed", "{refusal:?}");
    assert!(refusal.message.contains(other), "{refusal:?}");
    let _ = std::fs::remove_dir_all(home);
}

/// Ephemeral-AI-Lab/layerfs#1277: a full daemon the mount was placed on says
/// so in the refusal, in a Sandbox and in the host environment: its caller
/// then records that it dials what this mount carried.
#[test]
fn a_mount_refused_for_capacity_was_placed() {
    for (tag, sandbox) in [("full", "s1"), ("full-host", "host")] {
        let (home, sent, answer) = mount(tag, sandbox, Attach::Full, Release::Ok);
        let refusal = answer.unwrap_err();
        assert_eq!(refusal.code, "Capacity", "{refusal:?}");
        assert!(refusal.detail.get_bool("daemon"), "{refusal:?}");
        assert!(refusal.detail.get_bool(PLACED), "{refusal:?}");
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
        Release::Ok,
    );
    let (calls, id) = asked(&sent);
    assert_eq!(calls.len(), 2, "{calls:?}");
    let error = answer.unwrap_err();
    let dir = paths::sandbox_dir(&home, "s1");
    let rows = layerfs_sandbox::record::discovery::workspaces(&dir).unwrap();
    assert_eq!(rows.len(), 1, "{error:?}");
    assert_eq!(rows[0].1.id(), Some(id.as_str()));
    assert_eq!(rows[0].1.path(), home.join("checkout").to_str());
    let witness = layerfs_sandbox::record::unmount_guard::find_in(&dir, rows[0].1.path().unwrap())
        .unwrap()
        .unwrap();
    assert!(layerfs_sandbox::record::unmount_guard::admits(
        &witness, true
    ));
    assert!(!layerfs_sandbox::record::unmount_guard::admits(
        &witness, false
    ));
    std::fs::remove_dir_all(home).unwrap();
}
