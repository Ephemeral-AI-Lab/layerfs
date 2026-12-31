//! `workspace.mount`, `workspace.commit` and `workspace.status` long forms
//! name the Branch's head as `branch get` does: a fresh fork has no Commit
//! yet, so the mount's `commit`, its first Commit's `parent` and a status's
//! `commit` and `branch_head` are the Layer the Branch was forked at, not
//! null (RF re-check N-B for status).
use layerfs_protocol::sdk::SdkValue;
use layerfs_workspace::answers;
use layerfs_workspace::route::send::Mounted;

const LAYER: &str = "02aa";
const COMMIT: &str = "01bb";

fn mount(base: SdkValue) -> SdkValue {
    let answer = SdkValue::map([
        ("kind", SdkValue::text("Mounted")),
        ("path", SdkValue::text("/w/1")),
        ("workspace", SdkValue::text("ff")),
        ("namespace", SdkValue::Int(1)),
        ("branch", SdkValue::text("agent")),
        ("base", base),
        ("baseLayer", SdkValue::text(LAYER)),
        ("root", SdkValue::text("cc")),
    ]);
    answers::mounted(&Mounted {
        ws: "box:agent".to_owned(),
        answer,
    })
}

#[test]
fn a_mount_names_the_head_commit_else_the_fork_layer() {
    assert_eq!(mount(SdkValue::Null).get_text("commit"), Some(LAYER));
    assert_eq!(
        mount(SdkValue::text(COMMIT)).get_text("commit"),
        Some(COMMIT)
    );
}

fn commit(parent: SdkValue) -> SdkValue {
    let made = SdkValue::map([
        ("id", SdkValue::text("01dd")),
        ("parent", parent),
        ("base", SdkValue::text(LAYER)),
        ("root", SdkValue::text("cc")),
        ("message", SdkValue::Null),
        ("time", SdkValue::Int(0)),
    ]);
    answers::committed(&SdkValue::map([
        ("kind", SdkValue::text("Committed")),
        ("head", SdkValue::text("01dd")),
        ("commit", made),
        ("displacedHead", SdkValue::Null),
        ("merged", SdkValue::Null),
        ("lww", SdkValue::List(Vec::new())),
        ("lwwTruncated", SdkValue::Bool(false)),
    ]))
}

#[test]
fn a_commit_names_its_parent_commit_else_the_fork_layer() {
    assert_eq!(commit(SdkValue::Null).get_text("parent"), Some(LAYER));
    assert_eq!(
        commit(SdkValue::text(COMMIT)).get_text("parent"),
        Some(COMMIT)
    );
    // no Commit made: nothing it follows
    let unchanged = answers::committed(&SdkValue::map([
        ("kind", SdkValue::text("UpToDate")),
        ("head", SdkValue::text(COMMIT)),
        ("root", SdkValue::text("cc")),
        ("merged", SdkValue::Null),
        ("lww", SdkValue::List(Vec::new())),
        ("lwwTruncated", SdkValue::Bool(false)),
    ]));
    assert_eq!(unchanged.get("parent"), Some(&SdkValue::Null));
    assert_eq!(unchanged.get_text("commit"), Some(COMMIT));
}

/// An unchanged fresh fork has no head Commit: its Commit answers the
/// Layer the Branch was forked at as `commit` (RF follow-up N-H).
#[test]
fn an_unchanged_fresh_fork_names_its_fork_layer() {
    let unchanged = answers::committed(&SdkValue::map([
        ("kind", SdkValue::text("UpToDate")),
        ("head", SdkValue::Null),
        ("root", SdkValue::text("cc")),
        ("merged", SdkValue::Null),
        ("lww", SdkValue::List(Vec::new())),
        ("lwwTruncated", SdkValue::Bool(false)),
        ("baseLayer", SdkValue::text(LAYER)),
    ]));
    assert_eq!(unchanged.get_text("commit"), Some(LAYER));
    assert_eq!(unchanged.get("unchanged"), Some(&SdkValue::Bool(true)));
}

fn status(base: SdkValue, head: SdkValue, moved: SdkValue) -> SdkValue {
    answers::status(
        &SdkValue::map([
            ("base", base),
            ("baseLayer", SdkValue::text(LAYER)),
            ("branchHead", head),
            ("headMovedSinceMount", moved),
            ("activity", SdkValue::text("Idle")),
            ("changes", SdkValue::List(Vec::new())),
        ]),
        "box:agent",
    )
}

