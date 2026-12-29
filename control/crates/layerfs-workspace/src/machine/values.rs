//! Workspace control answers as the JavaScript SDK shows them.
//!
//! Commit, status and unmount keep their typed control records on the wire;
//! these functions give them the same value shapes the SDK channel uses, and
//! turn a Commit conflict and a Dirty unmount into refusals with stable
//! codes. A daemon control refusal is the Sandbox's
//! (`layerfs_sandbox::route::daemon::refusal`).
use layerfs_history::{CommitId, CommitOutcome};
use layerfs_protocol::daemon::{CommitKnowledge, ConflictReport, ForcedOutcome, WorkspaceStatus};
use layerfs_protocol::sdk::{
    commit_value, conflicts, conflicts_truncated, hex, lww, lww_truncated,
};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_sandbox::route::daemon::workspace::{CommitReply, MountedWorkspace, Unmounted};

fn head(id: Option<CommitId>) -> SdkValue {
    SdkValue::opt_text(id.map(|id| hex(id.as_slice())))
}

/// A mounted Workspace: its path and binding.
pub fn mounted(workspace: &MountedWorkspace, branch: &str) -> SdkValue {
    let binding = &workspace.bound.binding;
    SdkValue::map([
        ("kind", SdkValue::text("Mounted")),
        ("path", SdkValue::text(workspace.ready.directory.as_str())),
        (
            "workspace",
            SdkValue::text(hex(&workspace.bound.token.workspace.to_bytes())),
        ),
        ("namespace", SdkValue::Int(workspace.bound.token.namespace)),
        ("branch", SdkValue::text(branch)),
        ("base", head(binding.branch.head_commit)),
        (
            "baseLayer",
            SdkValue::text(hex(binding.branch.base_layer.as_slice())),
        ),
        (
            "root",
            SdkValue::text(hex(binding.effective_root.as_bytes())),
        ),
    ])
}

/// `sandbox.status`: base, the Branch head now, whether it moved, the
/// uncaptured change counts, whether the kernel profile its Ready
/// receipt names has the writeback cache, and whether a failed kernel
/// request stopped a FUSE mount. Status itself reads no Store;
/// `current_head` is the head the caller read separately (`None` when that
/// read failed).
pub fn status(status: &WorkspaceStatus, current_head: Option<Option<CommitId>>) -> SdkValue {
    let binding = &status.binding;
    let kernel = status.kernel.as_ref();
    let ready = kernel.and_then(|kernel| kernel.ready.as_ref());
    let writeback = ready.is_some_and(|ready| ready.receipt.writeback());
    SdkValue::map([
        ("kind", SdkValue::text("ok")),
        ("base", head(binding.branch.head_commit)),
        (
            "baseLayer",
            SdkValue::text(hex(binding.branch.base_layer.as_slice())),
        ),
        ("branchHead", current_head.map_or(SdkValue::Null, head)),
        (
            "headMovedSinceMount",
            current_head.map_or(SdkValue::Null, |current| {
                SdkValue::Bool(current != binding.branch.head_commit)
            }),
        ),
        ("activity", SdkValue::text(format!("{:?}", status.activity))),
        ("broken", SdkValue::Bool(status.broken.is_some())),
        ("brokenCause", SdkValue::opt_text(status.broken.clone())),
        (
            "published",
            match &status.published {
                Some(CommitOutcome::Committed { record, .. }) => head(Some(record.id)),
                _ => SdkValue::Null,
            },
        ),
        ("writeback", SdkValue::Bool(writeback)),
        (
            "overlay",
            status.local.as_ref().map_or(SdkValue::Null, |local| {
                SdkValue::map([
                    ("inodes", SdkValue::Int(local.dirty_inodes as i64)),
                    (
                        "entries",
                        SdkValue::Int(local.dirty_directory_entries as i64),
                    ),
                    (
                        "pendingMerge",
                        SdkValue::Bool(local.base_root != *binding.effective_root.as_bytes()),
                    ),
                ])
            }),
        ),
    ])
}

