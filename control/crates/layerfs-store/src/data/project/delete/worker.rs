//! The worker side of `project.delete` (its frames in [`super::run`]):
//! `project.delete.admit`, `.release`, the marker itself and
//! `project.delete.entry`, each on a Store under the worker's own root.
use crate::admin::open::args::OpenArgs;
use crate::admin::open::service;
use crate::data::project::frame::{
    DeleteAdmitFrame, DeleteEntryFrame, DeleteEntryReply, DeleteFrame, DeleteReleaseFrame,
    DeleteReply,
};
use crate::data::project::record::{discovery, project::ProjectRecord};
use layerfs_history::{GcScopeKind, HistoryCatalog, HistoryError, LayerStackId};
use layerfs_home::disk::{now_ms, paths};
use layerfs_home::reply::outcome::{failed, refused, Outcome};
use layerfs_protocol::sdk::hex;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_store_service::history::gc_admission as store_admission;
use layerfs_store_service::history::project_delete::{delete_stack_with, Deletion};
use layerfs_store_service::lookup;
use std::path::Path;

use super::run::remove_tree;

type Result<T> = std::result::Result<T, SdkRefusal>;

/// The project name a worker `project.delete*` op records: the caller's, or
/// the Stack record's when the caller sent none, so a later `Busy` or
/// `Unresolved` reports `{kind: "project", name}` rather than the hex
/// LayerStack id. A Stack record that is already gone leaves the id, which is
/// all the caller left to go on.
fn worker_project(
    history: &dyn HistoryCatalog,
    stack: LayerStackId,
    project: Option<String>,
) -> Result<Option<String>> {
    let Some(record) = history.layer_stack(stack).map_err(lookup::history)? else {
        return Ok(project);
    };
    if project
        .as_deref()
        .is_some_and(|p| p != record.name.as_str())
    {
        return Err(refused("Unresolved", "project name and Stack disagree"));
    }
    Ok(Some(record.name.as_str().to_owned()))
}

/// The optional name tells a newer caller that the worker checked the pair.
fn admitted(stack: LayerStackId, project: Option<String>) -> SdkValue {
    SdkValue::map([
        ("kind", SdkValue::text("Admitted")),
        ("project", SdkValue::opt_text(project)),
        ("stack_id", SdkValue::text(hex(&stack.to_bytes()))),
    ])
}

/// The `{kind: "Released", op_id}` answer.
fn released(op: [u8; 16]) -> SdkValue {
    SdkValue::map([
        ("kind", SdkValue::text("Released")),
        ("op_id", SdkValue::text(hex(&op))),
    ])
}

/// The worker's `project.delete.admit`: registers the caller's project-scope
/// admission before the caller writes its sidecar and before the marker, so a
/// live mount refuses with `MountsActive` (its holders reported) and a live
/// operation with `Busy`, with no sidecar written. The registered row names
/// the project from the frame, or from the Stack record when the caller sent
/// no name, so a later `Busy`/`Unresolved` reports `{kind: "project", name}`
/// rather than the hex LayerStack id.
pub fn admit_project(root: &Path, frame: &DeleteAdmitFrame) -> Outcome {
    let store_record = frame.store_record.clone().ok_or_else(|| {
        refused(
            "InvalidInput",
            "project.delete.admit needs the Store's record",
        )
    })?;
    let _lease = crate::admin::open::lease::hold_worker(root, frame.store.as_str())?;
    let open = OpenArgs::in_root(root, frame.store.as_str(), Some(store_record));
    service::with_service(&open, |service| {
        let project = worker_project(service.store.history(), frame.stack, frame.project.clone())?;
        let intent = store_admission::project_removal_at(frame.stack, frame.op, project.as_deref());
        match service.store.history().gc_register(&intent) {
            Ok(()) => Ok(admitted(frame.stack, project)),
            // A provider without admission cannot exclude a removal; the
            // marker still admits, as it did before T6. A real provider's
            // own `Unsupported` refuses (#776 C1).
            Err(error) if error.no_admission() => Ok(admitted(frame.stack, project)),
            Err(error) => {
                let entity = project.unwrap_or_else(|| hex(frame.stack.as_slice()));
                Err(lookup::history_in(
                    error,
                    GcScopeKind::Project,
                    &entity,
                    None,
                    Some(&frame.op),
                ))
            }
        }
    })
}

/// The worker's `project.delete.release`: deletes the caller's admission row
/// after the marker, on every exit path.
pub fn release_project(root: &Path, frame: &DeleteReleaseFrame) -> Outcome {
    let store_record = frame.store_record.clone().ok_or_else(|| {
        refused(
            "InvalidInput",
            "project.delete.release needs the Store's record",
        )
    })?;
    let _lease = crate::admin::open::lease::hold_worker(root, frame.store.as_str())?;
    let open = OpenArgs::in_root(root, frame.store.as_str(), Some(store_record));
    service::with_service(&open, |service| {
        match store_admission::release_or_mark(service.store.history(), &frame.op) {
            Ok(()) | Err(HistoryError::Unsupported(_)) => Ok(released(frame.op)),
            Err(error) => Err(lookup::history(error)),
        }
    })
}

