//! Normal and observed facades use one authenticated lifecycle with exact tokens.
use layerfs_content::ObjectId;
use layerfs_history::{CommitOutcome, WorkspaceId};
use layerfs_protocol::{
    daemon::{
        Answer, Call, CommitControl, ControlCode, ControlRefusal, Reply, Request, WorkspaceToken,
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
            reply: Reply::Drained(wrong),
        };
        channel.send.send(&answer.encode().unwrap()).unwrap();
    });
    let failed = control
        .call(Request::Observed {
            scope: [7; 32],
            request: Box::new(Request::Drain(token())),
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
    Reply::Committed {
        outcome: CommitOutcome::UpToDate {
            head: None,
            root: ObjectId::for_bytes(b"root"),
        },
        merged: None,
        folded: false,
    }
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
                    request: Box::new(Request::Commit(commit(), None)),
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
        assert!(
            matches!(
                reply,
                CommitReply::Committed {
                    merged: None,
                    folded: false,
                    ..
                }
            ),
            "{reply:?}"
        );
        assert_eq!(given, told);
    }
    let failure = workspace.commit_traced(commit(), [7; 32]).unwrap_err();
    assert_eq!(failure.request, Request::Commit(commit(), None));
    assert!(
        matches!(failure.cause, layerfs_sandbox::OperationCause::Remote(ref cause) if *cause == refusal)
    );
    // no answer: the outcome of a Commit that was sent is unknown
    let failure = workspace.commit_traced(commit(), [7; 32]).unwrap_err();
    assert_eq!(failure.request, Request::Commit(commit(), None));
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
        assert_eq!(call.request, Request::Commit(commit(), None));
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
            request: Box::new(Request::Commit(commit(), None)),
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
fn detach_sends_the_ticket_returned_by_revocation() {
    let (mut control, worker) = pair(|mut channel| {
        for (ticket, busy) in [(7, false), (9, true)] {
            let call = Call::decode(channel.receive.receive().unwrap()).unwrap();
            assert_eq!(call.request, Request::RevokeForUnmount(token()));
            let answer = Answer {
                id: call.id,
                reply: Reply::Revoked(token(), ticket),
            };
            channel.send.send(&answer.encode().unwrap()).unwrap();
            let call = Call::decode(channel.receive.receive().unwrap()).unwrap();
            assert_eq!(call.request, Request::DetachRevoked(token(), ticket));
            let reply = if busy {
                Reply::Refused(ControlRefusal {
                    code: ControlCode::Busy,
                    phase: "force:admission".into(),
                    moved: None,
                    published: None,
                    detail: "original owner retained".into(),
                })
            } else {
                Reply::Unmounted(token(), layerfs_protocol::daemon::CommitKnowledge::Absent)
            };
            channel
                .send
                .send(&Answer { id: call.id, reply }.encode().unwrap())
                .unwrap();
        }
    });
    let mut api = layerfs_sandbox::internal::workspace(&mut control);
    let ticket = api.revoke_for_unmount(token()).unwrap();
    assert_eq!(
        api.detach_revoked(token(), ticket).unwrap(),
        layerfs_sandbox::Unmounted::Closed
    );
    let ticket = api.revoke_for_unmount(token()).unwrap();
    let failure = api.detach_revoked(token(), ticket).unwrap_err();
    assert!(
        matches!(failure.cause, layerfs_sandbox::OperationCause::Remote(ref cause) if cause.code == ControlCode::Busy && cause.phase == "force:admission")
    );
    worker.join().unwrap();
}
/// A failed Attach is released only by a Close that kept no Commit
/// knowledge: an exact-token `Unmounted` carrying `Unknown` or `Published`
/// does not fit `ReleaseUnattached`, keeps the original reply and fences the
/// channel. `DetachRevoked` still answers all three.
#[test]
fn release_unattached_accepts_only_absent_commit_knowledge() {
    use layerfs_protocol::daemon::CommitKnowledge;
    let published = || {
        let Reply::Committed { outcome, .. } = unchanged() else {
            unreachable!()
        };
        CommitKnowledge::Published(Box::new(outcome))
    };
    for knowledge in [CommitKnowledge::Unknown, published()] {
        let sent = knowledge.clone();
        let (mut control, worker) = pair(move |mut channel| {
            let call = Call::decode(channel.receive.receive().unwrap()).unwrap();
            assert_eq!(call.request, Request::ReleaseUnattached(token()));
            let answer = Answer {
                id: call.id,
                reply: Reply::Unmounted(token(), sent),
            };
            channel.send.send(&answer.encode().unwrap()).unwrap();
        });
        let failure = layerfs_sandbox::internal::workspace(&mut control)
            .release_unattached(token())
            .unwrap_err();
        let layerfs_sandbox::OperationCause::Exchange(ref failed) = failure.cause else {
            panic!("{knowledge:?} was not refused by validation: {failure:?}");
        };
        assert_eq!(
            (failed.attempted, failed.phase),
            (true, ControlPhase::Validate)
        );
        assert_eq!(
            failed.received.as_ref().map(|answer| &answer.reply),
            Some(&Reply::Unmounted(token(), knowledge.clone()))
        );
        assert!(control.is_failed(), "{knowledge:?} left the channel usable");
        worker.join().unwrap();
    }
    let (mut control, worker) = pair(|mut channel| {
        let call = Call::decode(channel.receive.receive().unwrap()).unwrap();
        assert_eq!(call.request, Request::ReleaseUnattached(token()));
        let answer = Answer {
            id: call.id,
            reply: Reply::Unmounted(token(), CommitKnowledge::Absent),
        };
        channel.send.send(&answer.encode().unwrap()).unwrap();
    });
    layerfs_sandbox::internal::workspace(&mut control)
        .release_unattached(token())
        .unwrap();
    assert!(!control.is_failed());
    worker.join().unwrap();
    for knowledge in [CommitKnowledge::Unknown, published()] {
        let sent = knowledge.clone();
        let (mut control, worker) = pair(move |mut channel| {
            let call = Call::decode(channel.receive.receive().unwrap()).unwrap();
            assert_eq!(call.request, Request::DetachRevoked(token(), 5));
            let answer = Answer {
                id: call.id,
                reply: Reply::Unmounted(token(), sent),
            };
            channel.send.send(&answer.encode().unwrap()).unwrap();
        });
        assert_eq!(
            layerfs_sandbox::internal::workspace(&mut control)
                .detach_revoked(token(), 5)
                .unwrap(),
            layerfs_sandbox::Unmounted::ClosedWithCommit(knowledge)
        );
        assert!(!control.is_failed());
        worker.join().unwrap();
    }
}
