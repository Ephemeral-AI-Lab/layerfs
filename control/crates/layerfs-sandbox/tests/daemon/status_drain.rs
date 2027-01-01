//! `workspace.status`'s daemon reads (`WorkspaceApi::observe`): a Drain and
//! then a Status exactly when the Workspace's Ready receipt has the kernel's
//! writeback cache (`selected` bit 16), a Status alone otherwise, and a
//! Drain the daemon refused still answers the Status with the refusal kept.
//!
//! Nothing runs: a stand-in daemon answers Hello, Drain and Status and
//! records the requests it was sent.
use layerfs_content::ObjectId;
use layerfs_history::{BranchId, BranchRecord, BranchSnapshot, CommitId, HistoryName, LayerId};
use layerfs_history::{LayerStackId, WorkspaceId};
use layerfs_protocol::daemon::{
    Activity, Answer, Call, ControlCode, ControlRefusal, DaemonPhase, DaemonStatus, MountReceipt,
    ReadyMount, Reply, Request, WorkspaceStatus, WorkspaceToken, WRITEBACK_CACHE,
};
use layerfs_protocol::duplex;
use layerfs_sandbox::internal::workspace;
use layerfs_sandbox::route::daemon::channel::pool::{Controls, Dial};
use layerfs_sandbox::{BoundWorkspace, MountedWorkspace};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const CLIENT_PRIVATE: [u8; 32] = [2; 32];
const DAEMON_PRIVATE: [u8; 32] = [1; 32];
const DAEMON_INSTANCE: [u8; 32] = [3; 32];

/// What the stand-in answers a Drain with.
#[derive(Clone, Copy)]
enum Drain {
    Drained,
    Busy,
}

/// The requests the stand-in was sent, by name, Hello left out.
type Sent = Arc<Mutex<Vec<&'static str>>>;

fn token() -> WorkspaceToken {
    WorkspaceToken {
        workspace: WorkspaceId::from_authority([3; 32]).unwrap(),
        namespace: 7,
    }
}

fn binding() -> BranchSnapshot {
    let root = ObjectId::for_bytes(b"status drain root");
    BranchSnapshot {
        branch: BranchRecord {
            forked_from: None,
            id: BranchId::from_authority([1; 16]),
            stack: LayerStackId::from_authority([2; 16]),
            name: HistoryName::new("agent").unwrap(),
            base_layer: LayerId::from_bytes([0x32; 33]).unwrap(),
            head_commit: Some(CommitId::from_bytes([0x12; 33]).unwrap()),
        },
        head_root: Some(root),
        base_root: root,
        effective_root: root,
        scope: ObjectId::for_bytes(b"scope"),
        profile: layerfs_content::filesystem::profile_id(),
    }
}

fn status() -> WorkspaceStatus {
    WorkspaceStatus {
        token: token(),
        binding: binding(),
        activity: Activity::Idle,
        published: None,
        local: None, // the engine refused the observation
        broken: None,
        kernel: None,
    }
}

/// The status of Workspace `token`, mounted at `directory`.
pub(crate) fn held(token: WorkspaceToken, directory: String) -> WorkspaceStatus {
    let ready = mounted(0).ready;
    WorkspaceStatus {
        token,
        kernel: Some(layerfs_protocol::daemon::MountStatus {
            mounted: true,
            ready: Some(ReadyMount {
                token,
                directory,
                ..ready
            }),
            detached: false,
        }),
        ..status()
    }
}

/// The status of `mount`, idle.
fn ready(mount: &MountedWorkspace) -> WorkspaceStatus {
    WorkspaceStatus {
        kernel: Some(layerfs_protocol::daemon::MountStatus {
            mounted: true,
            ready: Some(mount.ready.clone()),
            detached: false,
        }),
        ..status()
    }
}

/// A mounted Workspace whose receipt selected `selected`.
fn mounted(selected: u64) -> MountedWorkspace {
    MountedWorkspace {
        bound: BoundWorkspace {
            token: token(),
            binding: binding(),
        },
        ready: ReadyMount {
            token: token(),
            directory: "/workspaces/1".to_owned(),
            receipt: MountReceipt {
                route: layerfs_protocol::provision::daemon_setup::KernelRoute::Fuse,
                mount: 1,
                root: 1,
                mount_id: 1,
                device_major: 0,
                device_minor: 1,
                abi_major: 7,
                abi_minor: 31,
                offered: u64::MAX,
                selected,
                max_write: 1 << 20,
                max_readahead: 1 << 20,
                max_background: 1,
                congestion_threshold: 1,
                page_size: 4096,
                loops: 1,
                abort_bound: true,
            },
        },
    }
}

