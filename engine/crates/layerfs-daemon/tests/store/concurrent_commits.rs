//! Concurrent Commits to one Branch (#352 F-008). A stale Commit merges with
//! the head current at its publication: different paths are Committed with a
//! merge, the same path is the planned Conflict. Nothing here sleeps; barriers
//! start the Commits together and every wait is bounded by the test ceiling.
//! Workspace Commits go through the daemon; the SDK calls that set up and read
//! back run in-process over the same Store (#352 F-020).
use crate::sdk::support;

use layerfs_content::filesystem::PathName;
use layerfs_daemon::workspace::Service;
use layerfs_history::{BranchId, HistoryName, LayerStackId, WorkspaceId};
use layerfs_protocol::daemon::{CommitControl, Reply, Request};
use layerfs_protocol::sdk::SdkValue;
use layerfs_vfs::{Operation, Outcome, Position, Time};
use std::{fs, sync::Barrier};

const LANE: &str = "lane";

/// SDK calls in-process and a daemon `Service` over the same opened Store.
struct Fixture {
    sdk: support::Fixture,
    service: Service,
}
impl Fixture {
    fn call(&self, method: &str, fields: Vec<(&str, SdkValue)>) -> SdkValue {
        self.sdk.call(method, fields)
    }
    fn cleanup(self) {
        drop(self.service);
        self.sdk.cleanup();
    }
}

fn fixture(label: &str) -> Fixture {
    let sdk = support::Fixture::new(label, |source| {
        fs::write(source.join("seed.txt"), b"seed\n").unwrap();
        1
    });
    sdk.fork(LANE);
    let service = Service::new(sdk.service.store.clone(), &sdk.owner);
    Fixture { sdk, service }
}

fn mount(id: u8) -> Request {
    Request::Mount {
        workspace: WorkspaceId::from_authority([id; 32]).unwrap(),
        target: layerfs_protocol::daemon::BindTarget::Id(BranchId::named(
            LayerStackId::from_authority([23; 16]),
            &HistoryName::new(LANE).unwrap(),
        )),
        place: layerfs_protocol::daemon::MountPlace::default(),
    }
}

/// Mounts a Workspace on the lane and creates `/name` holding `bytes`,
/// without committing.
fn mounted_write(
    fixture: &Fixture,
    id: u8,
    name: &str,
    bytes: &[u8],
) -> layerfs_protocol::daemon::WorkspaceToken {
    let bound = fixture.service.execute_control(&mount(id)).unwrap();
    let Reply::Bound { token, .. } = bound.reply else {
        panic!("binding: {:?}", bound.reply);
    };
    let operation = fixture.service.operation(token).unwrap();
    let route = operation.workspace().route();
    let source = operation
        .overlay()
        .acquire_base_source(route, 9000 + u64::from(id))
        .unwrap();
    let view = operation.workspace().view_for_source(source).unwrap();
    let now = Time {
        seconds: 123,
        nanoseconds: 0,
    };
    let apply = |op| {
        let outcome = operation
            .workspace()
            .mutate(operation.overlay(), operation.ports(), &view, op, now)
            .unwrap();
        let Outcome::Applied { publication, stat } = outcome else {
            panic!("mutation: {outcome:?}");
        };
        operation.overlay().reply_attempted(publication).unwrap();
        stat
    };
    let created = apply(Operation::Create {
        parent: view.root_serial(),
        name: PathName::new(name).unwrap(),
        mode: 0o644,
    })
    .expect("created inode");
    apply(Operation::Write {
        serial: created.serial,
        position: Position::At(0),
        data: bytes.to_vec().into(),
    });
    drop(view);
    operation
        .overlay()
        .release_base_source(route, source)
        .unwrap();
    token
}

