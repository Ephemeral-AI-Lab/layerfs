//! Normal and observed facades use one authenticated lifecycle with exact tokens.
use layerfs_content::ObjectId;
use layerfs_history::{CommitOutcome, WorkspaceId};
use layerfs_protocol::{
    daemon::{
        Answer, Call, CleanupObservation, CommitControl, ControlCode, ControlRefusal, Reply,
        Request, UnmountControl, WorkspaceToken,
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
fn commit() -> CommitControl {
    CommitControl {
        token: token(),
        force: false,
        message: None,
        caller: None,
        expected: None,
    }
}
fn unchanged() -> Reply {
    Reply::Committed(CommitOutcome::UpToDate {
        head: None,
        root: ObjectId::for_bytes(b"root"),
    })
}
/// `workspace.commit --detail` (layerfs-project#343): one Commit inside one
/// traced observation, its reply and telemetry apart. Telemetry the daemon
/// left out changes nothing else, and its refusal is the Commit's own.
#[test]
fn a_traced_commit_answers_its_own_reply_and_telemetry() {
    let telemetry = SdkValue::map([("save", SdkValue::Int(1))]);
    let refusal = ControlRefusal {
        code: ControlCode::Busy,
        phase: "commit:admission".into(),
        moved: None,
        published: None,
        detail: "another control operation runs".into(),
    };
    let observed = |reply| Reply::Observed {
        reply: Box::new(reply),
        telemetry: SdkValue::map([("save", SdkValue::Int(1))]),
    };
    let replies = [
        observed(unchanged()),
        unchanged(),
        observed(Reply::Refused(refusal.clone())),
    ];
    let (mut control, worker) = pair(move |mut channel| {
        for reply in replies {
            let call = Call::decode(channel.receive.receive().unwrap()).unwrap();
            assert_eq!(
                call.request,
                Request::Observed {
                    scope: [7; 32],
                    request: Box::new(Request::Commit(commit())),
                    traced: true,
                }
            );
            let answer = Answer { id: call.id, reply };
            channel.send.send(&answer.encode().unwrap()).unwrap();
        }
        // the fourth is received, and the peer goes away unanswered
        channel.receive.receive().unwrap();
    });
    let mut workspace = layerfs_sandbox::internal::workspace(&mut control);
    for told in [Some(telemetry), None] {
        let (reply, given) = workspace.commit_traced(commit(), [7; 32]).unwrap();
        assert!(matches!(reply, CommitReply::Committed(_)), "{reply:?}");
        assert_eq!(given, told);
    }
    let failure = workspace.commit_traced(commit(), [7; 32]).unwrap_err();
    assert_eq!(failure.request, Request::Commit(commit()));
    assert!(
        matches!(failure.cause, layerfs_sandbox::OperationCause::Remote(ref cause) if *cause == refusal)
    );
    // no answer: the outcome of a Commit that was sent is unknown
    let failure = workspace.commit_traced(commit(), [7; 32]).unwrap_err();
    assert_eq!(failure.request, Request::Commit(commit()));
    assert!(
        matches!(failure.cause, layerfs_sandbox::OperationCause::Exchange(_)),
        "{failure:?}"
    );
    assert!(failure.attempted(), "{failure:?}");
    worker.join().unwrap();
}
/// Telemetry nobody asked for is no answer to a plain Commit.
#[test]
fn an_untraced_commit_refuses_a_traced_reply() {
    let (mut control, worker) = pair(|mut channel| {
        let call = Call::decode(channel.receive.receive().unwrap()).unwrap();
        assert_eq!(call.request, Request::Commit(commit()));
        let answer = Answer {
            id: call.id,
            reply: Reply::Observed {
                reply: Box::new(unchanged()),
                telemetry: SdkValue::Null,
            },
        };
        channel.send.send(&answer.encode().unwrap()).unwrap();
    });
    let failure = layerfs_sandbox::internal::workspace(&mut control)
        .commit_with(commit())
        .unwrap_err();
    assert!(failure.attempted(), "{failure:?}");
    worker.join().unwrap();
}
/// Nor to an observation that was not traced.
#[test]
fn an_untraced_observation_refuses_a_traced_reply() {
    let (mut control, worker) = pair(|mut channel| {
        let call = Call::decode(channel.receive.receive().unwrap()).unwrap();
        let answer = Answer {
            id: call.id,
            reply: Reply::Observed {
                reply: Box::new(unchanged()),
                telemetry: SdkValue::Null,
            },
        };
        channel.send.send(&answer.encode().unwrap()).unwrap();
    });
    let failed = control
        .call(Request::Observed {
            scope: [7; 32],
            request: Box::new(Request::Commit(commit())),
            traced: false,
        })
        .unwrap_err();
    assert_eq!(
        (failed.attempted, failed.phase),
        (true, ControlPhase::Validate)
    );
    worker.join().unwrap();
}
#[test]
fn unmount_force_selects_one_original_request_without_unknown_relinquishment() {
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
