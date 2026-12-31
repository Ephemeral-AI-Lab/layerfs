//! Fixed lists (#469): the replies that end an unmount and the forced cleanup
//! states. The matches below name every variant, so a new reply or state
//! fails to compile here until this list is changed on purpose.
use layerfs_history::WorkspaceId;
use layerfs_protocol::daemon::*;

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
        | Reply::Committed { .. }
        | Reply::Sdk(_)
        | Reply::SdkRefused(_)
        | Reply::Conflict(_)
        | Reply::Status(_)
        | Reply::Revoked(_, _)
        | Reply::Drained(_)
        | Reply::Ready(_)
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

fn forced(cleanup: ForcedCleanup) -> Reply {
    Reply::ForceUnmounted(Box::new(ForceUnmounted {
        token: token(),
        abort: AbortDisposition::Written,
        commit: CommitKnowledge::Absent,
        cleanup,
    }))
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
}

#[test]
fn forced_cleanup_is_held_gone_or_unobserved_with_no_gap() {
    let states = [
        ForcedCleanup::Held,
        ForcedCleanup::Gone,
        ForcedCleanup::Unobserved,
    ];
    assert_eq!(states.map(cleanup_tag), [1, 2, 3]);
    // Only the three listed tags decode. Encoding must put each tag back.
    let mut bytes = Answer {
        id: 4,
        reply: forced(ForcedCleanup::Held),
    }
    .encode()
    .unwrap();
    for tag in 0u8..=255 {
        *bytes.last_mut().unwrap() = tag;
        let decoded = Answer::decode(&bytes);
        if let Some(cleanup) = states.into_iter().find(|state| cleanup_tag(*state) == tag) {
            let answer = decoded.unwrap();
            assert_eq!(answer.reply, forced(cleanup));
            assert_eq!(answer.encode().unwrap(), bytes);
        } else {
            assert_eq!(decoded.unwrap_err().0, "forced cleanup", "{tag}");
        }
    }
}
