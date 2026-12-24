//! Bounded public control records preserve exact identities and failure knowledge.
use layerfs_content::ObjectId;
use layerfs_history::{
    error::MovedState, BranchId, BranchRecord, BranchSnapshot, CommitHistoryRequest, CommitId,
    CommitMeta, CommitOutcome, CommitRecord, CommitVia, ForkRequest, ForkSource, HistoryName,
    LayerId, LayerStackId, Page, PageResult, WorkspaceId,
};
use layerfs_protocol::daemon::*;
fn binding() -> BranchSnapshot {
    let root = ObjectId::for_bytes(b"control root");
    BranchSnapshot {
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
    }
}
fn token() -> WorkspaceToken {
    WorkspaceToken {
        workspace: WorkspaceId::from_authority([3; 32]).unwrap(),
        namespace: 7,
    }
}
fn record() -> CommitRecord {
    let value = binding();
    CommitRecord {
        id: value.branch.head_commit.unwrap(),
        stack: value.branch.stack,
        root: value.effective_root,
        parent: None,
        base_layer: value.branch.base_layer,
        second_parent: None,
        meta: CommitMeta::new(CommitVia::Workspace),
    }
}

#[test]
fn dirty_reply_flags_a_clipped_path() {
    let path = format!("/{}", "a".repeat(4096));
    let answer = Answer {
        id: 1,
        reply: Reply::Dirty(Box::new(DirtyReport {
            token: token(),
            paths: vec![path.clone()],
            inodes: 1,
            entries: 0,
            pending_merge: false,
            truncated: false,
        })),
    };
    let decoded = Answer::decode(&answer.encode().unwrap()).unwrap();
    let Reply::Dirty(report) = decoded.reply else {
        panic!("expected a dirty reply");
    };
    assert!(report.truncated);
    assert_eq!(report.paths, [&path[..4096]]);
}