#[test]
fn a_status_names_the_head_commit_else_the_fork_layer() {
    let fresh = status(SdkValue::Null, SdkValue::Null, SdkValue::Bool(false));
    assert_eq!(fresh.get_text("commit"), Some(LAYER));
    assert_eq!(fresh.get_text("branch_head"), Some(LAYER));
    let committed = SdkValue::text(COMMIT);
    let moved = status(SdkValue::Null, committed.clone(), SdkValue::Bool(true));
    assert_eq!(moved.get_text("commit"), Some(LAYER));
    assert_eq!(moved.get_text("branch_head"), Some(COMMIT));
    let at = status(committed.clone(), committed, SdkValue::Bool(false));
    assert_eq!(at.get_text("commit"), Some(COMMIT));
    assert_eq!(at.get_text("branch_head"), Some(COMMIT));
    // the head could not be read: no head is named
    let unread = status(SdkValue::Null, SdkValue::Null, SdkValue::Null);
    assert_eq!(unread.get("branch_head"), Some(&SdkValue::Null));
}

/// A status's long form says whether the Workspace was mounted with the
/// kernel's writeback cache, false when the daemon's answer does not say,
/// and a refused drain's message, else null.
#[test]
fn a_status_says_whether_the_workspace_has_the_writeback_cache() {
    let plain = status(SdkValue::Null, SdkValue::Null, SdkValue::Bool(false));
    assert_eq!(plain.get("writeback"), Some(&SdkValue::Bool(false)));
    assert_eq!(plain.get("drain"), Some(&SdkValue::Null));
    let cached = answers::status(
        &SdkValue::map([
            ("baseLayer", SdkValue::text(LAYER)),
            ("activity", SdkValue::text("Idle")),
            ("writeback", SdkValue::Bool(true)),
            ("drain", SdkValue::text("/db.sqlite was renamed")),
        ]),
        "box:agent",
    );
    assert_eq!(cached.get("writeback"), Some(&SdkValue::Bool(true)));
    assert_eq!(cached.get_text("drain"), Some("/db.sqlite was renamed"));
}

/// A broken Workspace (a failed kernel request stopped its mount, #1426, or
/// its overlay failed, #469) is broken `failed` whatever its `activity`,
/// fixed by a discarding, forced unmount. An answer that does not say
/// `broken` reads as before.
#[test]
fn a_broken_workspace_is_broken_failed_whatever_the_activity() {
    let daemon = |activity: &str, broken: SdkValue| {
        answers::status(
            &SdkValue::map([
                ("baseLayer", SdkValue::text(LAYER)),
                ("activity", SdkValue::text(activity)),
                ("broken", broken),
            ]),
            "box:agent",
        )
    };
    for activity in [
        "Idle",
        "Attaching",
        "Committing",
        "Closing",
        "LocalFailure",
        "Uncertain",
    ] {
        let answer = daemon(activity, SdkValue::Bool(true));
        assert_eq!(answer.get_text("state"), Some("broken"), "{activity}");
        assert_eq!(answer.get_text("reason"), Some("failed"), "{activity}");
        assert_eq!(
            answer.get_text("fix"),
            Some("layerfs workspace unmount box:agent"),
            "{activity}"
        );
    }

    assert_eq!(
        daemon("Closing", SdkValue::Bool(false)).get_text("state"),
        Some("busy")
    );
    assert_eq!(
        daemon("Idle", SdkValue::Bool(false)).get_text("state"),
        Some("ready")
    );
    for (activity, reason) in [("Uncertain", "unresolved"), ("LocalFailure", "failed")] {
        let serving = daemon(activity, SdkValue::Bool(false));
        assert_eq!(serving.get_text("state"), Some("broken"), "{activity}");
        assert_eq!(serving.get_text("reason"), Some(reason), "{activity}");
        assert_eq!(
            serving.get_text("fix"),
            Some("layerfs workspace unmount box:agent"),
            "{activity}"
        );
    }
    let older = status(SdkValue::Null, SdkValue::Null, SdkValue::Bool(false));
    assert_eq!(older.get_text("state"), Some("ready"));
    assert_eq!(older.get("fix"), Some(&SdkValue::Null));
}

