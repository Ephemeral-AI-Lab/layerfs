//! Normal and observed facades use one authenticated lifecycle with exact tokens.
use layerfs_content::ObjectId;
use layerfs_history::{error::MovedState, CommitId, CommitOutcome, LayerId, WorkspaceId};
use layerfs_protocol::{
    daemon::{
        Answer, Call, CleanupObservation, CommitControl, Reply, Request, UnmountControl,
        WorkspaceToken,
    },
    duplex,
    sdk::SdkValue,
};
use layerfs_sandbox::internal::{Control, ControlPhase};
use layerfs_sandbox::route::daemon::workspace::CommitReply;
use std::{
    net::{TcpListener, TcpStream},
    thread,
    time::Duration,
};

fn pair(
    run: impl FnOnce(duplex::Connection) + Send + 'static,
) -> (Control, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client =
        TcpStream::connect_timeout(&listener.local_addr().unwrap(), Duration::from_secs(2))
            .unwrap();
    let (server, _) = listener.accept().unwrap();
    for socket in [&client, &server] {
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        socket
            .set_write_timeout(Some(Duration::from_secs(2)))
            .unwrap();
    }
    let worker = thread::spawn(move || {
        run(duplex::accept(server, &[52; 32], duplex::public_key(&[51; 32]).unwrap()).unwrap())
    });
    let connection =
        duplex::initiate(client, &[51; 32], duplex::public_key(&[52; 32]).unwrap()).unwrap();
    (Control::new(connection), worker)
}
fn token() -> WorkspaceToken {
    WorkspaceToken {
        workspace: WorkspaceId::from_authority([3; 32]).unwrap(),
        namespace: 7,
    }
}
#[test]
fn observed_reply_keeps_original_exact_token_validation() {
    let (mut control, worker) = pair(|mut channel| {
        let call = Call::decode(channel.receive.receive().unwrap()).unwrap();
        let mut wrong = token();
        wrong.namespace += 1;
        let answer = Answer {
            id: call.id,
            reply: Reply::Cleanup {
                token: wrong,
                state: CleanupObservation::Gone,
            },
        };
        channel.send.send(&answer.encode().unwrap()).unwrap();
    });
    let failed = control
        .call(Request::Observed {
            scope: [7; 32],
            request: Box::new(Request::Cleanup(token())),
            traced: false,
        })
        .unwrap_err();
    assert!(failed.attempted);
    assert_eq!(failed.phase, ControlPhase::Validate);
    assert!(failed.received.is_some());
    worker.join().unwrap();
}
#[test]
fn unmount_force_selects_one_original_request_without_unknown_relinquishment() {
    use layerfs_protocol::daemon::{ControlCode, ControlRefusal};
    let (mut control, worker) = pair(|mut channel| {
        for force in [false, true] {
            let call = Call::decode(channel.receive.receive().unwrap()).unwrap();
            let reply = if force {
                assert_eq!(
                    call.request,
                    Request::ForceUnmount {
                        token: token(),
                        relinquish_unknown: false
                    }
                );
                Reply::Refused(ControlRefusal {
                    code: ControlCode::Busy,
                    phase: "force:admission".into(),
                    moved: None,
                    published: None,
                    detail: "original owner retained".into(),
                })
            } else {
                // The plain facade unmount discards uncommitted changes.
                assert_eq!(
                    call.request,
                    Request::Unmount(UnmountControl {
                        token: token(),
                        discard: true,
                    })
                );
                Reply::Unmounted(token())
            };
            channel
                .send
                .send(&Answer { id: call.id, reply }.encode().unwrap())
                .unwrap();
        }
    });
    assert_eq!(
        layerfs_sandbox::internal::workspace(&mut control)
            .unmount(token(), false)
            .unwrap(),
        None
    );
    let failure = layerfs_sandbox::internal::workspace(&mut control)
        .unmount(token(), true)
        .unwrap_err();
    assert!(
        matches!(failure.cause, layerfs_sandbox::OperationCause::Remote(ref cause) if cause.code == ControlCode::Busy && cause.phase == "force:admission")
    );
    worker.join().unwrap();
}