/// A stand-in of a daemon that holds `mount`.
fn daemon(drain: Drain, mount: &MountedWorkspace) -> (SocketAddr, Sent) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = listener.local_addr().unwrap();
    let sent: Sent = Arc::default();
    let seen = sent.clone();
    let status = ready(mount);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { return };
            let (seen, status) = (seen.clone(), status.clone());
            std::thread::spawn(move || serve(stream, drain, &status, &seen));
        }
    });
    (endpoint, sent)
}

/// One connection, until the far side closes it (bounded by its read wait).
fn serve(stream: TcpStream, drain: Drain, status: &WorkspaceStatus, seen: &Sent) {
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
            Request::Drain(token) => {
                seen.lock().unwrap().push("Drain");
                match drain {
                    Drain::Drained => Reply::Drained(token),
                    Drain::Busy => Reply::Refused(ControlRefusal {
                        code: ControlCode::Busy,
                        phase: "drain".into(),
                        moved: None,
                        published: None,
                        detail: "/db.sqlite was renamed while open".into(),
                    }),
                }
            }
            Request::Status(_) => {
                seen.lock().unwrap().push("Status");
                Reply::Status(Box::new(status.clone()))
            }
            _ => {
                seen.lock().unwrap().push("other");
                continue;
            }
        };
        let answer = Answer { id: call.id, reply }.encode().unwrap();
        if channel.send.send(&answer).is_err() {
            break;
        }
    }
}

fn controls(endpoint: SocketAddr) -> Controls {
    let dial = Dial {
        endpoint,
        secret: CLIENT_PRIVATE,
        peer: duplex::public_key(&DAEMON_PRIVATE).unwrap(),
        instance: DAEMON_INSTANCE,
    };
    Controls::new(dial.open().unwrap(), dial)
}

#[test]
fn a_writeback_workspace_is_drained_before_its_status() {
    let mount = mounted(WRITEBACK_CACHE | 1);
    let (endpoint, sent) = daemon(Drain::Drained, &mount);
    let controls = controls(endpoint);
    let mut control = controls.lend().unwrap();
    let observed = workspace(&mut control).observe(token()).unwrap();
    assert_eq!(observed.status, ready(&mount));
    assert_eq!(observed.drain, None);
    assert_eq!(*sent.lock().unwrap(), ["Status", "Drain", "Status"]);
}

#[test]
fn a_workspace_without_the_bit_is_not_drained() {
    let mount = mounted(!WRITEBACK_CACHE);
    let (endpoint, sent) = daemon(Drain::Drained, &mount);
    let controls = controls(endpoint);
    let mut control = controls.lend().unwrap();
    let observed = workspace(&mut control).observe(token()).unwrap();
    assert_eq!(observed.status, ready(&mount));
    assert_eq!(observed.drain, None);
    assert_eq!(*sent.lock().unwrap(), ["Status"]);
}

/// An NFS client holds writes too: its receipt has no FUSE ABI and no bit.
#[test]
fn a_workspace_served_over_nfs_is_drained_before_its_status() {
    let mut mount = mounted(0);
    mount.ready.receipt.route = layerfs_protocol::provision::daemon_setup::KernelRoute::Nfs;
    let (endpoint, sent) = daemon(Drain::Drained, &mount);
    let controls = controls(endpoint);
    let mut control = controls.lend().unwrap();
    let observed = workspace(&mut control).observe(token()).unwrap();
    assert_eq!(observed.status, ready(&mount));
    assert_eq!(*sent.lock().unwrap(), ["Status", "Drain", "Status"]);
}

#[test]
fn a_refused_drain_still_answers_the_status_with_its_refusal() {
    let mount = mounted(WRITEBACK_CACHE);
    let (endpoint, sent) = daemon(Drain::Busy, &mount);
    let controls = controls(endpoint);
    let mut control = controls.lend().unwrap();
    let observed = workspace(&mut control).observe(token()).unwrap();
    assert_eq!(observed.status, ready(&mount));
    let drain = observed.drain.expect("the drain's refusal");
    assert_eq!(drain.code, "Busy");
    assert_eq!(drain.message, "/db.sqlite was renamed while open");
    assert_eq!(drain.detail.get_text("phase"), Some("drain"));
    assert_eq!(*sent.lock().unwrap(), ["Status", "Drain", "Status"]);
}