/// `workspace commit --expected` compares with the head `branch get`
/// answers (RC-A F2): the listed Branch's `commit`, which is the Layer it
/// was forked at while it has no Commit of its own, and only for the
/// Branch the Workspace is bound to.
#[test]
fn expected_reads_the_head_branch_get_answers() {
    use layerfs_history::BranchId;
    use layerfs_workspace::machine::serve::listed_head;
    let mut bytes = [7; layerfs_history::identity::BRANCH_BYTES];
    bytes[0] = layerfs_history::identity::BRANCH_TAG;
    let id = BranchId::from_slice(&bytes).unwrap();
    let hex = layerfs_protocol::sdk::hex(id.as_slice());
    let listed = |id: &str| {
        let item = SdkValue::map([
            ("branch", SdkValue::text("w3")),
            ("commit", SdkValue::text(LAYER)),
            ("id", SdkValue::text(id)),
            ("head", SdkValue::Null),
        ]);
        SdkValue::map([("items", SdkValue::List(vec![item]))])
    };
    assert_eq!(listed_head(&listed(&hex), id).as_deref(), Some(LAYER));
    assert_eq!(listed_head(&listed("other"), id), None);
    let none = SdkValue::map([("items", SdkValue::List(Vec::new()))]);
    assert_eq!(listed_head(&none, id), None);
}

#[test]
fn status_shows_only_the_first_twenty_but_counts_the_whole_read() {
    let changes = SdkValue::List((0..90).map(SdkValue::Int).collect());
    let answer = SdkValue::map([("changes", changes)]);
    let status = answers::status(&answer, "box:agent");
    let first = SdkValue::List((0..20).map(SdkValue::Int).collect());
    assert_eq!(status.get("changes"), Some(&first));
    assert_eq!(status.get_int("changes_count"), Some(90));
}

/// While a Commit runs the overlay read finds nothing and says `partial`: the
/// status says so too, and gives no number, never "0".
#[test]
fn a_status_during_a_commit_never_counts_zero() {
    let status = answers::status(
        &SdkValue::map([
            ("activity", SdkValue::text("Committing")),
            ("changes", SdkValue::List(Vec::new())),
            ("partial", SdkValue::Bool(true)),
        ]),
        "box:agent",
    );
    assert_eq!(status.get("changes"), Some(&SdkValue::List(Vec::new())));
    assert_eq!(status.get("partial"), Some(&SdkValue::Bool(true)));
    assert_eq!(status.get("changes_count"), Some(&SdkValue::Null));
}

/// A refused writeback attach whose bind the daemon kept (`released:
/// false`) names the Workspace and a fix that ends it; one it released is
/// answered as it came.
#[test]
fn a_kept_bind_after_a_refused_writeback_attach_names_the_workspace() {
    use layerfs_protocol::sdk::SdkRefusal;
    use layerfs_workspace::machine::serve::still_bound;
    let bound = layerfs_sandbox::BoundWorkspace {
        token: layerfs_protocol::daemon::WorkspaceToken {
            workspace: layerfs_history::WorkspaceId::from_authority([0xab; 32]).unwrap(),
            namespace: 4,
        },
        binding: {
            use layerfs_history::*;
            let root = layerfs_content::ObjectId::for_bytes(b"root");
            BranchSnapshot {
                branch: BranchRecord {
                    forked_from: None,
                    id: BranchId::from_authority([1; 16]),
                    stack: LayerStackId::from_authority([2; 16]),
                    name: HistoryName::new("agent").unwrap(),
                    base_layer: LayerId::from_bytes([0x32; 33]).unwrap(),
                    head_commit: None,
                },
                head_root: Some(root),
                base_root: root,
                effective_root: root,
                scope: layerfs_content::ObjectId::for_bytes(b"scope"),
                profile: layerfs_content::filesystem::profile_id(),
            }
        },
    };
    let refused = |released: bool| SdkRefusal {
        code: "Unsupported".to_owned(),
        message: "the NFS route serves no writeback cache".to_owned(),
        detail: SdkValue::map([
            ("phase", SdkValue::text("attach:writeback")),
            ("released", SdkValue::Bool(released)),
        ]),
    };
    let released = still_bound(refused(true), "box", &bound);
    assert_eq!(released, refused(true));
    let kept = still_bound(refused(false), "box", &bound);
    assert_eq!(kept.code, "Unsupported");
    assert!(kept.message.contains("release failed"));
    let id = "ab".repeat(32);
    assert!(
        kept.message
            .contains(&format!("Workspace {id} stays bound in Sandbox box")),
        "{kept:?}"
    );
    let next = kept.detail.get("next").expect("next");
    assert_eq!(next.get_text("workspace"), Some(id.as_str()));
    assert_eq!(
        kept.detail.get_text("fix"),
        Some("layerfs sandbox remove box --force")
    );
    // the host environment is never removed: its refusal names no such fix
    // and says its daemon releases the Workspace only when it exits
    let host = still_bound(refused(false), "host", &bound);
    assert!(host.message.contains("release failed"));
    assert_eq!(host.detail.get_text("fix"), None, "{host:?}");
    assert!(
        host.message.contains("stays bound in the host environment")
            && host
                .detail
                .get("next")
                .and_then(|next| next.get_text("workspace"))
                == Some(id.as_str()),
        "{host:?}"
    );
}

