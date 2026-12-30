//! The worker-side opens of `project.delete`: the remote effects and the
//! `OpenArgs`/Stack lookups a local Store call needs.

use crate::admin::open::args::OpenArgs;
use crate::admin::open::service;
use crate::admin::record::store::StoreRecord;
use crate::admin::route::executor::Worker;
use crate::data::project::frame::{
    DeleteAdmitFrame, DeleteEntryFrame, DeleteEntryReply, DeleteFrame, DeleteReleaseFrame,
    DeleteReply,
};
use layerfs_history::LayerStackId;
use layerfs_home::names::StoreName;
use layerfs_home::reply::outcome::refused;
use layerfs_protocol::sdk::unhex;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_store_service::history::project_delete::Deletion;
use layerfs_store_service::lookup;
use std::path::Path;

use super::run::{remove_tree, Admission, Effects};

type Result<T> = std::result::Result<T, SdkRefusal>;

pub(super) struct Remote {
    pub(super) worker: Worker,
    pub(super) store: String,
    pub(super) project: String,
    pub(super) store_record: StoreRecord,
    /// The bounded places the caller's home can speak for, read once for the
    /// remove. The worker installs it around each admission; a worker whose
    /// home is not the caller's stays conservative live.
    pub(super) place: Option<SdkValue>,
}

/// Adds the bounded place view to a worker frame. A frame that is not a map
/// is returned unchanged: the worker then reads no place.
fn with_place(frame: SdkValue, place: Option<&SdkValue>) -> SdkValue {
    match frame {
        SdkValue::Map(mut fields) => {
            if let Some(place) = place {
                fields.push(("place_view".to_owned(), place.clone()));
            }
            SdkValue::Map(fields)
        }
        other => other,
    }
}

impl Effects for Remote {
    fn admit(&mut self, stack: LayerStackId, op: [u8; 16], project: &str) -> Result<Admission> {
        let frame = DeleteAdmitFrame {
            store: StoreName::parse(&self.store)?,
            stack,
            op,
            // the row is stored: naming it makes a later `Busy`/`Unresolved`
            // report the project rather than the hex LayerStack id
            project: Some(project.to_owned()),
            store_record: Some(self.store_record.to_record().clone()),
        };
        // delete_pinned owns the release even for a lost or malformed
        // admission reply. Sending it here too would repeat that request.
        let answer = self
            .worker
            .call(
                "project.delete.admit",
                with_place(frame.encode(), self.place.as_ref()),
                &mut |_| {},
            )
            .map_err(|refusal| {
                crate::data::unknown::named_unknown(refusal, "project", &self.project, Some(&op))
            })?;
        admit_reply(&answer, stack)?;
        // Older workers admit by id alone. Check their own listing before
        // asking for a marker, including on a retry with a stale receipt.
        let matches = match answer.get("project") {
            Some(_) => answer.get_text("project") == Some(project),
            None => crate::data::project::status::live::on_worker(
                &mut self.worker,
                &self.store,
                &self.store_record,
                false,
                None,
            )?
            .iter()
            .all(|item| item.stack != stack || item.name == project),
        };
        if !matches {
            return Err(refused("Unresolved", "project name and Stack disagree"));
        }
        Ok(Admission::new(stack, op))
    }

    fn release(&mut self, admission: Admission) -> Result<()> {
        let frame = DeleteReleaseFrame {
            store: StoreName::parse(&self.store)?,
            op: admission.op,
            store_record: Some(self.store_record.to_record().clone()),
        };
        self.worker
            .call("project.delete.release", frame.encode(), &mut |_| {})
            .and_then(|reply| {
                let op = reply.get_text("op_id").and_then(unhex);
                if reply.get_text("kind") == Some("Released")
                    && op.as_deref() == Some(admission.op.as_slice())
                {
                    Ok(())
                } else {
                    Err(refused("Unknown", "worker did not confirm this release"))
                }
            })
            .map_err(|refusal| {
                crate::data::unknown::named_unknown(
                    refusal,
                    "project",
                    &self.project,
                    Some(&admission.op),
                )
            })
    }