#[test]
fn commands_are_bounded_exact_and_reject_every_truncated_prefix() {
    let binding = binding();
    let token = token();
    let commands = [
        Request::Mount {
            workspace: token.workspace,
            branch: binding.branch.id,
        },
        // #64: names travel as given, an invalid one too
        Request::MountNamed {
            workspace: token.workspace,
            project: "project".into(),
            branch: "Not A Name".into(),
        },
        // #G4: a mount that knows where it runs travels with both names,
        // and the Sandbox generation its record named
        Request::MountPlaced {
            workspace: token.workspace,
            branch: binding.branch.id,
            place: MountPlace::new(Some("sbx-1"), Some("docker"))
                .with_generation(Some("p1:sandbox:10:aa"))
                .with_machine_incarnation(Some("p1:worker:10:cc")),
        },
        // a name the caller knows alone still travels exactly
        Request::MountNamedPlaced {
            workspace: token.workspace,
            project: "project".into(),
            branch: "work".into(),
            place: MountPlace::new(None, Some("machine-1")),
        },
        Request::Commit(CommitControl {
            caller: None,
            token,
            force: false,
            message: Some("agent".into()),
            expected: None,
        }),
        Request::Status(token),
        Request::Unmount(UnmountControl {
            token,
            discard: true,
        }),
        Request::Attach(token),
        Request::AttachNamed {
            token,
            name: "feature-login".into(),
        },
        Request::AttachWith {
            io_uring: false,
            token,
            writeback: true,
            name: None,
            target: None,
            allow_other: false,
        },
        Request::AttachWith {
            io_uring: false,
            token,
            writeback: false,
            name: None,
            target: None,
            allow_other: false,
        },
        Request::AttachWith {
            io_uring: false,
            token,
            writeback: true,
            name: Some("feature-login".into()),
            target: None,
            allow_other: false,
        },
        // host mode `--path`: an explicit mount point travels exactly
        Request::AttachWith {
            io_uring: false,
            token,
            writeback: false,
            name: Some("feature-login".into()),
            target: Some("/home/agent/work tree".into()),
            allow_other: false,
        },
        // host mode `--allow-other` (#1207), with and without a target
        Request::AttachWith {
            io_uring: false,
            token,
            writeback: false,
            name: Some("feature-login".into()),
            target: None,
            allow_other: true,
        },
        Request::AttachWith {
            io_uring: false,
            token,
            writeback: true,
            name: Some("feature-login".into()),
            target: Some("/home/agent/work tree".into()),
            allow_other: true,
        },
        Request::Drain(token),
        Request::Locate(token.workspace),
        Request::Fork(ForkRequest {
            stack: binding.branch.stack,
            branch: BranchId::from_authority([4; 16]),
            name: HistoryName::new("fork").unwrap(),
            source: ForkSource::Commit {
                branch: binding.branch.id,
                commit: record().id,
            },
        }),
        Request::Branches {
            stack: binding.branch.stack,
            page: Page {
                cursor: Some(vec![5; 160]),
                limit: 1,
            },
        },
        Request::History(CommitHistoryRequest {
            branch: binding.branch.id,
            start: None,
            cursor: Some(vec![5; 160]),
            limit: 1,
        }),
    ];
    for (index, request) in commands.into_iter().enumerate() {
        let call = Call {
            id: index as u64 + 1,
            request,
        };
        let bytes = call.encode().unwrap();
        assert_eq!(Call::decode(&bytes).unwrap(), call);
        assert!(bytes.len() < 8192);
        for end in 0..bytes.len() {
            assert!(Call::decode(&bytes[..end]).is_err());
        }
        let mut extra = bytes;
        extra.push(0);
        assert!(Call::decode(&extra).is_err());
    }
    assert!(Call {
        id: 1,
        request: Request::History(CommitHistoryRequest {
            branch: binding.branch.id,
            start: None,
            cursor: None,
            limit: HISTORY_WINDOW + 1
        })
    }
    .encode()
    .is_err());
    assert!(Call {
        id: 1,
        request: Request::Status(WorkspaceToken {
            namespace: 0,
            ..token
        })
    }
    .encode()
    .is_err());
    // a named attach's folder is one plain Workspace name (#846)
    for name in [
        "",
        ".",
        "..",
        ".appledouble",
        "a/b",
        "Agent",
        "-a",
        "a-",
        &"a".repeat(64),
    ] {
        for request in [
            Request::AttachNamed {
                token,
                name: name.into(),
            },
            Request::AttachWith {
                io_uring: false,
                token,
                writeback: true,
                name: Some(name.into()),
                target: None,
                allow_other: false,
            },
        ] {
            let call = Call { id: 1, request };
            assert!(call.encode().is_err(), "{name:?}");
        }
    }
    assert_eq!(checked_mount_name("a.b_c-1"), Ok("a.b_c-1"));
    // an explicit target is one absolute plain path, not the root
    for target in ["", "/", "relative/dir", "/a/../b", "/a/./b", "/a\0b"]
        .into_iter()
        .map(str::to_owned)
        .chain([format!("/{}", "a".repeat(MOUNT_DIRECTORY_LIMIT))])
    {
        let call = Call {
            id: 1,
            request: Request::AttachWith {
                io_uring: false,
                token,
                writeback: false,
                name: None,
                target: Some(target.clone()),
                allow_other: false,
            },
        };
        assert!(call.encode().is_err(), "{target:?}");
    }
    assert_eq!(checked_mount_target("/a/b"), Ok("/a/b"));
}
/// Without a target the attach record keeps the bytes it had before the
/// field existed; with one it is a separate kind.
#[test]
fn an_attach_without_a_target_keeps_its_original_record() {
    let token = WorkspaceToken {
        workspace: WorkspaceId::from_authority([5; 32]).unwrap(),
        namespace: 9,
    };
    let attach = |target: Option<String>, allow_other: bool| {
        Call {
            id: 7,
            request: Request::AttachWith {
                io_uring: false,
                token,
                writeback: true,
                name: None,
                target,
                allow_other,
            },
        }
        .encode()
        .unwrap()
    };
    let plain = |target: Option<String>| attach(target, false);
    let without = plain(None);
    let with = plain(Some("/mnt/work".into()));
    let kind = 5 + 8;
    assert_eq!(without[kind], 22);
    assert_eq!(with[kind], 23);
    assert_eq!(with[..kind], without[..kind]);
    assert_eq!(with[kind + 1..without.len()], without[kind + 1..]);
    // `allow_other` (#1207) is its own pair of kinds and changes no other
    // byte, so a mount without it sends what it always sent
    let shared = attach(None, true);
    let shared_at = attach(Some("/mnt/work".into()), true);
    assert_eq!(shared[kind], 24);
    assert_eq!(shared_at[kind], 25);
    assert_eq!(shared[..kind], without[..kind]);
    assert_eq!(shared[kind + 1..], without[kind + 1..]);
    assert_eq!(shared_at[kind + 1..], with[kind + 1..]);
    for (bytes, target) in [(&shared, None), (&shared_at, Some("/mnt/work"))] {
        match Call::decode(bytes).unwrap().request {
            Request::AttachWith {
                allow_other,
                target: decoded,
                ..
            } => {
                assert!(allow_other);
                assert_eq!(decoded.as_deref(), target);
            }
            other => panic!("{other:?}"),
        }
    }
}
#[test]
fn an_io_uring_attach_has_distinct_record_kinds_and_roundtrips() {
    let token = WorkspaceToken {
        workspace: WorkspaceId::from_authority([5; 32]).unwrap(),
        namespace: 9,
    };
    for (expected, target, allow_other) in [
        (26, None, false),
        (27, Some("/mnt/work"), false),
        (28, None, true),
        (29, Some("/mnt/work"), true),
    ] {
        let call = Call {
            id: 7,
            request: Request::AttachWith {
                io_uring: true,
                token,
                writeback: true,
                name: None,
                target: target.map(str::to_owned),
                allow_other,
            },
        };
        let bytes = call.encode().unwrap();
        assert_eq!(bytes[5 + 8], expected);
        match Call::decode(&bytes).unwrap().request {
            Request::AttachWith {
                io_uring,
                token: decoded_token,
                writeback,
                target: decoded_target,
                allow_other: decoded_allow_other,
                ..
            } => {
                assert!(io_uring);
                assert_eq!(decoded_token, token);
                assert!(writeback);
                assert_eq!(decoded_target.as_deref(), target);
                assert_eq!(decoded_allow_other, allow_other);
            }
            other => panic!("{other:?}"),
        }
    }
}

