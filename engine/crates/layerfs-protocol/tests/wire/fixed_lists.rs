//! Fixed lists (#469): the replies that end an unmount and the forced cleanup
//! states. The matches below name every variant, so a new reply or state
//! fails to compile here until this list is changed on purpose.
use layerfs_content::ObjectId;
use layerfs_history::{
    BranchId, BranchRecord, BranchSnapshot, CommitOutcome, HistoryName, LayerId, LayerStackId,
    WorkspaceId,
};
use layerfs_protocol::daemon::*;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};

/// How a reply ends an unmount, or `None` when it never does.
fn unmount_terminal(reply: &Reply) -> Option<&'static str> {
    match reply {
        Reply::Unmounted(_, CommitKnowledge::Absent) => Some("Unmounted"),
        Reply::Unmounted(_, _) => Some("UnmountedWithCommit"),
        Reply::UnmountPending(_, _) => Some("UnmountPending"),
        Reply::ForceUnmounted(_) => Some("ForceUnmounted"),
        Reply::Refused(_) => Some("Refused"),
        Reply::SessionEnded
        | Reply::Hello(_)
        | Reply::Bound { .. }
        | Reply::Committed {
            merged: None,
            folded: false,
            ..
        }
        | Reply::Committed {
            merged: None,
            folded: true,
            ..
        }
        | Reply::Committed {
            merged: Some(_),
            folded: true,
            ..
        }
        | Reply::Committed {
            merged: Some(_),
            folded: false,
            ..
        }
        | Reply::Sdk(_)
        | Reply::SdkRefused(_)
        | Reply::Conflict(_)
        | Reply::Status(_)
        | Reply::Revoked(_, _)
        | Reply::Drained(_)
        | Reply::Ready(_)
        | Reply::Located(_)
        | Reply::Observed { .. } => None,
    }
}

fn cleanup_tag(cleanup: ForcedCleanup) -> u8 {
    match cleanup {
        ForcedCleanup::Held | ForcedCleanup::Gone | ForcedCleanup::Unobserved => cleanup as u8,
    }
}

fn token() -> WorkspaceToken {
    WorkspaceToken {
        workspace: WorkspaceId::from_authority([5; 32]).unwrap(),
        namespace: 9,
    }
}

fn binding() -> BranchSnapshot {
    let root = ObjectId::for_bytes(b"fixed list root");
    BranchSnapshot {
        branch: BranchRecord {
            forked_from: None,
            id: BranchId::from_authority([1; 16]),
            stack: LayerStackId::from_authority([2; 16]),
            name: HistoryName::new("main").unwrap(),
            base_layer: LayerId::from_bytes([0x32; 33]).unwrap(),
            head_commit: None,
        },
        head_root: None,
        base_root: root,
        effective_root: root,
        scope: ObjectId::for_bytes(b"fixed list scope"),
        profile: ObjectId::for_bytes(b"fixed list profile"),
    }
}

fn hello() -> DaemonStatus {
    DaemonStatus {
        instance: [9; 32],
        phase: DaemonPhase::ControlReady,
        store_session: StoreSession::Unknown,
        build: DaemonBuild {
            stamp: "unknown".into(),
            sha256: [0; 32],
        },
    }
}

fn outcome() -> CommitOutcome {
    CommitOutcome::UpToDate {
        head: None,
        root: ObjectId::for_bytes(b"fixed list outcome"),
    }
}

fn status(token: WorkspaceToken, binding: BranchSnapshot) -> Box<WorkspaceStatus> {
    Box::new(WorkspaceStatus {
        token,
        binding,
        activity: Activity::Idle,
        published: None,
        local: None,
        broken: None,
        kernel: None,
    })
}

fn ready(token: WorkspaceToken) -> ReadyMount {
    ReadyMount {
        token,
        directory: "/mnt/layerfs".into(),
        receipt: MountReceipt {
            route: layerfs_protocol::provision::daemon_setup::KernelRoute::Fuse,
            mount: 1,
            root: 1,
            mount_id: 1,
            device_major: 0,
            device_minor: 1,
            abi_major: 7,
            abi_minor: 31,
            offered: 0,
            selected: 0,
            max_write: 131_072,
            max_readahead: 131_072,
            max_background: 1,
            congestion_threshold: 1,
            page_size: 4096,
            loops: 1,
            abort_bound: false,
        },
    }
}

fn forced(cleanup: ForcedCleanup) -> Reply {
    Reply::ForceUnmounted(Box::new(ForceUnmounted {
        token: token(),
        abort: AbortDisposition::Written,
        commit: CommitKnowledge::Absent,
        cleanup,
    }))
}

