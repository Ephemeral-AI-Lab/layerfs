//! The `workspace` calls' answers as the call surface 2.0 rows name them,
//! made from what the Workspace's side answered: each function returns the
//! row's full long map, which the call boundary shapes into the short or
//! long form. They read nothing.
use super::route::send::Mounted;
use layerfs_home::reply::outcome::shell_word;
use layerfs_home::reply::state::{Reason, State};
use layerfs_protocol::sdk::SdkValue;

fn take(value: &SdkValue, name: &str) -> SdkValue {
    value.get(name).cloned().unwrap_or_default()
}

/// The paths of a list of `{ path, .. }` maps.
fn paths(list: &SdkValue) -> Vec<SdkValue> {
    let SdkValue::List(items) = list else {
        return Vec::new();
    };
    (items.iter())
        .map(|item| item.get("path").cloned().unwrap_or_default())
        .collect()
}

/// `workspace.mount`: `{ workspace, path, outcome, branch, commit,
/// base_layer, root, id, namespace }`.
pub fn mounted(mounted: &Mounted) -> SdkValue {
    let answer = &mounted.answer;
    SdkValue::map([
        ("workspace", SdkValue::text(&mounted.ws)),
        ("path", take(answer, "path")),
        ("outcome", SdkValue::text("mounted")),
        ("branch", take(answer, "branch")),
        // the Branch's head as `branch get` names it: its head Commit, else
        // the Layer it was forked at (a fresh fork has no Commit yet)
        (
            "commit",
            or_else(take(answer, "base"), || take(answer, "baseLayer")),
        ),
        ("base_layer", take(answer, "baseLayer")),
        ("root", take(answer, "root")),
        ("id", take(answer, "workspace")),
        ("namespace", take(answer, "namespace")),
    ])
}

/// `value`, or what `other` answers when it is null.
fn or_else(value: SdkValue, other: impl FnOnce() -> SdkValue) -> SdkValue {
    match value {
        SdkValue::Null => other(),
        value => value,
    }
}

/// `workspace.commit`: `{ commit, unchanged, merged, overwritten,
/// overwritten_count, outcome, branch, parent, root, message, created_at,
/// merged_from, displaced }`.
pub fn committed(answer: &SdkValue) -> SdkValue {
    let unchanged = answer.get_text("kind") == Some("UpToDate");
    let made = take(answer, "commit");
    let merged = take(answer, "merged");
    let cut = answer.get_bool("lwwTruncated");
    let (overwritten, overwritten_count) =
        layerfs_home::reply::values::shown(paths(&take(answer, "lww")), 0, cut);
    let created = made.get_int("time").map_or(SdkValue::Null, |ms| {
        SdkValue::Text(layerfs_home::reply::time::iso(ms))
    });
    let root = match unchanged {
        true => take(answer, "root"),
        false => take(&made, "root"),
    };
    SdkValue::map([
        // the Branch's head as `branch get` names it: an unchanged fresh
        // fork has no Commit, so it is the Layer the Branch was forked at
        (
            "commit",
            or_else(take(answer, "head"), || take(answer, "baseLayer")),
        ),
        ("warning", take(answer, "warning")),
        ("unchanged", SdkValue::Bool(unchanged)),
        ("merged", SdkValue::Bool(merged != SdkValue::Null)),
        ("overwritten", overwritten),
        ("overwritten_count", overwritten_count),
        (
            "outcome",
            SdkValue::text(if unchanged { "unchanged" } else { "committed" }),
        ),
        ("branch", take(answer, "branch")),
        // the node this Commit follows: the Commit before it, else the
        // Layer the Branch was forked at (its first Commit has no parent
        // Commit); null when no Commit was made
        (
            "parent",
            or_else(take(&made, "parent"), || take(&made, "base")),
        ),
        ("root", root),
        ("message", take(&made, "message")),
        ("created_at", created),
        ("merged_from", take(&merged, "head")),
        ("displaced", take(answer, "displacedHead")),
        // null unless the long form was asked for
        ("timings", take(answer, "timings")),
    ])
}

/// `workspace.unmount`: preserve the Commit notice and render a forced
/// unmount's three steps lowercase.
pub fn unmounted(answer: &SdkValue) -> SdkValue {
    let forced = answer.get_text("kind") == Some("ForceUnmounted");
    let step = |name: &str| match answer.get_text(name) {
        Some(word) if forced || name == "cleanup" => SdkValue::Text(snake(word)),
        _ => SdkValue::Null,
    };
    let mut warning = "Unpublished changes and command output are discarded.".to_owned();
    if answer.get_text("commit") == Some("unknown") {
        warning.push_str(" Commit outcome unknown. It may have landed.");
    }
    let cleanup = if let Some(error) = answer.get_text("cleanupError") {
        warning.push_str(&format!(" Cleanup failed: {error}"));
        SdkValue::text("failed")
    } else if answer.get_bool("cleanupPending") {
        warning.push_str(" Command and output cleanup is pending.");
        SdkValue::text("held")
    } else {
        if answer.get_text("cleanup") == Some("Held") {
            warning.push_str(" Resource cleanup is pending.");
        }
        step("cleanup")
    };
    SdkValue::map([
        ("ok", SdkValue::Bool(true)),
        ("outcome", SdkValue::text("unmounted")),
        ("abort", step("abort")),
        ("detach", step("detach")),
        ("cleanup", cleanup),
        ("commit", take(answer, "commit")),
        ("warning", SdkValue::Text(warning)),
    ])
}