fn refused_commit(
    markers: bool,
    conflicts: Vec<(&str, layerfs_content::merge::ConflictKind, usize)>,
) -> layerfs_protocol::sdk::SdkRefusal {
    use layerfs_content::merge::{Conflict, Hunk};
    let conflicts: Vec<_> = (conflicts.into_iter())
        .map(|(path, kind, hunks)| Conflict {
            path: path.to_owned(),
            kind,
            hunks: (0..hunks)
                .map(|line| Hunk {
                    line: line + 1,
                    ours: vec!["ours".to_owned()],
                    theirs: vec!["theirs".to_owned()],
                })
                .collect(),
        })
        .collect();
    let (conflict_count, markers_written) =
        layerfs_protocol::daemon::ConflictReport::totals(&conflicts);
    let report = layerfs_protocol::daemon::ConflictReport {
        head: None,
        base: None,
        markers,
        conflict_count,
        markers_written,
        conflicts,
        lww: Vec::new(),
        written: vec!["/package.json".to_owned()],
        truncated: false,
    };
    let reply = layerfs_sandbox::route::daemon::workspace::CommitReply::Conflict(Box::new(report));
    layerfs_workspace::machine::values::commit(&reply).unwrap_err()
}

/// A refused Commit's message agrees with its detail (shop run 2026-12-11:
/// "markers are written" beside `markers: false`). A merge that conflicted
/// says it is in the Workspace now, how many files carry markers, and both
/// ways on; `merged` and `markers_written` say the same in fields, and
/// `markers` stays true only for marker blocks an earlier merge left.
#[test]
fn a_refused_commit_says_what_the_workspace_holds_and_agrees_with_its_detail() {
    use layerfs_content::merge::ConflictKind::{Binary, Content};
    let merged = refused_commit(
        false,
        vec![
            ("/package-lock.json", Content, 2),
            ("/package.json", Content, 1),
        ],
    );
    assert_eq!(merged.code, "Conflict");
    assert_eq!(
        merged.message,
        "the head moved and 2 file(s) conflict with this Workspace; nothing was committed. \
         The Workspace now holds the merge with the new head (commit): the head's changes, and \
         conflict markers in 2 of them. Fix those files and commit again, or unmount and create a fresh Workspace at the head to redo the change there"
    );
    assert!(!merged.message.contains("markers are written"));
    assert_eq!(merged.detail.get("markers"), Some(&SdkValue::Bool(false)));
    assert_eq!(merged.detail.get("merged"), Some(&SdkValue::Bool(true)));
    assert_eq!(merged.detail.get_int("markersWritten"), Some(2));

    let mixed = refused_commit(
        false,
        vec![("/a.txt", Content, 1), ("/logo.png", Binary, 0)],
    );
    assert!(
        mixed
            .message
            .contains("conflict markers in 1 of them; 1 keep one side's version."),
        "{}",
        mixed.message
    );
    assert_eq!(mixed.detail.get_int("markersWritten"), Some(1));
    let binary = refused_commit(false, vec![("/logo.png", Binary, 0)]);
    assert!(
        binary
            .message
            .contains("no conflict markers: 1 of them keep one side's version."),
        "{}",
        binary.message
    );
    assert_eq!(binary.detail.get_int("markersWritten"), Some(0));

    let left = refused_commit(
        true,
        vec![("/a.txt", layerfs_content::merge::ConflictKind::Markers, 0)],
    );
    assert_eq!(
        left.message,
        "1 file(s) still contain conflict markers from an earlier merge; nothing was committed. \
         Remove every marker block and commit again, or unmount and create a fresh Workspace \
         at the head to redo the change there"
    );
    assert_eq!(left.detail.get("markers"), Some(&SdkValue::Bool(true)));
    assert_eq!(left.detail.get("merged"), Some(&SdkValue::Bool(false)));
    assert_eq!(left.detail.get_int("markersWritten"), Some(0));
}