fn outcome(
    outcome: &CommitOutcome,
    merged: SdkValue,
    lww_value: SdkValue,
    lww_omitted: bool,
) -> SdkValue {
    match outcome {
        CommitOutcome::Committed { record, displaced } => SdkValue::map([
            ("kind", SdkValue::text("Committed")),
            ("head", SdkValue::text(hex(record.id.as_slice()))),
            ("commit", commit_value(record, None)),
            ("displacedHead", head(*displaced)),
            ("merged", merged),
            ("lww", lww_value),
            ("lwwTruncated", SdkValue::Bool(lww_omitted)),
        ]),
        CommitOutcome::UpToDate { head: at, root } => SdkValue::map([
            ("kind", SdkValue::text("UpToDate")),
            ("head", head(*at)),
            ("root", SdkValue::text(hex(root.as_bytes()))),
            ("merged", merged),
            ("lww", lww_value),
            ("lwwTruncated", SdkValue::Bool(lww_omitted)),
        ]),
    }
}

/// `sandbox.commit`: Committed or UpToDate, with `merged` when the head had
/// moved; a conflict is the `Conflict` refusal.
pub fn commit(reply: &CommitReply) -> Result<SdkValue, SdkRefusal> {
    let value = match reply {
        CommitReply::Committed(done) | CommitReply::Folded(done) => Ok(outcome(
            done,
            SdkValue::Null,
            SdkValue::List(Vec::new()),
            false,
        )),
        CommitReply::Merged(done) | CommitReply::MergeFolded(done) => Ok(outcome(
            &done.outcome,
            SdkValue::map([("from", head(done.from)), ("head", head(done.head))]),
            lww(&done.lww),
            lww_truncated(&done.lww),
        )),
        CommitReply::Conflict(report) => Err(SdkRefusal {
            code: "Conflict".to_owned(),
            message: conflict_message(report),
            detail: SdkValue::map([
                ("head", head(report.head)),
                ("base", head(report.base)),
                // true: refused for marker blocks an earlier merge left (no
                // merge ran); false: this Commit merged the moved head
                ("markers", SdkValue::Bool(report.markers)),
                ("merged", SdkValue::Bool(!report.markers)),
                (
                    "markersWritten",
                    SdkValue::Int(if report.markers {
                        0
                    } else {
                        marked(report) as i64
                    }),
                ),
                ("conflicts", conflicts(&report.conflicts)),
                ("lww", lww(&report.lww)),
                (
                    "conflictsTruncated",
                    SdkValue::Bool(report.truncated || conflicts_truncated(&report.conflicts)),
                ),
                (
                    "lwwTruncated",
                    SdkValue::Bool(report.truncated || lww_truncated(&report.lww)),
                ),
                (
                    "written",
                    SdkValue::List(report.written.iter().map(SdkValue::text).collect()),
                ),
                ("truncated", SdkValue::Bool(report.truncated)),
                // what the call answers flat beside the code (call surface
                // 2.0): the head, the first 20 conflicting paths, and their
                // count only when the list was cut
                ("next", {
                    let paths = (report.conflicts.iter())
                        .map(|conflict| SdkValue::text(&conflict.path))
                        .collect();
                    let total = report.conflicts.len();
                    let (conflicts, count) =
                        layerfs_home::reply::values::shown(paths, total, false);
                    let mut next = vec![("commit", head(report.head)), ("conflicts", conflicts)];
                    if count != SdkValue::Null {
                        next.push(("conflicts_count", count));
                    }
                    SdkValue::Map(next.into_iter().map(|(k, v)| (k.to_owned(), v)).collect())
                }),
            ]),
        }),
    }?;
    Ok(match reply {
        CommitReply::Folded(_) | CommitReply::MergeFolded(_) => layerfs_home::disk::with_field(
            value,
            "warning",
            SdkValue::text("The Workspace kept its previous base and local edits. Check the Branch for the current view."),
        ),
        _ => value,
    })
}

/// The conflicts of `report` the merge wrote marker blocks into: a text
/// file both sides changed or added, and the kept side of a text file one
/// side deleted (its hunk is the whole file). A binary, too-large, type or
/// mode conflict keeps one side's entry unmarked.
fn marked(report: &ConflictReport) -> usize {
    (report.conflicts.iter())
        .filter(|conflict| match conflict.kind.as_str() {
            "content" | "add/add" => true,
            "modify/delete" | "delete/modify" => !conflict.hunks.is_empty(),
            _ => false,
        })
        .count()
}

