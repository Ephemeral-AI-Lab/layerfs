#![cfg(target_os = "macos")]
use super::{Fixture, CLIENT_PRIVATE, DAEMON_INSTANCE, DAEMON_PRIVATE};
use layerfs_protocol::daemon::{
    Answer, Call, ControlCode, ControlRefusal, DaemonBuild, DaemonPhase, DaemonStatus, Reply,
    Request, StoreSession,
};
use layerfs_protocol::duplex;
use layerfs_protocol::sdk::SdkRefusal;
use layerfs_sandbox::record::discovery;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::time::Duration;

/// What the stand-in daemon answers Hello with.
#[derive(Clone)]
pub(super) enum Says {
    /// A daemon of this build answers its status.
    Build(DaemonBuild),
    /// A daemon of the build before one-root answers its status, which
    /// names no build.
    Earlier,
    /// Bytes no build reads.
    Garbage,
    /// Another incarnation than recorded answers Hello with its status.
    Instance([u8; 32]),
    /// The daemon refuses the recorded incarnation, as a daemon does
    /// (`Invalid`, "stale daemon incarnation").
    Stale,
}

/// One connection of the stand-in: Hello answered as `says`, anything
/// else refused.
pub(super) fn serve(stream: TcpStream, says: &Says) {
    serve_counted(stream, says, None, false);
}

fn status_reply(token: layerfs_protocol::daemon::WorkspaceToken) -> Reply {
    use layerfs_content::ObjectId;
    use layerfs_history::{
        BranchId, BranchRecord, BranchSnapshot, CommitId, HistoryName, LayerId, LayerStackId,
    };
    use layerfs_protocol::daemon::{Activity, WorkspaceStatus};
    let root = ObjectId::for_bytes(b"host daemon stand-in root");
    Reply::Status(Box::new(WorkspaceStatus {
        token,
        binding: BranchSnapshot {
            branch: BranchRecord {
                forked_from: None,
                id: BranchId::from_authority([1; 16]),
                stack: LayerStackId::from_authority([2; 16]),
                name: HistoryName::new("main").unwrap(),
                base_layer: LayerId::from_bytes([0x32; 33]).unwrap(),
                head_commit: Some(CommitId::from_bytes([0x12; 33]).unwrap()),
            },
            head_root: Some(root),
            base_root: root,
            effective_root: root,
            scope: ObjectId::for_bytes(b"scope"),
            profile: layerfs_content::filesystem::profile_id(),
        },
        activity: Activity::Idle,
        epoch: 1,
        epoch_saturated: false,
        published: None,
        local: None,
        local_failure: Some(ControlRefusal {
            code: ControlCode::Failed,
            phase: "observe".into(),
            moved: None,
            published: None,
            detail: "engine row".into(),
        }),
        kernel: None,
    }))
}

pub(super) fn serve_counted(
    stream: TcpStream,
    says: &Says,
    hellos: Option<&std::sync::atomic::AtomicUsize>,
    answer_status: bool,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let Ok(mut channel) = duplex::accept(
        stream,
        &DAEMON_PRIVATE,
        duplex::public_key(&CLIENT_PRIVATE).unwrap(),
    ) else {
        return;
    };
    while let Ok(bytes) = channel.receive.receive() {
        let Ok(call) = Call::decode(bytes) else { break };
        if let Some(hellos) = hellos {
            if matches!(&call.request, Request::Hello(_)) {
                hellos.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let status = |instance, build: &DaemonBuild| DaemonStatus {
            instance,
            phase: DaemonPhase::ControlReady,
            overlay_sqlite: Some("3.51.0".into()),
            store_sqlite: Some("3.51.0".into()),
            store_session: StoreSession::Open,
            build: build.clone(),
        };
        let reply = match (&call.request, says) {
            (_, Says::Garbage) => {
                if channel.send.send(&[0xff; 5]).is_err() {
                    break;
                }
                continue;
            }
            (Request::Hello(_), Says::Build(build)) => Reply::Hello(status(DAEMON_INSTANCE, build)),
            (Request::Hello(_), Says::Earlier) => {
                // this build's answer less its trailing build blob
                let built = build('e', None);
                let reply = Reply::Hello(status(DAEMON_INSTANCE, &built));
                let mut bytes = Answer { id: call.id, reply }.encode().unwrap();
                bytes.truncate(bytes.len() - 2 - built.to_text().len());
                if channel.send.send(&bytes).is_err() {
                    break;
                }
                continue;
            }
            (Request::Hello(_), Says::Instance(other)) => {
                Reply::Hello(status(*other, &build('7', None)))
            }
            (Request::Hello(_), Says::Stale) => Reply::Refused(ControlRefusal {
                code: ControlCode::Invalid,
                phase: "hello".into(),
                moved: None,
                published: None,
                detail: "stale daemon incarnation".into(),
            }),
            (Request::Sdk(sdk), Says::Build(_))
                if sdk.method == layerfs_sandbox::route::daemon::channel::operator::HELD =>
            {
                Reply::Sdk(layerfs_protocol::sdk::SdkValue::map([(
                    "total",
                    layerfs_protocol::sdk::SdkValue::Int(0),
                )]))
            }
            (Request::Status(token), _) if answer_status => status_reply(*token),
            (Request::EndSession, _) if answer_status => Reply::SessionEnded,
            _ => break,
        };
        let answer = Answer { id: call.id, reply }.encode().unwrap();
        if channel.send.send(&answer).is_err() {
            break;
        }
    }
}

/// A stand-in daemon on a loopback port answering as `says`.
pub(super) fn stand_in(says: Says) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { return };
            let says = says.clone();
            std::thread::spawn(move || serve(stream, &says));
        }
    });
    endpoint
}

/// A build stamped `commit` (a hex digit; clean): the sha256 of file
/// `file` when given, else one no file has.
pub(super) fn build(commit: char, file: Option<&Path>) -> DaemonBuild {
    use sha2::Digest;
    DaemonBuild {
        stamp: format!("{}:clean", commit.to_string().repeat(40)),
        sha256: match file {
            Some(file) => sha2::Sha256::digest(std::fs::read(file).unwrap()).into(),
            None => [commit as u8; 32],
        },
    }
}

pub(super) fn place(fixture: &Fixture, force: bool) -> Result<bool, SdkRefusal> {
    layerfs_sandbox::route::place::place(&fixture.host, 4, force).map(|(_, started)| started)
}

/// Whether the daemon and its Workspaces were closed: no Workspace record,
/// no overlay, no daemon record left.
pub(super) fn closed(fixture: &Fixture) -> bool {
    super::left(&fixture.folder).is_empty()
        && !fixture.run.join("overlay").join("1.sqlite").exists()
        && discovery::daemon_record(&fixture.folder, "docs")
            .unwrap()
            .is_none()
}
