//! What the one attach request of a mount carries: the Workspace's name, the
//! channel's writeback and `allow_other` (#1207), each kept, never dropped.
//! The host route names every mount, so a named writeback mount must still
//! ask for writeback.
//!
//! Nothing runs: a stand-in daemon answers Hello and refuses everything
//! else, recording what it was sent.
use crate::by_id::ById as _;
use layerfs_history::{BranchId, WorkspaceId};
use layerfs_protocol::daemon::{
    Answer, BindTarget, Call, ControlCode, ControlRefusal, DaemonPhase, DaemonStatus, MountOptions,
    MountPlace, Reply, Request,
};
use layerfs_protocol::duplex;
use layerfs_sandbox::route::daemon::channel::pool::{Controls, Dial};
use layerfs_sandbox::WorkspaceApi;
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const CLIENT_PRIVATE: [u8; 32] = [2; 32];
const DAEMON_PRIVATE: [u8; 32] = [1; 32];
const DAEMON_INSTANCE: [u8; 32] = [3; 32];

type Sent = Arc<Mutex<Vec<Request>>>;

/// One connection, until the far side closes it (bounded by its read wait).
fn serve(stream: TcpStream, seen: &Sent) {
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
        let Ok(call) = Call::decode(bytes) else { break };
        let reply = match call.request {
            Request::Hello(_) => Reply::Hello(DaemonStatus {
                instance: DAEMON_INSTANCE,
                phase: DaemonPhase::ControlReady,
                store_session: layerfs_protocol::daemon::StoreSession::Unknown,
                build: layerfs_protocol::daemon::DaemonBuild {
                    stamp: "unknown".to_owned(),
                    sha256: [0; 32],
                },
            }),
            request => {
                seen.lock().unwrap().push(request);
                Reply::Refused(ControlRefusal {
                    code: ControlCode::Failed,
                    phase: "attach".into(),
                    moved: None,
                    published: None,
                    detail: "stand-in".into(),
                })
            }
        };
        let answer = Answer { id: call.id, reply }.encode().unwrap();
        if channel.send.send(&answer).is_err() {
            break;
        }
    }
}

/// The one request a mount of `name` on a channel with `writeback` sends.
fn sent(writeback: bool, name: Option<&str>) -> Request {
    sent_with(writeback, false, name)
}
/// [`sent`] on a channel that also asks for `allow_other`.
fn sent_with(writeback: bool, allow_other: bool, name: Option<&str>) -> Request {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = listener.local_addr().unwrap();
    let seen: Sent = Arc::default();
    let record = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { return };
            let record = record.clone();
            std::thread::spawn(move || serve(stream, &record));
        }
    });
    let dial = Dial {
        endpoint,
        secret: CLIENT_PRIVATE,
        peer: duplex::public_key(&DAEMON_PRIVATE).unwrap(),
        instance: DAEMON_INSTANCE,
    };
    let controls = Controls::new(dial.open().unwrap(), dial);
    let mut control = controls.lend().unwrap();
    let mut api = WorkspaceApi::from_control(&mut control)
        .with_writeback(writeback)
        .with_allow_other(allow_other);
    let answer = match name {
        Some(name) => api.mount_named(workspace_id(), ("shop", "dev"), Some(name)),
        None => api.mount(workspace_id(), branch_id()),
    };
    assert!(answer.is_err(), "the stand-in refuses every mount");
    let mut requests = seen.lock().unwrap();
    assert_eq!(requests.len(), 1, "{requests:?}");
    requests.remove(0)
}

fn workspace_id() -> WorkspaceId {
    WorkspaceId::from_authority([3; 32]).unwrap()
}

fn branch_id() -> BranchId {
    BranchId::from_authority([4; 16])
}

#[test]
fn a_writeback_mount_asks_for_writeback_with_and_without_a_name() {
    assert_eq!(
        sent(false, None),
        Request::Mount {
            workspace: workspace_id(),
            target: BindTarget::Id(branch_id()),
            place: MountPlace::default(),
            options: MountOptions::default(),
        }
    );
    assert_eq!(
        sent(false, Some("feature-login")),
        Request::Mount {
            workspace: workspace_id(),
            target: BindTarget::Named {
                project: "shop".into(),
                branch: "dev".into(),
            },
            place: MountPlace::default(),
            options: MountOptions {
                writeback: false,
                name: Some("feature-login".into()),
                target: None,
                allow_other: false,
            },
        }
    );
    assert_eq!(
        sent(true, None),
        Request::Mount {
            workspace: workspace_id(),
            target: BindTarget::Id(branch_id()),
            place: MountPlace::default(),
            options: MountOptions {
                writeback: true,
                name: None,
                target: None,
                allow_other: false,
            },
        }
    );
    assert_eq!(
        sent(true, Some("feature-login")),
        Request::Mount {
            workspace: workspace_id(),
            target: BindTarget::Named {
                project: "shop".into(),
                branch: "dev".into(),
            },
            place: MountPlace::default(),
            options: MountOptions {
                writeback: true,
                name: Some("feature-login".into()),
                target: None,
                allow_other: false,
            },
        }
    );
}

#[test]
fn an_allow_other_mount_asks_for_it_with_and_without_a_name() {
    assert_eq!(
        sent_with(false, true, None),
        Request::Mount {
            workspace: workspace_id(),
            target: BindTarget::Id(branch_id()),
            place: MountPlace::default(),
            options: MountOptions {
                writeback: false,
                name: None,
                target: None,
                allow_other: true,
            },
        }
    );
    assert_eq!(
        sent_with(false, true, Some("feature-login")),
        Request::Mount {
            workspace: workspace_id(),
            target: BindTarget::Named {
                project: "shop".into(),
                branch: "dev".into(),
            },
            place: MountPlace::default(),
            options: MountOptions {
                writeback: false,
                name: Some("feature-login".into()),
                target: None,
                allow_other: true,
            },
        }
    );
}