fn commit_control() -> CommitControl {
    CommitControl {
        token: token(),
        force: false,
        message: None,
        caller: None,
        expected: None,
    }
}
fn unchanged() -> CommitOutcome {
    CommitOutcome::UpToDate {
        head: None,
        root: ObjectId::for_bytes(b"traced commit root"),
    }
}
fn telemetry() -> SdkValue {
    SdkValue::map([(
        "save",
        SdkValue::map([("commit_wall_ns", SdkValue::Int(123))]),
    )])
}
fn observed(reply: Reply) -> Reply {
    Reply::Observed {
        reply: Box::new(reply),
        telemetry: telemetry(),
    }
}

/// A traced Commit is answered `Reply::Observed`: the Commit's own reply
/// beside its telemetry. A refusal the daemon wraps that way is its known
/// refusal; a plain reply (the telemetry fitted no frame) is the Commit's own.
#[test]
fn a_traced_commit_is_answered_beside_its_telemetry() {
    use layerfs_protocol::daemon::{ControlCode, ControlRefusal};
    let moved = MovedState {
        expected_head: None,
        actual_head: Some(CommitId::from_bytes([0x12; 33]).unwrap()),
        expected_base: LayerId::from_bytes([0x32; 33]).unwrap(),
        actual_base: LayerId::from_bytes([0x32; 33]).unwrap(),
    };
    let (mut control, worker) = pair(move |mut channel| {
        for reply in [
            observed(Reply::Committed(unchanged())),
            observed(Reply::Refused(ControlRefusal {
                code: ControlCode::HeadMoved,
                phase: "commit:publish".into(),
                moved: Some(moved),
                published: None,
                detail: "the Branch's head moved".into(),
            })),
            Reply::Committed(unchanged()),
        ] {
            let call = Call::decode(channel.receive.receive().unwrap()).unwrap();
            let Request::Observed {
                scope,
                traced,
                request,
            } = call.request
            else {
                panic!("the Commit was not sent as an observation")
            };
            assert!(traced && scope != [0; 32]);
            assert_eq!(*request, Request::Commit(commit_control()));
            channel
                .send
                .send(&Answer { id: call.id, reply }.encode().unwrap())
                .unwrap();
        }
    });
    let mut api = layerfs_sandbox::internal::workspace(&mut control);
    let (reply, seen) = api.commit_observed(commit_control()).unwrap();
    assert!(matches!(reply, CommitReply::Committed(_)), "{reply:?}");
    assert_eq!(seen, Some(telemetry()));
    let failure = api.commit_observed(commit_control()).unwrap_err();
    assert!(
        matches!(failure.cause, layerfs_sandbox::OperationCause::Remote(ref refused) if refused.code == ControlCode::HeadMoved)
    );
    assert!(!failure.attempted());
    assert_eq!(
        api.commit_observed(commit_control()).unwrap(),
        (CommitReply::Committed(Box::new(unchanged())), None)
    );
    worker.join().unwrap();
}

/// Only a traced observation is answered `Reply::Observed`: a plain Commit,
/// and an untraced observation, refuse that answer as one that does not
/// match the request.
#[test]
fn an_untraced_commit_refuses_an_observed_answer() {
    let requests = [
        Request::Commit(commit_control()),
        Request::Observed {
            scope: [7; 32],
            request: Box::new(Request::Commit(commit_control())),
            traced: false,
        },
    ];
    for request in requests {
        let (mut control, worker) = pair(|mut channel| {
            let call = Call::decode(channel.receive.receive().unwrap()).unwrap();
            let answer = Answer {
                id: call.id,
                reply: observed(Reply::Committed(unchanged())),
            }
            .encode()
            .unwrap();
            channel.send.send(&answer).unwrap();
        });
        let failed = control.call(request).unwrap_err();
        assert_eq!(
            (failed.attempted, failed.phase),
            (true, ControlPhase::Validate)
        );
        worker.join().unwrap();
    }
}