#[test]
fn replies_preserve_scoped_status_conflict_and_known_publication() {
    let binding = binding();
    let token = token();
    let outcome = CommitOutcome::Committed {
        record: Box::new(record()),
        displaced: None,
    };
    let replies = [
        Reply::Bound {
            token,
            binding: binding.clone(),
        },
        Reply::Committed(outcome.clone()),
        Reply::Branches(PageResult {
            records: vec![binding.branch.clone()],
            continuation: Some(vec![5; 160]),
        }),
        Reply::Status(Box::new(WorkspaceStatus {
            token,
            binding: binding.clone(),
            activity: Activity::LocalFailure,
            epoch: 19,
            epoch_saturated: false,
            published: Some(outcome.clone()),
            local: Some(LocalObservation {
                revision: 8,
                active: 3,
                captured: Some(2),
                captured_revision: Some(7),
                base_root: binding.effective_root.to_bytes(),
                dirty_inodes: 11,
                dirty_directory_entries: 2,
                closed: false,
                base_readers: 1,
            }),
            local_failure: None,
            kernel: None,
        })),
        Reply::Unmounted(token),
        Reply::Drained(token),
        Reply::Forked(binding.clone()),
        Reply::History(PageResult {
            records: vec![record(); HISTORY_WINDOW as usize],
            continuation: Some(vec![8; 160]),
        }),
        Reply::Refused(ControlRefusal {
            code: ControlCode::HeadMoved,
            phase: "Commit Publish".into(),
            moved: Some(MovedState {
                expected_head: None,
                actual_head: binding.branch.head_commit,
                expected_base: binding.branch.base_layer,
                actual_base: binding.branch.base_layer,
            }),
            published: None,
            detail: "original deciding conflict".into(),
        }),
        Reply::Refused(ControlRefusal {
            code: ControlCode::Unknown,
            phase: "Commit Install".into(),
            moved: None,
            published: Some(outcome),
            detail: "known history, uncertain local completion".into(),
        }),
    ];
    let replies = replies.into_iter().chain(duplex_replies(&binding, token));
    for (index, reply) in replies.enumerate() {
        let answer = Answer {
            id: index as u64 + 1,
            reply,
        };
        let bytes = answer.encode().unwrap();
        assert!(bytes.len() <= 8192);
        assert_eq!(Answer::decode(&bytes).unwrap(), answer);
        for end in 0..bytes.len() {
            assert!(Answer::decode(&bytes[..end]).is_err());
        }
        let mut extra = bytes;
        extra.push(0);
        assert!(Answer::decode(&extra).is_err());
    }
}
fn duplex_replies(binding: &BranchSnapshot, token: WorkspaceToken) -> Vec<Reply> {
    let ready = ReadyMount {
        token,
        directory: "/mnt/layerfs/".to_owned() + &"d".repeat(MOUNT_DIRECTORY_LIMIT - 13),
        receipt: MountReceipt {
            mount: u64::MAX,
            root: 7,
            mount_id: 911,
            device_major: 0,
            device_minor: 64,
            abi_major: 7,
            abi_minor: 41,
            offered: u64::MAX - 1,
            selected: (1 << 22) | 1,
            max_write: 131072,
            max_readahead: 131072,
            max_background: 1,
            congestion_threshold: 1,
            page_size: 4096,
            loops: 2,
            abort_bound: true,
        },
    };
    let work = MountWork {
        loops_configured: 2,
        loops_entered: 2,
        loops_exited: 1,
        loops_joined: 0,
        active: 2,
        retained: 1,
        completed: u64::MAX,
        served: 12,
        inline: 5,
        refused: 6,
        terminal: 7,
        forget_units: 9,
    };
    let status = |activity, kernel| WorkspaceStatus {
        token,
        binding: binding.clone(),
        activity,
        epoch: 3,
        epoch_saturated: false,
        published: None,
        local: None,
        local_failure: Some(ControlRefusal {
            code: ControlCode::Failed,
            phase: "x".repeat(64),
            moved: None,
            published: None,
            detail: "y".repeat(2048),
        }),
        kernel,
    };
    let kernel = |phase, ready, detached, work| MountStatus {
        phase,
        ready,
        detached,
        work,
    };
    vec![
        Reply::Ready(Box::new(ready.clone())),
        Reply::Status(Box::new(status(
            Activity::Attaching,
            Some(kernel(MountPhase::Attaching, None, false, None)),
        ))),
        Reply::Status(Box::new(status(
            Activity::Idle,
            Some(kernel(
                MountPhase::Ready,
                Some(ready.clone()),
                false,
                Some(work),
            )),
        ))),
        Reply::Located(Box::new(status(Activity::Idle, None))),
        Reply::Located(Box::new(status(
            Activity::Closing,
            Some(kernel(MountPhase::Draining, Some(ready), true, Some(work))),
        ))),
        Reply::Retained(Box::new(TeardownCustody {
            token,
            stage: TeardownStage::Requests,
            detached: true,
            work: Some(work),
            detail: "z".repeat(2048),
            forced: None,
            force_admitted: true,
        })),
        // Under tag 15 the flag ends the custody body, before the facts.
        Reply::Retained(Box::new(TeardownCustody {
            token,
            stage: TeardownStage::Detach,
            detached: false,
            work: None,
            detail: "forced client unmount: signal: 9 (SIGKILL)".into(),
            forced: Some(ForcedFacts {
                abort: AbortDisposition::Written,
                detach: DetachDisposition::Failed,
                commit: CommitKnowledge::Absent,
                fenced: 3,
            }),
            force_admitted: false,
        })),
    ]
}
#[test]
fn duplex_block_is_additive_and_bounded_fields_are_refused_before_send() {
    let binding = binding();
    let token = token();
    let plain = WorkspaceStatus {
        token,
        binding: binding.clone(),
        activity: Activity::Idle,
        epoch: 1,
        epoch_saturated: false,
        published: None,
        local: Some(LocalObservation {
            revision: 1,
            active: 1,
            captured: None,
            captured_revision: None,
            base_root: binding.effective_root.to_bytes(),
            dirty_inodes: 0,
            dirty_directory_entries: 0,
            closed: false,
            base_readers: 0,
        }),
        local_failure: None,
        kernel: None,
    };
    let original = Answer {
        id: 9,
        reply: Reply::Status(Box::new(plain.clone())),
    }
    .encode()
    .unwrap();
    let mut extended = plain;
    extended.kernel = Some(MountStatus {
        phase: MountPhase::Unattached,
        ready: None,
        detached: false,
        work: None,
    });
    let additive = Answer {
        id: 9,
        reply: Reply::Status(Box::new(extended)),
    }
    .encode()
    .unwrap();
    // Same fields under a distinct tag: the original record is unchanged and
    // is not a decodable prefix of the extended one.
    // Five magic bytes and the eight-byte correlation precede the reply tag.
    let tag = 13;
    assert_eq!(original[tag], 3);
    assert_eq!(additive[tag], 13);
    assert_eq!(original[tag + 1..], additive[tag + 1..original.len()]);
    assert!(Answer::decode(&additive[..original.len()]).is_err());
    let Reply::Ready(ready) = duplex_replies(&binding, token).remove(0) else {
        panic!("Ready fixture")
    };
    for invalid in [
        ReadyMount {
            directory: String::new(),
            ..(*ready).clone()
        },
        ReadyMount {
            directory: "d".repeat(MOUNT_DIRECTORY_LIMIT + 1),
            ..(*ready).clone()
        },
        ReadyMount {
            receipt: MountReceipt {
                mount: 0,
                ..ready.receipt
            },
            ..(*ready).clone()
        },
    ] {
        assert!(Answer {
            id: 1,
            reply: Reply::Ready(Box::new(invalid))
        }
        .encode()
        .is_err());
    }
}

#[test]
fn branch_page_bounds_are_checked_before_encoding_or_allocating_records() {
    let binding = binding();
    for limit in [0, HISTORY_WINDOW + 1] {
        assert!(Call {
            id: 1,
            request: Request::Branches {
                stack: binding.branch.stack,
                page: Page {
                    cursor: None,
                    limit
                },
            }
        }
        .encode()
        .is_err());
    }
    assert!(Answer {
        id: 1,
        reply: Reply::Branches(PageResult {
            records: vec![binding.branch; HISTORY_WINDOW as usize + 1],
            continuation: None,
        })
    }
    .encode()
    .is_err());
    let mut bytes = b"LFSA\x02".to_vec();
    bytes.extend_from_slice(&1u64.to_be_bytes());
    bytes.push(17);
    bytes.extend_from_slice(&(HISTORY_WINDOW + 1).to_be_bytes());
    assert_eq!(
        Answer::decode(&bytes).unwrap_err().0,
        "branches result window"
    );
}
