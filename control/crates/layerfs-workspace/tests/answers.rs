//! `workspace.mount`, `workspace.commit` and `workspace.status` long forms
//! name the Branch's head as `branch get` does: a fresh fork has no Commit
//! yet, so the mount's `commit`, its first Commit's `parent` and a status's
//! `commit` and `branch_head` are the Layer the Branch was forked at, not
//! null (RF re-check N-B for status).
use layerfs_protocol::sdk::SdkValue;
use layerfs_workspace::answers;
use layerfs_workspace::route::send::{unmount_fix, Mounted};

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
            Some("layerfs workspace unmount box:agent --discard --force"),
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
            Some("layerfs workspace unmount box:agent --force"),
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

fn change(path: &str, kind: &str) -> SdkValue {
    SdkValue::map([
        ("path", SdkValue::text(path)),
        ("change", SdkValue::text("added")),
        ("type", SdkValue::text(kind)),
    ])
}

fn dirty(entries: Vec<SdkValue>, partial: bool) -> SdkValue {
    dirty_refusal(entries, partial)
        .detail
        .get("next")
        .cloned()
        .unwrap()
}

fn dirty_refusal(entries: Vec<SdkValue>, partial: bool) -> layerfs_protocol::sdk::SdkRefusal {
    let refusal = layerfs_home::reply::outcome::refused("Dirty", "256 uncommitted change(s)");
    let read = SdkValue::map([
        ("entries", SdkValue::List(entries)),
        ("partial", SdkValue::Bool(partial)),
    ]);
    layerfs_workspace::machine::serve::dirty_fields(refusal, Some(&read))
}