/// The worker's `project.delete` on a Store under `root`: write the marker, remove the worker's own entry and
/// answer `{kind, project, stack_id, deleted_ms}`. The marker reuses the
/// caller's admission operation identity when its frame carries one, so the
/// caller's admitted row is excluded from its own scan; without one the
/// marker takes a fresh identity and its own admission, as before.
pub fn delete_project(root: &Path, frame: &DeleteFrame) -> Outcome {
    let store = frame.store.as_str();
    let store_record = frame
        .store_record
        .clone()
        .ok_or_else(|| refused("InvalidInput", "project.delete needs the Store's record"))?;
    let _lease = crate::admin::open::lease::hold_worker(root, store)?;
    let open = OpenArgs {
        project: frame.project.clone(),
        ..OpenArgs::in_root(root, store, Some(store_record))
    };
    let op = frame.op_id.unwrap_or_else(store_admission::op_id);
    let requested = frame.deleted_ms.unwrap_or_else(now_ms);
    let deletion = service::with_service(&open, |service| {
        // The marker transaction checks a supplied name against its own read.
        let project = match &frame.project {
            Some(name) => Some(name.clone()),
            None => worker_project(service.store.history(), frame.stack, None)?,
        };
        let intent = store_admission::project_removal_at(frame.stack, op, project.as_deref());
        delete_stack_with(&service.store, frame.stack, requested, &intent)
    })?;
    let deleted_ms = deletion.deleted_ms(requested);
    let retired = matches!(deletion, Deletion::Retired { .. });
    // A caller retrying a sidecar written before its admission, over a live
    // row with no marker, settles only: it keeps its home entry, so the
    // worker keeps its own copy for the call that finishes the delete.
    let deferred =
        frame.pending_retry.unwrap_or(false) && matches!(deletion, Deletion::Marked { .. });
    let cleanup = if deferred {
        Ok(None)
    } else {
        remove_worker_entry(root, store, frame.stack, frame.project.as_deref())
    };
    // A cleanup lock failure says nothing about the committed marker.
    // Legacy callers retain Pending on Unknown and cannot read a new flag.
    let (removed, cleanup_pending) = match cleanup {
        Ok(removed) => (removed, false),
        Err(error) if matches!(deletion, Deletion::Absent) => return Err(error),
        Err(_) if frame.can_defer_cleanup => (None, true),
        Err(_) => {
            return Err(refused(
                "Unknown",
                "project deletion committed, worker entry cleanup outstanding",
            ))
        }
    };
    Ok(DeleteReply {
        project: removed
            .or_else(|| frame.project.clone())
            .unwrap_or_else(|| store.to_owned()),
        cleanup_pending,
        stack: frame.stack,
        deleted_ms,
        retired: Some(retired),
    }
    .encode())
}

/// The worker's `project.delete.entry`: removes the worker's own home entry
/// for a Stack whose marker is already durable, answering
/// `{kind: "Removed", project, stack_id}`. It opens no Store and writes no
/// marker (spec §5.1).
pub fn remove_project_entry(root: &Path, frame: &DeleteEntryFrame) -> Outcome {
    let store = frame.store.as_str();
    let project = remove_worker_entry(root, store, frame.stack, frame.project.as_deref())?
        .or_else(|| frame.project.clone())
        .unwrap_or_else(|| store.to_owned());
    Ok(DeleteEntryReply {
        project,
        stack: frame.stack,
    }
    .encode())
}

/// Removes the worker's own home entry for `stack`; returns the project name
/// it removed, if any.
#[doc(hidden)]
pub fn remove_worker_entry(
    root: &Path,
    store: &str,
    stack: LayerStackId,
    hint: Option<&str>,
) -> Result<Option<String>> {
    let names = match hint {
        Some(name) => vec![name.to_owned()],
        None => paths::names(&paths::store_dir(root, store).join("project")).map_err(failed)?,
    };
    for name in names {
        let entry = paths::project_dir(root, store, &name);
        if !entry.try_exists().map_err(failed)? {
            continue;
        }
        // Match publication's discovery -> home order. A busy repair
        // defers cleanup instead of holding the admission while it waits.
        discovery::private(&entry, true)?;
        let _guard = discovery::guard_soon(&entry, std::time::Duration::ZERO)?
            .ok_or_else(|| refused("Busy", "project index publication in progress"))?;
        let _lock = layerfs_home::lock::home::take(root)?;
        let Some(record) = ProjectRecord::read(root, store, &name)? else {
            continue;
        };
        if record.field(layerfs_home::record::intent::FIELD).is_none() && record.identifies(stack) {
            remove_tree(&entry)?;
            return Ok(Some(name));
        }
    }
    Ok(None)
}
