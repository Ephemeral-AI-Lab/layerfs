//! `project.stats` and `project.hide_path`.
use crate::families::args::{invalid, project, text, Answer};
use crate::{
    filesystem::{root, tree::stats},
    history::{resolve, saved, MAIN},
    lookup,
    store::{PortError, Store},
    StoreService,
};
use layerfs_content::filesystem::tree::entries::TreeTable;
use layerfs_content::filesystem::FilesystemRootId;
use layerfs_history::{
    CommitHistoryRequest, HistoryError, LayerStackRecord, NodeId, PathRemovalKind,
    PathRemovalRequest, MAXIMUM_PAGE_RECORDS,
};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::sync::Arc;

/// `project.stats`: resolve the Branch-qualified immutable pin once, then
/// count it. The pin (`commit`) is a full id or a prefix of 8 or more
/// characters, resolved by the catalog in one read; it must be in the
/// Branch's history. `path`, when given, counts only that folder, file or
/// symlink.
pub fn stats(service: &StoreService, args: &SdkValue) -> Answer {
    let path = crate::families::args::optional_path(args)?;
    let stack = project(service, args)?;
    let branch = args.get_text("branch").unwrap_or(MAIN);
    let record = stats_pin(&service.store, &stack, branch, args.get_text("commit"))?;
    let reader = root::reader(&service.store, &stack);
    let snap = root::pinned(&service.store, &stack, &*reader, &record)?;
    stats::count_resolved(
        &service.store,
        &reader,
        &snap,
        record,
        crate::families::args::text(args, "project")?,
        &path,
    )
}

fn stats_pin(
    store: &Arc<Store>,
    stack: &LayerStackRecord,
    branch: &str,
    pin: Option<&str>,
) -> Result<lookup::NodeRecord, SdkRefusal> {
    let Some(text) = pin else {
        let head = saved::resolve_context(store, stack, branch, None)?;
        return lookup::node_record(store, head);
    };
    let pin = resolve::commit(store, stack, text)?;
    let record = match pin {
        resolve::Saved::Commit(record) if branch != MAIN => record,
        // Resolution already checked the Layer's project. A named Branch
        // still has to reach it, and main never admits a Commit.
        other => {
            if branch != MAIN || matches!(other, resolve::Saved::Commit(_)) {
                saved::resolve_context(store, stack, branch, Some(&other.text()))?;
            }
            return Ok(match other {
                resolve::Saved::Layer(layer) => lookup::NodeRecord::Layer(*layer),
                resolve::Saved::Commit(commit) => lookup::NodeRecord::Commit(commit),
            });
        }
    };
    let id = record.id;
    let branch = lookup::branch(store, stack, branch)?;
    if branch.head_commit != Some(id) {
        // A Commit's recorded Branch describes where it was written. The
        // history start check validates it against the current first-parent
        // chain in a read transaction, using the catalog's indexed runs.
        let request = CommitHistoryRequest {
            branch: branch.id,
            start: Some(id),
            cursor: None,
            limit: 1,
        };
        store
            .published(|history| history.commit_history(&request))
            .map_err(|error| match error.as_ref() {
                PortError::History(history)
                    if matches!(history.cause(), HistoryError::NotInHistory(_)) =>
                {
                    lookup::refuse(
                        "NoSuchCommit",
                        "saved version is not in this branch history",
                        SdkValue::Null,
                    )
                }
                _ => lookup::published(error),
            })?;
    }
    Ok(lookup::NodeRecord::Commit(record))
}

/// The trees a read of the project sees: the heads to check the path
/// against and name to the marker, main's head Layer and every Branch head,
/// with the roots of those trees deduplicated by root.
fn visible_trees(
    store: &Arc<Store>,
    stack: &LayerStackRecord,
) -> Result<(Vec<NodeId>, Vec<layerfs_content::ObjectId>), SdkRefusal> {
    let mut heads = vec![NodeId::Layer(stack.head_layer)];
    let mut roots = vec![lookup::root(store, NodeId::Layer(stack.head_layer))?];
    let mut page = layerfs_history::Page {
        cursor: None,
        limit: MAXIMUM_PAGE_RECORDS,
    };
    loop {
        let found = store
            .published(|history| history.branches(stack.id, &page))
            .map_err(lookup::published)?;
        for branch in found.records {
            let head = lookup::branch_node(&branch);
            let root = lookup::root(store, head)?;
            heads.push(head);
            if !roots.contains(&root) {
                roots.push(root);
            }
        }
        match found.continuation {
            Some(cursor) => page.cursor = Some(cursor),
            None => break,
        }
    }
    Ok((heads, roots))
}

/// `project.hide_path({ project, path })`: hide one path from every node at
/// or below the frontier. Visibility only; no byte is freed in 2.0.
pub fn hide_path(service: &StoreService, args: &SdkValue) -> Answer {
    let stack = project(service, args)?;
    let requested = text(args, "path")?;
    let normalized = layerfs_history::catalog::path::NormalizedPath::new(requested)
        .map_err(|why| invalid(format!("path: {why}")))?;
    // The marker is project-wide, so the path need not exist on main: it may
    // exist only on a Branch, or never have existed. Spec 4.3 authorizes one
    // refusal shape, a name below an intermediate symlink, which is ill-typed
    // rather than absent; check it against every visible tree, and name to
    // the marker the heads those trees were at: a head that moves from here
    // to the marker's write refuses the call instead of leaving its tree
    // unchecked. A regular-file intermediate is not refused: the child is
    // merely absent.
    let reader = crate::filesystem::root::reader(&service.store, &stack);
    let absolute = format!("/{}", normalized.as_str());
    let (checked, trees) = visible_trees(&service.store, &stack)?;
    for root in trees {
        let tree = TreeTable::open(&*reader, FilesystemRootId(root)).map_err(lookup::content)?;
        let _ = crate::filesystem::root::entry(&reader, &tree, &absolute)?;
    }
    let removed_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        });
    let intent = crate::history::gc_admission::project_removal(&stack);
    let outcome = service
        .store
        .history()
        .gc_remove_path(
            &PathRemovalRequest {
                stack: stack.id,
                path: normalized.as_bytes().to_vec(),
                removed_ms,
            },
            &checked,
            &intent,
        )
        .map_err(|error| {
            // A hide_path writes its marker in one transaction and takes
            // no durable op of its own, so phase and op are null.
            lookup::history_in(error, intent.scope_kind, stack.name.as_str(), None, None)
        })?;
    Ok(SdkValue::map([
        (
            "kind",
            SdkValue::text(match outcome.kind {
                PathRemovalKind::Removed => "Removed",
                PathRemovalKind::UpToDate => "UpToDate",
            }),
        ),
        ("project", SdkValue::text(text(args, "project")?)),
        (
            "path",
            SdkValue::text(String::from_utf8_lossy(&outcome.path).as_ref()),
        ),
        (
            "frontier_serial",
            SdkValue::Int(outcome.frontier_serial as i64),
        ),
        ("removed_ms", SdkValue::Int(outcome.removed_ms)),
    ]))
}
