//! A Store's live project listing read from the caller (spec §4.2, T4.5c):
//! the Store's own filtered list, read where its calls run, and the match of
//! a home record against it.
use crate::admin::open::args::OpenArgs;
use crate::admin::open::service;
use crate::admin::record::store::{StoreRecord, StoreRef};
use crate::admin::route::executor::{self, Executor, Worker};
use crate::data::project::frame::{ListedProject, ListingFrame, ListingReply};
use crate::data::project::record::project::ProjectRecord;
use crate::data::project::status::listing;
use layerfs_home::names::StoreName;
use layerfs_protocol::sdk::SdkRefusal;
use std::path::Path;

type Result<T> = std::result::Result<T, SdkRefusal>;

/// The live projects Store `store` lists, after the retired and hidden ones
/// are filtered out (spec §4.2), each with main's head and, when `stats`,
/// its size. Every route reads the listing where the Store's calls run: in
/// this process for a sqlite Store on this machine and for a PostgreSQL
/// Store, in the machine's worker for a sqlite Store on another machine. A
/// Store that cannot be listed is `Err`.
pub fn projects(
    home: &Path,
    store: &str,
    record: &StoreRecord,
    stats: bool,
) -> Result<Vec<ListedProject>> {
    projects_on(home, store, record, stats, None)
}

/// Reads the same listing with an absolute deadline for a worker route.
pub fn projects_before(
    home: &Path,
    store: &str,
    record: &StoreRecord,
    deadline: std::time::Instant,
) -> Result<Vec<ListedProject>> {
    projects_on(home, store, record, false, Some(deadline))
}

fn projects_on(
    home: &Path,
    store: &str,
    record: &StoreRecord,
    stats: bool,
    deadline: Option<std::time::Instant>,
) -> Result<Vec<ListedProject>> {
    let store_ref = record.store_ref()?;
    record.unblocked()?;
    if let Executor::Worker(mut worker) = executor::plan(home, store_ref)? {
        return on_worker(&mut worker, store, record, stats, deadline);
    }
    if let Some(deadline) = deadline {
        use layerfs_home::reply::outcome::failed;
        return match store_ref {
            StoreRef::Postgres { .. } => {
                let handles =
                    crate::backend::postgresql::diagnostic::catalog_before(record, deadline)?;
                listing::listed_catalog(&handles.history, stats).map_err(failed)
            }
            StoreRef::Sqlite { .. } => {
                let path = layerfs_home::disk::paths::store_file(home, store);
                layerfs_store_service::store::kernel_guard::check(&path).map_err(|reason| {
                    layerfs_home::reply::outcome::refused("Unsupported", reason.0)
                })?;
                let identity = crate::admin::record::identity::identity_in(record)?;
                let handles = layerfs_persistence::SqliteHandles::open_diagnostic(
                    &path,
                    &identity.binding,
                    identity.cursor_key,
                )
                .map_err(failed)?;
                listing::listed_catalog(&handles.history, stats).map_err(failed)
            }
        };
    }
    let open = OpenArgs::of_record(home, store, record)?;
    service::with_service(&open, |service| listing::listed(service, stats))
}

/// The listing a worker-backed Store sends (T4.5c): the worker runs the
/// same listing under its own root. A listing whose answer was lost is
/// `Unknown`, naming the Store it listed (spec §10 A6).
pub(crate) fn on_worker(
    worker: &mut Worker,
    store: &str,
    record: &StoreRecord,
    stats: bool,
    deadline: Option<std::time::Instant>,
) -> Result<Vec<ListedProject>> {
    let frame = ListingFrame {
        store: StoreName::parse(store)?,
        store_record: Some(record.to_record().clone()),
        stats,
    };
    let answer = match deadline {
        Some(deadline) => worker.diagnose_before(
            layerfs_machine::route::DiagnosticOperation::ProjectList,
            frame.encode(),
            deadline,
            &mut |_| Ok(()),
        ),
        None => worker.call("project.list", frame.encode(), &mut |_| {}),
    }
    .map_err(|refusal| crate::data::unknown::named_unknown(refusal, "store", store, None))?;
    Ok(ListingReply::decode(&answer)?.projects)
}

/// The entry of `live` the record of project `name` names: by the stack id
/// the record holds, or, for a record without one, by its name (spec §4.2).
pub fn find<'a>(
    project: &ProjectRecord,
    name: &str,
    live: &'a [ListedProject],
) -> Option<&'a ListedProject> {
    match project.stack() {
        Some(stack) => live
            .iter()
            .find(|item| item.stack.to_bytes().as_slice() == stack.as_slice()),
        None => live.iter().find(|item| item.name == name),
    }
}