    fn mark(
        &mut self,
        admission: Admission,
        deleted_ms: i64,
        pending_retry: bool,
    ) -> Result<(Deletion, bool)> {
        let frame = DeleteFrame {
            can_defer_cleanup: true,
            store: StoreName::parse(&self.store)?,
            project: Some(self.project.clone()),
            stack: admission.stack,
            deleted_ms: Some(deleted_ms),
            op_id: Some(admission.op),
            pending_retry: Some(pending_retry),
            store_record: Some(self.store_record.to_record().clone()),
        };
        let reply = self
            .worker
            .call(
                "project.delete",
                with_place(frame.encode(), self.place.as_ref()),
                &mut |_| {},
            )
            .and_then(|answer| {
                // The worker may already have committed. An invalid reply
                // cannot retire the pending receipt or its admission id.
                match DeleteReply::decode(&answer) {
                    Ok(reply)
                        if reply.stack == admission.stack && reply.project == self.project =>
                    {
                        Ok(reply)
                    }
                    _ => Err(refused(
                        "Unknown",
                        "worker did not confirm this project deletion",
                    )),
                }
            })
            .map_err(|refusal| {
                crate::data::unknown::named_unknown(
                    refusal,
                    "project",
                    &self.project,
                    Some(&admission.op),
                )
            })?;
        let deletion = if reply.retired == Some(true) {
            Deletion::Retired {
                deleted_ms: reply.deleted_ms,
            }
        } else {
            Deletion::Marked {
                deleted_ms: reply.deleted_ms,
            }
        };
        Ok((deletion, reply.cleanup_pending))
    }

    fn settle(&mut self, stack: LayerStackId) -> Result<()> {
        let frame = DeleteEntryFrame {
            store: StoreName::parse(&self.store)?,
            stack,
            project: Some(self.project.clone()),
        };
        let answer = self
            .worker
            .call("project.delete.entry", frame.encode(), &mut |_| {})
            .map_err(|refusal| {
                // no admission identity is held on this path
                crate::data::unknown::named_unknown(refusal, "project", &self.project, None)
            })?;
        let reply = DeleteEntryReply::decode(&answer)?;
        if reply.stack != stack || reply.project != self.project {
            return Err(refused(
                "Failed",
                "the worker answered for another project or LayerStack",
            ));
        }
        Ok(())
    }

    fn remove_entry(&mut self, entry: &Path) -> Result<()> {
        remove_tree(entry)
    }
}

/// Checks the worker's `project.delete.admit` answer.
pub(super) fn admit_reply(answer: &SdkValue, stack: LayerStackId) -> Result<()> {
    if answer.get_text("kind") != Some("Admitted") {
        return Err(refused(
            "Failed",
            "the worker project.delete admission is not `Admitted`",
        ));
    }
    let answered = answer
        .get_text("stack_id")
        .and_then(unhex)
        .and_then(|bytes| LayerStackId::from_slice(&bytes).ok());
    if answered != Some(stack) {
        return Err(refused("Failed", "the worker admitted another LayerStack"));
    }
    Ok(())
}

/// Names the project in a `project.delete` Store-listing refusal whose detail
/// is empty: `Unknown` from a bare `UnknownOutcome` or a poisoned Store
/// object, rather than `Unknown {}` (F43R5-2). `listed_stack` wraps both
/// callers' failures with this.
pub fn listed_unknown(refusal: SdkRefusal, name: &str) -> SdkRefusal {
    crate::data::unknown::named_unknown(refusal, "project", name, None)
}

/// The Stack id a Store lists for project `name`, for a record that does
/// not name one (spec §4.2 fills it from the filtered listing by name).
pub(super) fn listed_stack(open: &OpenArgs, name: &str) -> Result<Option<LayerStackId>> {
    service::with_service(open, |service| {
        let stacks = service
            .store
            .published(layerfs_project::store::projects)
            .map_err(lookup::published)?;
        Ok(stacks
            .into_iter()
            .find(|stack| stack.name.as_str() == name)
            .map(|stack| stack.id))
    })
    // A listing that cannot be determined still knows the project it asked
    // about (F43R5-2).
    .map_err(|refusal| listed_unknown(refusal, name))
}

/// The Stack id the Store on another machine lists for project `name`, for
/// an unknown Stack or an interrupted Init whose proposed Stack may not
/// have been installed. Read the Store's own list once in its worker. `None` when
/// the Store does not hold it; a lost answer is `Unknown`, naming the
/// project, and nothing is removed.
pub(super) fn listed_on_worker(
    home: &Path,
    name: &str,
    record: &StoreRecord,
) -> Result<Option<LayerStackId>> {
    let projects = crate::data::project::status::live::projects(home, record.name(), record, false)
        .map_err(|refusal| listed_unknown(refusal, name))?;
    Ok(projects
        .into_iter()
        .find(|project| project.name == name)
        .map(|project| project.stack))
}