/// One instance of every `Reply` variant, so the classification below covers
/// the whole wire type rather than only the terminal and a few other cases.
fn every_reply() -> Vec<Reply> {
    let token = token();
    let binding = binding();
    let outcome = outcome();
    let merged = MergedCommit {
        from: None,
        head: None,
        lww: Vec::new(),
    };
    vec![
        Reply::SessionEnded,
        Reply::Hello(hello()),
        Reply::Bound {
            token,
            binding: binding.clone(),
        },
        Reply::Committed {
            outcome: outcome.clone(),
            merged: None,
            folded: false,
        },
        Reply::Committed {
            outcome: outcome.clone(),
            merged: None,
            folded: true,
        },
        Reply::Committed {
            outcome: outcome.clone(),
            merged: Some(Box::new(merged.clone())),
            folded: true,
        },
        Reply::Committed {
            outcome: outcome.clone(),
            merged: Some(Box::new(merged)),
            folded: false,
        },
        Reply::Sdk(SdkValue::Null),
        Reply::SdkRefused(SdkRefusal {
            code: "FixedList".into(),
            message: "refused".into(),
            detail: SdkValue::Null,
        }),
        Reply::Conflict(Box::new(ConflictReport {
            head: None,
            base: None,
            markers: false,
            conflicts: Vec::new(),
            lww: Vec::new(),
            written: Vec::new(),
            truncated: false,
        })),
        Reply::Status(status(token, binding.clone())),
        Reply::Unmounted(token, CommitKnowledge::Absent),
        Reply::Unmounted(token, CommitKnowledge::Unknown),
        Reply::UnmountPending(token, CommitKnowledge::Absent),
        Reply::Revoked(token, 1),
        Reply::Drained(token),
        Reply::Ready(Box::new(ready(token))),
        Reply::Located(status(token, binding)),
        Reply::ForceUnmounted(Box::new(ForceUnmounted {
            token,
            abort: AbortDisposition::Written,
            commit: CommitKnowledge::Absent,
            cleanup: ForcedCleanup::Held,
        })),
        Reply::Refused(ControlRefusal {
            code: ControlCode::Busy,
            phase: "unmount:still_mounted".into(),
            moved: None,
            published: None,
            detail: "held".into(),
        }),
        Reply::Observed {
            reply: Box::new(Reply::SessionEnded),
            telemetry: SdkValue::Null,
        },
    ]
}

#[test]
fn the_unmount_terminal_replies_are_a_fixed_list() {
    let terminals = [
        Reply::Unmounted(token(), CommitKnowledge::Absent),
        Reply::Unmounted(token(), CommitKnowledge::Unknown),
        Reply::UnmountPending(token(), CommitKnowledge::Absent),
        forced(ForcedCleanup::Gone),
        Reply::Refused(ControlRefusal {
            code: ControlCode::Busy,
            phase: "unmount:still_mounted".into(),
            moved: None,
            published: None,
            detail: "held".into(),
        }),
    ];
    let mut names = Vec::new();
    for reply in terminals {
        // Each terminal survives the wire exactly and keeps its class.
        let bytes = Answer {
            id: 3,
            reply: reply.clone(),
        }
        .encode()
        .unwrap();
        let decoded = Answer::decode(&bytes).unwrap().reply;
        assert_eq!(decoded, reply);
        names.push(unmount_terminal(&decoded).expect("terminal"));
    }
    assert_eq!(
        names,
        [
            "Unmounted",
            "UnmountedWithCommit",
            "UnmountPending",
            "ForceUnmounted",
            "Refused"
        ]
    );
    let mut terminals = Vec::new();
    let mut others = 0;
    for reply in every_reply() {
        match unmount_terminal(&reply) {
            Some(name) => terminals.push(name),
            None => others += 1,
        }
    }
    assert_eq!(
        terminals,
        [
            "Unmounted",
            "UnmountedWithCommit",
            "UnmountPending",
            "ForceUnmounted",
            "Refused"
        ]
    );
    assert_eq!(others, 16);
}

#[test]
fn forced_cleanup_is_held_gone_or_unobserved_with_no_gap() {
    let states = [
        ForcedCleanup::Held,
        ForcedCleanup::Gone,
        ForcedCleanup::Unobserved,
    ];
    assert_eq!(states.map(cleanup_tag), [1, 2, 3]);
    for cleanup in states {
        let bytes = Answer {
            id: 4,
            reply: forced(cleanup),
        }
        .encode()
        .unwrap();
        assert_eq!(Answer::decode(&bytes).unwrap().reply, forced(cleanup));
    }
    // The cleanup byte ends the record. Only the three live tags decode,
    // numbered without a gap since #469; every other byte is refused.
    let base = Answer {
        id: 4,
        reply: forced(ForcedCleanup::Held),
    }
    .encode()
    .unwrap();
    let mut accepted = Vec::new();
    for tag in 0u8..=255 {
        let mut bytes = base.clone();
        *bytes.last_mut().unwrap() = tag;
        match Answer::decode(&bytes) {
            Ok(answer) => {
                let cleanup = match tag {
                    1 => ForcedCleanup::Held,
                    2 => ForcedCleanup::Gone,
                    3 => ForcedCleanup::Unobserved,
                    other => panic!("unexpected forced cleanup tag {other}"),
                };
                assert_eq!(answer.reply, forced(cleanup), "{tag}");
                accepted.push(tag);
            }
            Err(error) => assert_eq!(error.0, "forced cleanup", "{tag}"),
        }
    }
    assert_eq!(accepted, [1, 2, 3]);
}
