//! Which attach request a mount sends: `Attach` or `AttachNamed` without
//! writeback, `AttachWith` with it, the Workspace's name kept either way.
//! The host route names every mount, so a writeback mount that dropped to
//! `AttachNamed` would silently lose its writeback. `allow_other` (#1207)
//! is `AttachWith` too, never dropped.
//!
//! Nothing runs: a stand-in daemon answers Hello and refuses everything
//! else, recording what it was sent.
use layerfs_history::WorkspaceId;
use layerfs_protocol::daemon::{
    Answer, Call, ControlCode, ControlRefusal, DaemonPhase, DaemonStatus, Reply, Request,
    WorkspaceToken,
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
                overlay_sqlite: Some("3.51.0".into()),
                store_sqlite: Some("3.51.0".into()),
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
    sent_profile(writeback, false, false, name)
}
/// [`sent`] on a channel that also asks for `allow_other`.
fn sent_with(writeback: bool, allow_other: bool, name: Option<&str>) -> Request {
    sent_profile(writeback, allow_other, false, name)
}
/// [`sent`] with the complete kernel mount profile.
fn sent_profile(writeback: bool, allow_other: bool, io_uring: bool, name: Option<&str>) -> Request {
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
        .with_io_uring(io_uring)
        .with_allow_other(allow_other);
    let answer = match name {
        Some(name) => api.attach_named(token(), name),
        None => api.attach(token()),
    };
    assert!(answer.is_err(), "the stand-in refuses every attach");
    let mut requests = seen.lock().unwrap();
    assert_eq!(requests.len(), 1, "{requests:?}");
    requests.remove(0)
}

fn token() -> WorkspaceToken {
    WorkspaceToken {
        workspace: WorkspaceId::from_authority([3; 32]).unwrap(),
        namespace: 7,
    }
}

#[test]
fn a_writeback_mount_asks_for_writeback_with_and_without_a_name() {
    assert_eq!(sent(false, None), Request::Attach(token()));
    assert_eq!(
        sent(false, Some("feature-login")),
        Request::AttachNamed {
            token: token(),
            name: "feature-login".into(),
        }
    );
    assert_eq!(
        sent(true, None),
        Request::AttachWith {
            io_uring: false,
            token: token(),
            writeback: true,
            name: None,
            target: None,
            allow_other: false,
        }
    );
    assert_eq!(
        sent(true, Some("feature-login")),
        Request::AttachWith {
            io_uring: false,
            token: token(),
            writeback: true,
            name: Some("feature-login".into()),
            target: None,
            allow_other: false,
        }
    );
}

#[test]
fn an_io_uring_mount_asks_for_it_with_and_without_a_name() {
    for name in [None, Some("feature-login")] {
        assert_eq!(
            sent_profile(false, false, true, name),
            Request::AttachWith {
                io_uring: true,
                token: token(),
                writeback: false,
                name: name.map(str::to_owned),
                target: None,
                allow_other: false,
            }
        );
    }
}

#[test]
fn an_allow_other_mount_asks_for_it_with_and_without_a_name() {
    assert_eq!(
        sent_with(false, true, None),
        Request::AttachWith {
            io_uring: false,
            token: token(),
            writeback: false,
            name: None,
            target: None,
            allow_other: true,
        }
    );
    assert_eq!(
        sent_with(false, true, Some("feature-login")),
        Request::AttachWith {
            io_uring: false,
            token: token(),
            writeback: false,
            name: Some("feature-login".into()),
            target: None,
            allow_other: true,
        }
    );
}