/// A Dirty refusal's message counts the changes its fields list, not the
/// daemon's path list, which stops at 256.
#[test]
fn a_dirty_refusal_message_counts_what_it_lists() {
    let many = (0..218).map(|i| change(&format!("/{i}"), "file")).collect();
    let refusal = dirty_refusal(many, false);
    assert!(
        refusal.message.starts_with("218 uncommitted change(s)"),
        "{}",
        refusal.message
    );
    assert_eq!(
        refusal
            .detail
            .get("next")
            .and_then(|n| n.get_int("changes_count")),
        Some(218)
    );
    let refusal = dirty_refusal(vec![change("/a.txt", "file")], true);
    assert!(
        refusal
            .message
            .starts_with("1 or more uncommitted change(s)"),
        "{}",
        refusal.message
    );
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

/// While a Commit runs, the daemon's check omits what it captured and says
/// `truncated`, and the overlay read finds nothing and says `partial`, or
/// not when the Commit gave its changes back between the two. The refusal gives no number then, never "0", and "or more" beside the
/// changes made since.
#[test]
fn a_dirty_refusal_during_a_commit_never_counts_zero() {
    use layerfs_protocol::daemon::{DirtyReport, WorkspaceToken};
    use layerfs_workspace::machine::{serve::dirty_fields, values::unmounted};
    let report = |paths: &[&str]| {
        unmounted(&layerfs_sandbox::Unmounted::Dirty(Box::new(DirtyReport {
            token: WorkspaceToken {
                workspace: layerfs_history::WorkspaceId::from_authority([0xab; 32]).unwrap(),
                namespace: 4,
            },
            paths: paths.iter().map(|path| (*path).to_owned()).collect(),
            inodes: paths.len() as u64,
            entries: paths.len() as u64,
            pending_merge: false,
            truncated: true,
        })))
        .unwrap_err()
    };
    let read = |entries: Vec<SdkValue>, partial: bool| {
        SdkValue::map([
            ("entries", SdkValue::List(entries)),
            ("partial", SdkValue::Bool(partial)),
        ])
    };
    let unlisted = "uncommitted change(s) that could not be listed";
    let none = |partial| Some(read(Vec::new(), partial));
    for read in [none(true), none(false), None] {
        let refusal = dirty_fields(report(&[]), read.as_ref());
        assert!(refusal.message.starts_with(unlisted), "{}", refusal.message);
        let next = refusal.detail.get("next").unwrap();
        assert_eq!(next.get("changes"), Some(&SdkValue::List(Vec::new())));
        assert_eq!(next.get("changes_count"), None, "{next:?}");
    }
    let later = |partial| Some(read(vec![change("/later.txt", "file")], partial));
    for read in [later(true), later(false), None] {
        let refusal = dirty_fields(report(&["/later.txt"]), read.as_ref());
        assert!(
            refusal
                .message
                .starts_with("1 or more uncommitted change(s)"),
            "{}",
            refusal.message
        );
        let next = refusal.detail.get("next").unwrap();
        assert_eq!(next.get_int("changes_count"), Some(1));
    }
}

/// A Dirty refusal lists its changes as `workspace status`'s short form
/// does (RC-A F3 and NOTE): `type` left out for a file, and
/// `changes_count` only beside a list cut at its first 20.
#[test]
fn a_dirty_refusal_counts_only_a_cut_list_and_lists_as_status_does() {
    let next = dirty(vec![change("/a.txt", "file"), change("/d", "dir")], false);
    assert_eq!(next.get("changes_count"), None, "{next:?}");
    assert_eq!(
        next.get("changes"),
        Some(&SdkValue::List(vec![
            SdkValue::map([
                ("path", SdkValue::text("/a.txt")),
                ("change", SdkValue::text("added")),
            ]),
            change("/d", "dir"),
        ]))
    );
    assert_eq!(next.get("pending_merge"), Some(&SdkValue::Bool(false)));
    let many = (0..25).map(|i| change(&format!("/{i}"), "file")).collect();
    let next = dirty(many, false);
    let Some(SdkValue::List(shown)) = next.get("changes") else {
        panic!("{next:?}")
    };
    assert_eq!(shown.len(), 20);
    assert_eq!(next.get_int("changes_count"), Some(25));
    // a read that hit its bound is cut too
    let next = dirty(vec![change("/a.txt", "file")], true);
    assert_eq!(next.get_int("changes_count"), Some(1));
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

/// A refused unmount's `fix`: an unreported write-out failure names the
/// Commit that reports it and the discard that drops it; uncommitted changes
/// name the Commit (also over a fix the refusal brought); another refusal
/// has none.
#[test]
fn an_unreported_write_out_refusal_names_commit_and_discard() {
    use layerfs_protocol::sdk::SdkRefusal;
    let refused = |code: &str, phase: &str| SdkRefusal {
        code: code.to_owned(),
        message: "refused".to_owned(),
        detail: SdkValue::map([("phase", SdkValue::text(phase))]),
    };
    let unreported = unmount_fix(refused("Failed", "unmount:writeback"), "sb:w", false, true);
    assert_eq!(
        unreported.detail.get_text("fix"),
        Some(
            "layerfs workspace commit sb:w # reports it once; then unmount. \
             To drop it instead: layerfs workspace unmount sb:w --discard"
        )
    );
    assert_eq!(unreported.code, "Failed");
    assert_eq!(
        unreported.detail.get_text("phase"),
        Some("unmount:writeback")
    );
    let held = unmount_fix(refused("Failed", "unmount:flush"), "sb:w", false, true);
    assert_eq!(
        held.detail.get_text("fix"),
        Some(
            "layerfs workspace unmount sb:w # once no program writes there. If it is refused \
             again: layerfs workspace commit sb:w keeps the changes so far, then layerfs \
             workspace unmount sb:w --discard drops what was written after it"
        )
    );
    let dirty = unmount_fix(refused("Dirty", "unmount"), "sb:w", false, true);
    assert_eq!(
        dirty.detail.get_text("fix"),
        Some("layerfs workspace commit sb:w")
    );
    let drain = refused("Failed", "unmount:drain");
    assert_eq!(unmount_fix(drain.clone(), "sb:w", false, true), drain);
    // a live daemon's Dirty that brings a fix of its own gets the Commit of
    // the Workspace as called
    let live = layerfs_home::reply::outcome::with_fix(
        refused("Dirty", "unmount"),
        "layerfs workspace commit sb:/abs/w",
    );
    assert_eq!(
        unmount_fix(live, "sb:w", false, true)
            .detail
            .get_text("fix"),
        Some("layerfs workspace commit sb:w")
    );
}

/// A process that holds the mount (`Busy` at `unmount:kernel`). Over NFS
/// (macOS) the fix is the forced unmount, which drops uncommitted changes
/// with no `Dirty` check, so it always names `--discard --force` (after the
/// Commit that keeps the changes when the call did not discard) and the
/// message says so. Over FUSE a forced unmount cannot end the Workspace while
/// the holder lives, so the fix names no `--force`: commit, stop the holder,
/// then unmount. Another `Busy` (running commands, an unmount already
/// admitted) has none.
#[test]
fn a_held_mount_names_the_forced_unmount() {
    use layerfs_protocol::sdk::SdkRefusal;
    let refused = |code: &str, phase: &str| SdkRefusal {
        code: code.to_owned(),
        message: "client reported the mount busy; no terminal effect".to_owned(),
        detail: SdkValue::map([("phase", SdkValue::text(phase))]),
    };
    let held = refused("Busy", "unmount:kernel");
    let kept = unmount_fix(held.clone(), "host:my build", false, true);
    assert_eq!(
        kept.detail.get_text("fix"),
        Some(
            "layerfs workspace commit 'host:my build' && \
             layerfs workspace unmount 'host:my build' --discard --force"
        )
    );
    assert_eq!(
        (kept.code.as_str(), kept.detail.get_text("phase")),
        ("Busy", Some("unmount:kernel"))
    );
    assert_eq!(
        kept.message,
        format!(
            "{}; a forced unmount ends the Workspace, leaves the holding process running and \
             drops every uncommitted change, including any written after this refusal",
            held.message
        )
    );
    let discarded = unmount_fix(held.clone(), "host:build", true, true);
    assert_eq!(
        discarded.detail.get_text("fix"),
        Some("layerfs workspace unmount host:build --discard --force")
    );
    assert_eq!(discarded.message, kept.message);
    let admitted = refused("Busy", "unmount:admission");
    assert_eq!(
        unmount_fix(admitted.clone(), "host:build", true, true),
        admitted
    );
    let failed = refused("Failed", "unmount:kernel");
    assert_eq!(
        unmount_fix(failed.clone(), "host:build", false, true),
        failed
    );
}

/// The same refusal over FUSE: the kernel refuses a forced detach while the
/// holder lives, and a forced attempt without an abort control keeps the
/// Workspace retained, so no fix names `--force`.
#[test]
fn a_held_fuse_mount_names_no_forced_unmount() {
    use layerfs_protocol::sdk::SdkRefusal;
    let held = SdkRefusal {
        code: "Busy".to_owned(),
        message: "kernel reported the mount busy; no terminal effect".to_owned(),
        detail: SdkValue::map([("phase", SdkValue::text("unmount:kernel"))]),
    };
    let kept = unmount_fix(held.clone(), "box:w", false, false);
    assert_eq!(
        kept.detail.get_text("fix"),
        Some(
            "layerfs workspace commit box:w # keeps the changes; once that process has \
             stopped: layerfs workspace unmount box:w"
        )
    );
    assert_eq!(
        kept.message,
        format!(
            "{}; stop the process that holds the mount (an open file, a shell in its folder), \
             then unmount again: a forced unmount cannot end the Workspace while it runs",
            held.message
        )
    );
    let discarded = unmount_fix(held, "box:w", true, false);
    assert_eq!(
        discarded.detail.get_text("fix"),
        Some("layerfs workspace unmount box:w --discard # once that process has stopped")
    );
    assert_eq!(discarded.message, kept.message);
    for refusal in [&kept, &discarded] {
        assert!(!refusal.detail.get_text("fix").unwrap().contains("--force"));
    }
}

fn refused_commit(
    markers: bool,
    conflicts: Vec<(&str, layerfs_content::merge::ConflictKind, usize)>,
) -> layerfs_protocol::sdk::SdkRefusal {
    use layerfs_content::merge::{Conflict, Hunk};
    let conflicts = (conflicts.into_iter())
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
    let report = layerfs_protocol::daemon::ConflictReport {
        head: None,
        base: None,
        markers,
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
         conflict markers in 2 of them. Fix those files and commit again, or unmount with \
         --discard and mount again at the head to redo the change there"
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
         Remove every marker block and commit again, or unmount with --discard and mount again \
         at the head to redo the change there"
    );
    assert_eq!(left.detail.get("markers"), Some(&SdkValue::Bool(true)));
    assert_eq!(left.detail.get("merged"), Some(&SdkValue::Bool(false)));
    assert_eq!(left.detail.get_int("markersWritten"), Some(0));
}

#[test]
fn unmount_preserves_an_unknown_commit_with_or_without_kernel_facts() {
    use layerfs_protocol::daemon::{
        AbortDisposition, CommitKnowledge, DetachDisposition, ForcedCleanup, ForcedFacts,
        ForcedOutcome, MountWork,
    };
    use layerfs_sandbox::Unmounted;
    use layerfs_workspace::machine::values::unmounted;
    for result in [
        Unmounted::ClosedWithCommit(CommitKnowledge::Unknown),
        Unmounted::Forced(Box::new(ForcedOutcome {
            facts: ForcedFacts {
                abort: AbortDisposition::Written,
                detach: DetachDisposition::Detached,
                commit: CommitKnowledge::Unknown,
                fenced: 0,
            },
            work: MountWork::default(),
            cleanup: ForcedCleanup::Gone,
        })),
    ] {
        let answer = answers::unmounted(&unmounted(&result).unwrap());
        assert_eq!(answer.get_text("commit"), Some("unknown"));
        assert_eq!(
            answer.get_text("warning"),
            Some("Commit outcome unknown. It may have landed.")
        );
    }
}