/// Commits every Workspace at once and returns each reply, in Workspace order.
fn commit_together(
    fixture: &Fixture,
    tokens: &[layerfs_protocol::daemon::WorkspaceToken],
) -> Vec<Reply> {
    let barrier = Barrier::new(tokens.len());
    let replies = std::thread::scope(|scope| {
        let workers: Vec<_> = tokens
            .iter()
            .map(|token| {
                let service = &fixture.service;
                let barrier = &barrier;
                let token = *token;
                scope.spawn(move || {
                    barrier.wait();
                    service
                        .execute_control(&Request::Commit(
                            CommitControl {
                                caller: None,
                                token,
                                force: false,
                                message: None,
                                expected: None,
                            },
                            None,
                        ))
                        .map(|done| done.reply)
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .collect::<Vec<_>>()
    });
    for token in tokens {
        fixture
            .service
            .execute_control(&Request::ReleaseUnattached(*token))
            .unwrap();
    }
    replies
        .into_iter()
        .map(|reply| reply.unwrap_or_else(|failure| panic!("Commit failed: {failure:?}")))
        .collect()
}

fn read(fixture: &Fixture, path: &str) -> String {
    fixture
        .call(
            "file.read",
            vec![
                ("branch", SdkValue::text(LANE)),
                ("path", SdkValue::text(path)),
            ],
        )
        .get_text("text")
        .unwrap()
        .to_owned()
}

#[test]
fn stale_workspace_commits_of_different_files_all_publish() {
    let fixture = fixture("f008-different");
    let tokens: Vec<_> = (0..4u8)
        .map(|i| {
            mounted_write(
                &fixture,
                60 + i,
                &format!("w{i}.txt"),
                format!("{i}\n").as_bytes(),
            )
        })
        .collect();
    let replies = commit_together(&fixture, &tokens);
    let published = replies
        .iter()
        .filter(|reply| {
            matches!(
                reply,
                Reply::Committed {
                    merged: None,
                    folded: false,
                    ..
                } | Reply::Committed {
                    merged: Some(_),
                    folded: false,
                    ..
                }
            )
        })
        .count();
    assert_eq!(
        published,
        tokens.len(),
        "every Commit publishes: {replies:?}"
    );
    for i in 0..tokens.len() {
        assert_eq!(read(&fixture, &format!("/w{i}.txt")), format!("{i}\n"));
    }
    assert_eq!(read(&fixture, "/seed.txt"), "seed\n");
    fixture.cleanup();
}

#[test]
fn stale_workspace_commits_of_one_file_give_one_conflict() {
    let fixture = fixture("f008-same");
    let tokens = [
        mounted_write(&fixture, 70, "same.txt", b"alpha\n"),
        mounted_write(&fixture, 71, "same.txt", b"bravo\n"),
    ];
    let replies = commit_together(&fixture, &tokens);
    let published = replies
        .iter()
        .filter(|reply| {
            matches!(
                reply,
                Reply::Committed {
                    merged: None,
                    folded: false,
                    ..
                } | Reply::Committed {
                    merged: Some(_),
                    folded: false,
                    ..
                }
            )
        })
        .count();
    let conflicts = replies
        .iter()
        .filter(|reply| matches!(reply, Reply::Conflict(_)))
        .count();
    assert_eq!((published, conflicts), (1, 1), "{replies:?}");
    let winner = if matches!(replies[0], Reply::Conflict(_)) {
        "bravo\n"
    } else {
        "alpha\n"
    };
    assert_eq!(read(&fixture, "/same.txt"), winner);
    fixture.cleanup();
}

#[test]
fn concurrent_fs_writes_of_different_files_all_publish() {
    let fixture = fixture("f008-fs");
    let count = 8;
    let barrier = Barrier::new(count);
    let kinds: Vec<String> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..count)
            .map(|i| {
                let fixture = &fixture;
                let barrier = &barrier;
                scope.spawn(move || {
                    barrier.wait();
                    let answer = fixture.call(
                        "file.write",
                        vec![
                            ("branch", SdkValue::text(LANE)),
                            ("path", SdkValue::text(format!("/fs{i}.txt"))),
                            ("content", SdkValue::text(format!("fs {i}\n"))),
                        ],
                    );
                    answer.get_text("kind").unwrap_or("refused").to_owned()
                })
            })
            .collect();
        workers.into_iter().map(|w| w.join().unwrap()).collect()
    });
    assert!(kinds.iter().all(|kind| kind == "Committed"), "{kinds:?}");
    for i in 0..count {
        assert_eq!(read(&fixture, &format!("/fs{i}.txt")), format!("fs {i}\n"));
    }
    fixture.cleanup();
}

/// Logical mounts use the same handoff as FUSE/NFS. No kernel required.
#[test]
fn unmount_during_capture_retires_on_return_and_unwind() {
    use layerfs_protocol::daemon::CommitKnowledge;
    use std::{sync::mpsc, time::Duration};

    let fixture = fixture("retire-capture");
    let mut previous = None;
    for unwind in [false, true] {
        let token = mounted_write(&fixture, 77, "pending.txt", b"unpublished");
        let service = &fixture.service;
        if let Some(stale) = previous.replace(token) {
            assert_ne!(stale, token);
            assert!(service.unmount(stale).is_err());
            assert!(service.operation(token).is_ok());
        }
        let (entered, held) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        std::thread::scope(|scope| {
            let worker = scope.spawn(move || {
                service
                    .execute(
                        &Request::Commit(
                            CommitControl {
                                token,
                                caller: None,
                                message: None,
                                expected: None,
                                force: false,
                            },
                            None,
                        ),
                        move |_, _, snapshot| {
                            entered.send(()).unwrap();
                            wait.recv_timeout(Duration::from_secs(10)).unwrap();
                            assert!(!unwind, "injected Commit unwind");
                            Ok(layerfs_content::filesystem::FilesystemRootId(
                                snapshot.effective_root,
                            ))
                        },
                    )
                    .is_ok()
            });
            held.recv_timeout(Duration::from_secs(10)).unwrap();
            if !unwind {
                check_sibling_progress(&fixture);
                assert!(!worker.is_finished());
            }
            for ticket in 1..=2 {
                let revoked = service
                    .execute_control(&Request::RevokeForUnmount(token))
                    .unwrap();
                assert_eq!(revoked.reply, Reply::Revoked(token, ticket));
                let status = service.execute_control(&Request::Status(token)).unwrap();
                assert!(matches!(status.reply, Reply::Status(ref status)
                    if status.broken.as_deref() == Some(layerfs_protocol::daemon::REVOKED_BEFORE_DETACH)));
                assert!(service.operation(token).is_err());
            }
            assert!(service
                .execute_control(&Request::DetachRevoked(token, 1))
                .is_err());
            let unmount = Request::DetachRevoked(token, 2);
            let done = service.execute_control(&unmount).unwrap();
            assert_eq!(
                done.reply,
                Reply::UnmountPending(token, CommitKnowledge::Unknown)
            );
            assert!(!worker.is_finished());
            assert!(service.operation(token).is_err());
            assert!(service.execute_control(&unmount).is_err());
            assert!(service
                .execute_control(&Request::RevokeForUnmount(token))
                .is_err());
            assert_eq!(service.workspaces(), Some(1));
            let status = service.execute_control(&Request::Status(token)).unwrap();
            let Reply::Status(status) = status.reply else {
                panic!("expected pending cleanup");
            };
            assert!(status.broken.is_some() && status.local.is_none());
            let mut fillers = Vec::new();
            if !unwind {
                let limit = fixture.sdk.owner.configuration().namespaces;
                for id in 1..limit {
                    let reply = service
                        .execute_control(&mount(id.try_into().unwrap()))
                        .unwrap()
                        .reply;
                    let Reply::Bound { token, .. } = reply else {
                        panic!("bind: {reply:?}")
                    };
                    fillers.push(token);
                }
                assert!(matches!(
                    service.execute_control(&mount(100)),
                    Err(layerfs_daemon::workspace::Failure::Rejected(
                        layerfs_protocol::daemon::ControlCode::Capacity,
                        _
                    ))
                ));
            }
            release.send(()).unwrap();
            assert_eq!(worker.join().is_err(), unwind);
            if !unwind {
                let reply = service.execute_control(&mount(100)).unwrap().reply;
                let Reply::Bound { token, .. } = reply else {
                    panic!("bind after retirement: {reply:?}")
                };
                fillers.push(token);
                for filler in fillers {
                    service
                        .execute_control(&Request::ReleaseUnattached(filler))
                        .unwrap();
                }
            }
            assert_eq!(service.workspaces(), Some(0));
            assert!(service.operation(token).is_err());
        });
    }
    fixture.cleanup();
}

#[test]
fn destructive_unmount_replies_while_the_overlay_job_is_still_running() {
    use layerfs_protocol::daemon::CommitKnowledge;
    use std::{
        sync::mpsc,
        time::{Duration, Instant},
    };

    let fixture = fixture("retire-occupied");
    let token = mounted_write(&fixture, 63, "dirty.txt", b"discard");
    let service = &fixture.service;
    let route = service.operation(token).unwrap().workspace().route();
    let owner = fixture.sdk.owner.client();
    let (entered, held) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    let job = std::thread::spawn(move || {
        owner
            .call(
                route,
                layerfs_daemon::ServiceClass::General,
                None,
                move |_| {
                    entered.send(()).unwrap();
                    wait.recv_timeout(Duration::from_secs(10)).unwrap();
                    Ok(())
                },
            )
            .unwrap();
    });
    held.recv_timeout(Duration::from_secs(10)).unwrap();
    let revoke = service
        .execute_control(&Request::RevokeForUnmount(token))
        .unwrap();
    assert_eq!(revoke.reply, Reply::Revoked(token, 1));
    let done = service
        .execute_control(&Request::DetachRevoked(token, 1))
        .unwrap();
    assert_eq!(
        done.reply,
        Reply::UnmountPending(token, CommitKnowledge::Absent)
    );
    assert!(!job.is_finished());
    assert_eq!(service.workspaces(), Some(1));
    assert!(service.operation(token).is_err());
    let status = service.execute_control(&Request::Status(token)).unwrap();
    assert!(
        matches!(status.reply, Reply::Status(ref s) if s.broken.is_some() && s.local.is_none())
    );
    release.send(()).unwrap();
    job.join().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while service.workspaces() != Some(0) {
        assert!(
            Instant::now() < deadline,
            "blocked retirement failed to drain"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    fixture.cleanup();
}

// The first Workspace is paused inside Commit capture. Three siblings and a
// fifth mount must all publish and read back before we release that Commit.
fn check_sibling_progress(fixture: &Fixture) {
    let started = std::time::Instant::now();
    let tokens: Vec<_> = (1..=4)
        .map(|i| mounted_write(fixture, i, &format!("healthy{i}"), &[b'0' + i]))
        .collect();
    assert_eq!(fixture.service.workspaces(), Some(5));
    for reply in commit_together(fixture, &tokens) {
        assert!(
            matches!(
                reply,
                Reply::Committed {
                    merged: None,
                    folded: false,
                    ..
                } | Reply::Committed {
                    merged: Some(_),
                    folded: false,
                    ..
                }
            ),
            "{reply:?}"
        );
    }
    for i in 1..=4 {
        assert_eq!(read(fixture, &format!("/healthy{i}")), i.to_string());
    }
    eprintln!(
        "four siblings mounted, published and read: {:?}",
        started.elapsed()
    );
}

#[test]
fn supplied_attempt_is_never_republished() {
    use layerfs_history::CommitAttempt;
    for force in [false, true] {
        let f = fixture(if force { "replay-force" } else { "replay" });
        let id = CommitAttempt::from_bytes([0xdb; 16]);
        let commit = |token| {
            f.service.execute_control(&Request::Commit(
                CommitControl {
                    caller: None,
                    token,
                    force,
                    message: None,
                    expected: None,
                },
                Some(id),
            ))
        };
        let get = || f.sdk.service.store.history().commit_by_attempt(id).unwrap();
        assert!(get().is_none());
        let first = mounted_write(&f, 44, "original", b"first");
        assert!(matches!(
            commit(first).unwrap().reply,
            Reply::Committed {
                merged: None,
                folded: false,
                ..
            }
        ));
        let record = get().unwrap();
        let next = mounted_write(&f, 45, "second", b"repeat");
        let failure = commit(next).expect_err("reusing the attempt must fail");
        let layerfs_daemon::workspace::Failure::Commit(failed) = failure else {
            panic!("unexpected failure: {failure:?}");
        };
        assert!(failed.published.is_none());
        assert!(failed.locally_settled);
        drop(failed);
        let branch = record.meta.branch.unwrap();
        let head = f.sdk.service.store.history().branch_snapshot(branch);
        assert_eq!(head.unwrap().unwrap().branch.head_commit, Some(record.id));
        assert_eq!(get().unwrap().id, record.id);
        assert_eq!(read(&f, "/original"), "first");
        for token in [first, next] {
            f.service
                .execute_control(&Request::ReleaseUnattached(token))
                .unwrap();
        }
        f.cleanup();
    }
}