#[test]
fn unmount_preserves_an_unknown_commit_with_or_without_kernel_facts() {
    use layerfs_protocol::daemon::{
        AbortDisposition, CommitKnowledge, ForceUnmounted, ForcedCleanup, WorkspaceToken,
    };
    use layerfs_sandbox::Unmounted;
    use layerfs_workspace::machine::values::unmounted;
    for result in [
        Unmounted::ClosedWithCommit(CommitKnowledge::Unknown),
        Unmounted::Forced(Box::new(ForceUnmounted {
            token: WorkspaceToken {
                workspace: layerfs_history::WorkspaceId::from_authority([7; 32]).unwrap(),
                namespace: 1,
            },
            abort: AbortDisposition::Written,
            commit: CommitKnowledge::Unknown,
            cleanup: ForcedCleanup::Gone,
        })),
    ] {
        let answer = answers::unmounted(&unmounted(&result));
        assert_eq!(answer.get_text("commit"), Some("unknown"));
        assert_eq!(
            answer.get_text("warning"),
            Some("Uncommitted changes and command output are discarded. Commit outcome unknown. It may have landed.")
        );
    }
}

#[test]
fn folded_merge_preserves_the_head_and_warns_without_a_refusal() {
    use layerfs_history::{CommitId, CommitOutcome};
    use layerfs_protocol::daemon::MergedCommit;
    use layerfs_sandbox::route::daemon::workspace::CommitReply;
    let head = CommitId::from_bytes([0x12; 33]).unwrap();
    let outcome = Box::new(CommitOutcome::UpToDate {
        head: Some(head),
        root: layerfs_content::ObjectId::for_bytes(b"fold"),
    });
    let merged = Box::new(MergedCommit {
        lww_count: 0,
        from: None,
        head: Some(head),
        lww: Vec::new(),
    });
    let answer = |reply| {
        let raw = layerfs_workspace::machine::values::commit(&reply).unwrap();
        layerfs_workspace::answers::committed(&raw)
    };
    let normal = answer(CommitReply::Committed {
        outcome: outcome.clone(),
        merged: Some(merged.clone()),
        folded: false,
    });
    let folded = answer(CommitReply::Committed {
        outcome,
        merged: Some(merged),
        folded: true,
    });
    assert!(normal.get_text("warning").is_none());
    assert!(folded
        .get_text("warning")
        .unwrap()
        .contains("previous base"));
    assert!(folded.get_bool("merged"));
    assert_eq!(folded.get_text("commit"), normal.get_text("commit"));
    assert_eq!(
        folded.get_text("merged_from"),
        normal.get_text("merged_from")
    );
}

#[test]
fn status_keeps_local_warning_publication_and_folded_base() {
    let value = answers::status(
        &SdkValue::map([
            ("broken", SdkValue::Bool(true)),
            (
                "brokenCause",
                SdkValue::text("unpublished edits may be lost"),
            ),
            ("published", SdkValue::text("01234567")),
            ("pendingMerge", SdkValue::Bool(true)),
        ]),
        "box:agent",
    );
    assert_eq!(value.get_text("published"), Some("01234567"));
    assert_eq!(
        value.get_text("warning"),
        Some("unpublished edits may be lost")
    );
    assert!(value.get_bool("pending_merge"));
}

#[test]
fn logical_detach_reports_pending_cleanup_and_unknown_publication() {
    use layerfs_protocol::daemon::CommitKnowledge;
    use layerfs_sandbox::Unmounted;
    use layerfs_workspace::machine::values::unmounted;
    let raw = unmounted(&Unmounted::Pending(CommitKnowledge::Unknown));
    let answer = answers::unmounted(&raw);
    assert_eq!(answer.get_text("cleanup"), Some("held"));
    assert_eq!(answer.get_text("commit"), Some("unknown"));
    assert!(answer.get_text("warning").unwrap().contains("pending"));
    assert_eq!(answer.get("abort"), Some(&SdkValue::Null));
    assert_eq!(answer.get("detach"), Some(&SdkValue::Null));
}