/// The message of a refused Commit: what is in the Workspace now and the
/// two ways on. A merge that conflicted is installed in the Workspace,
/// which then follows the new head; nothing is published either way.
pub fn conflict_message(report: &ConflictReport) -> String {
    let count = report.conflicts.len();
    let redo = "or unmount and create a fresh Workspace at the head to redo the change there";
    if report.markers {
        return format!(
            "{count} file(s) still contain conflict markers from an earlier merge; nothing was \
             committed. Remove every marker block and commit again, {redo}"
        );
    }
    let marked = marked(report);
    let unmarked = count - marked;
    let held = match (marked, unmarked) {
        (marked, 0) => format!("conflict markers in {marked} of them"),
        (0, unmarked) => format!("no conflict markers: {unmarked} of them keep one side's version"),
        (marked, unmarked) => {
            format!("conflict markers in {marked} of them; {unmarked} keep one side's version")
        }
    };
    format!(
        "the head moved and {count} file(s) conflict with this Workspace; nothing was committed. \
         The Workspace now holds the merge with the new head (commit): the head's changes, and \
         {held}. Fix those files and commit again, {redo}"
    )
}

/// Report only the outcome frozen at admission. A later Branch head
/// cannot tell the caller whether this particular attempt was published.
fn commit_notice(commit: &CommitKnowledge) -> SdkValue {
    match commit {
        CommitKnowledge::Absent => SdkValue::Null,
        CommitKnowledge::Unknown => SdkValue::text("unknown"),
        CommitKnowledge::Published(done) => match done.as_ref() {
            CommitOutcome::Committed { record, .. } => SdkValue::text(hex(record.id.as_slice())),
            CommitOutcome::UpToDate { .. } => SdkValue::text("up_to_date"),
        },
    }
}

/// What the forced teardown established.
pub fn force_unmounted(outcome: &ForcedOutcome) -> SdkValue {
    let text = |value: &dyn std::fmt::Debug| SdkValue::text(format!("{value:?}"));
    SdkValue::map([
        ("kind", SdkValue::text("ForceUnmounted")),
        ("abort", text(&outcome.facts.abort)),
        ("detach", text(&outcome.facts.detach)),
        ("cleanup", text(&outcome.cleanup)),
        ("commit", commit_notice(&outcome.facts.commit)),
    ])
}

/// `sandbox.unmount` after reclaiming a gone daemon: `Unmounted`, carrying
/// any PostgreSQL mount intents handed back to the caller ([`HANDED`]) when
/// the executing side had no Store URL.
pub fn unmounted_reclaimed(
    store: &str,
    handed: &[layerfs_sandbox::lifecycle::mount_intents::Bound],
) -> Result<SdkValue, SdkRefusal> {
    match layerfs_sandbox::lifecycle::mount_intents::handed_reclaimed(store, handed) {
        Some(ending) => Ok(SdkValue::map([
            ("kind", SdkValue::text("Unmounted")),
            (layerfs_sandbox::lifecycle::mount_intents::HANDED, ending),
        ])),
        None => unmounted(&Unmounted::Closed),
    }
}

/// What a `Dirty` refusal says of the `listed` changes: "or more" when the
/// list is `cut`, and no number when a cut list holds none.
pub fn uncommitted(listed: usize, cut: bool) -> String {
    let changes = match (listed, cut) {
        (0, true) => {
            "uncommitted change(s) that could not be listed (a Commit may be running, or a merge is pending)".to_owned()
        }
        (_, true) => format!("{listed} or more uncommitted change(s)"),
        (_, false) => format!("{listed} uncommitted change(s)"),
    };
    format!("{changes}; unmount with discard to drop them")
}

/// `sandbox.unmount`: Unmounted, or the `Dirty` refusal naming the paths.
pub fn unmounted(answer: &Unmounted) -> Result<SdkValue, SdkRefusal> {
    match answer {
        Unmounted::Closed => Ok(SdkValue::map([("kind", SdkValue::text("Unmounted"))])),
        Unmounted::ClosedWithCommit(commit) => Ok(SdkValue::map([
            ("kind", SdkValue::text("Unmounted")),
            ("commit", commit_notice(commit)),
        ])),
        Unmounted::Pending(commit) => Ok(SdkValue::map([
            ("kind", SdkValue::text("Unmounted")),
            ("cleanup", SdkValue::text("Held")),
            ("commit", commit_notice(commit)),
        ])),
        Unmounted::Forced(outcome) => Ok(force_unmounted(outcome)),
        Unmounted::Dirty(report) => Err(SdkRefusal {
            code: "Dirty".to_owned(),
            message: uncommitted(report.paths.len(), report.truncated),
            detail: SdkValue::map([
                (
                    "changed",
                    SdkValue::List(report.paths.iter().map(SdkValue::text).collect()),
                ),
                ("pendingMerge", SdkValue::Bool(report.pending_merge)),
                ("truncated", SdkValue::Bool(report.truncated)),
            ]),
        }),
    }
}