/// `Idle` as `idle`, `LocalFailure` as `local_failure`.
fn snake(word: &str) -> String {
    let mut out = String::new();
    for (at, c) in word.chars().enumerate() {
        if c.is_ascii_uppercase() && at > 0 {
            out.push('_');
        }
        out.push(c.to_ascii_lowercase());
    }
    out
}

/// A Workspace's state from its daemon's `activity` and `broken` flag:
/// broken is `failed` with unmount; idle is ready;
/// busy activities stay busy, `uncertain` unresolved, `local_failure` failed.
pub fn state(
    activity: &str,
    broken: bool,
    phase: Option<&str>,
    since_ms: Option<i64>,
    ws: &str,
) -> State {
    let busy = |name: &str, first: &str| State::Busy {
        name: name.to_owned(),
        phase: phase.unwrap_or(first).to_owned(),
        started_ms: since_ms,
    };
    let ws = shell_word(ws);
    let fix = format!("layerfs workspace unmount {ws}");
    match activity {
        _ if broken => State::broken(Reason::Failed, Some(&fix)),
        "uncertain" => State::broken(Reason::Unresolved, Some(&fix)),
        "local_failure" => State::broken(Reason::Failed, Some(&fix)),
        "attaching" => busy("mount", "attach"),
        "committing" => busy("commit", "publish"),
        "closing" => busy("unmount", "close"),
        _ => State::Ready,
    }
}

/// `workspace.status` of handle `ws`: `{ changes, changes_count, partial,
/// branch_moved, state, op, reason, fix, branch, commit, base_layer,
/// branch_head, activity, overlay, pending_merge, writeback, drain }`;
/// `drain` is the message of a refused drain (a writeback Workspace's, or
/// one's served over NFS), else null. `changes` is the
/// first [`layerfs_home::reply::values::SHOWN`] entries of the daemon's one bounded read, each `{ path,
/// change, type }`; `changes_count` is the number read, given past those
/// shown and beside a `partial` list that holds any; `partial` says the read
/// hit its bound or a Commit holds changes it cannot list.
pub fn status(answer: &SdkValue, ws: &str) -> SdkValue {
    let entries = match answer.get("changes") {
        Some(SdkValue::List(entries)) => entries.clone(),
        _ => Vec::new(),
    };
    let partial = answer.get_bool("partial");
    let (changes, changes_count) = match layerfs_home::reply::values::shown(entries, 0, partial) {
        // a partial list with nothing in it has no number to give
        (changes, SdkValue::Int(0)) => (changes, SdkValue::Null),
        shown => shown,
    };
    let activity = snake(answer.get_text("activity").unwrap_or("Idle"));
    let overlay = take(answer, "overlay");
    let pending = overlay.get_bool("pendingMerge") || answer.get_bool("pendingMerge");
    let mut fields: Vec<(String, SdkValue)> = vec![
        ("changes".to_owned(), changes),
        ("changes_count".to_owned(), changes_count),
        ("partial".to_owned(), SdkValue::Bool(partial)),
        (
            "branch_moved".to_owned(),
            SdkValue::Bool(answer.get_bool("headMovedSinceMount")),
        ),
    ];
    let since = answer.get_int("activitySinceMs");
    let broken = answer.get_bool("broken");
    let phase = answer.get_text("activityPhase");
    let state = state(&activity, broken, phase, since, ws);
    let companions = state.fields();
    for key in ["state", "op", "reason", "fix"] {
        let value = (companions.iter())
            .find(|(name, _)| *name == key)
            .map_or(SdkValue::Null, |(_, value)| value.clone());
        fields.push((key.to_owned(), value));
    }
    fields.extend([
        ("branch".to_owned(), take(answer, "branch")),
        // as `workspace.mount` names it: the Workspace's base Commit, else
        // the Layer its Branch was forked at (a fresh fork has no Commit)
        (
            "commit".to_owned(),
            or_else(take(answer, "base"), || take(answer, "baseLayer")),
        ),
        ("base_layer".to_owned(), take(answer, "baseLayer")),
        ("warning".to_owned(), take(answer, "brokenCause")),
        ("published".to_owned(), take(answer, "published")),
        // the Branch's head as `branch get` names it, when it was read
        // (`headMovedSinceMount` is null when it was not): its head Commit,
        // else the Layer it was forked at
        ("branch_head".to_owned(), branch_head(answer)),
        ("activity".to_owned(), SdkValue::Text(activity)),
        (
            "overlay".to_owned(),
            match overlay {
                SdkValue::Null => SdkValue::Null,
                overlay => SdkValue::map([
                    ("inode_count", take(&overlay, "inodes")),
                    ("entry_count", take(&overlay, "entries")),
                ]),
            },
        ),
        ("pending_merge".to_owned(), SdkValue::Bool(pending)),
        (
            "writeback".to_owned(),
            SdkValue::Bool(answer.get_bool("writeback")),
        ),
        ("drain".to_owned(), take(answer, "drain")),
    ]);
    SdkValue::Map(fields)
}

/// A status's `branch_head`: the head the caller read, else, when the read
/// found no Commit on the Branch, the Layer it was forked at; null when the
/// head could not be read.
fn branch_head(answer: &SdkValue) -> SdkValue {
    match answer.get("headMovedSinceMount") {
        None | Some(SdkValue::Null) => SdkValue::Null,
        Some(_) => or_else(take(answer, "branchHead"), || take(answer, "baseLayer")),
    }
}
