//! Places the audit alongside the Store without a lease or a writable open.
use super::layers::Report;
use crate::admin::{
    record::{
        identity::{self, Identity},
        store::{StoreRecord, StoreRef},
    },
    route::executor::{self, Executor},
};
use layerfs_home::{
    disk::paths,
    names::{ProjectName, StoreName},
    reply::{
        events::Events,
        outcome::{refused, Outcome},
    },
};
use layerfs_persistence::diagnostic::{Observation, Options};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::{
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

/// The full audit cut of the worker's Store diagnosis operation.
pub const CUT: &str = "verify";

/// Runs a full audit where the named Store's calls run.
pub fn verify(
    home: &Path,
    store: &str,
    project: Option<&str>,
    cancelled: &AtomicBool,
    events: &mut Events<'_>,
) -> Outcome {
    let record = StoreRecord::read(home, store)?
        .ok_or_else(|| refused("NoSuchStore", format!("no Store named {store}")))?;
    let identity = identity::identity_in(&record)?;
    match record.store_ref()? {
        StoreRef::Postgres { .. } => audit(
            store,
            project,
            "postgresql",
            cancelled,
            events,
            |options, observer| {
                crate::backend::postgresql::diagnostic::verify(
                    &record, &identity, project, options, observer,
                )
            },
        ),
        StoreRef::Sqlite { machine, .. } => match executor::on_machine_read(home, machine)? {
            Executor::Local => sqlite(home, store, project, &identity, cancelled, events),
            Executor::Worker(mut worker) => {
                let request = SdkValue::map([
                    ("store", SdkValue::text(store)),
                    ("project", SdkValue::opt_text(project.map(str::to_owned))),
                    ("binding", SdkValue::Bytes(identity.binding)),
                    ("cursor", SdkValue::Bytes(identity.cursor_key.to_vec())),
                    ("cut", SdkValue::text(CUT)),
                ]);
                worker.verify(request, cancelled, &mut |event| {
                    events.event(event);
                    Ok(())
                })
            }
        },
    }
}

/// Serves the verify cut against the SQLite file inside the authenticated worker's root.
pub fn in_worker(
    root: &Path,
    args: &SdkValue,
    identity: &Identity,
    events: &mut dyn FnMut(SdkValue) -> Result<(), SdkRefusal>,
) -> Outcome {
    in_worker_cancellable(root, args, identity, &AtomicBool::new(false), events)
}

/// [`in_worker`] with an explicit cancellation flag observed by the worker connection.
pub fn in_worker_cancellable(
    root: &Path,
    args: &SdkValue,
    identity: &Identity,
    cancelled: &AtomicBool,
    events: &mut dyn FnMut(SdkValue) -> Result<(), SdkRefusal>,
) -> Outcome {
    let store = args.get_text("store").unwrap_or_default();
    let project = args.get_text("project");
    StoreName::parse(store)?;
    if let Some(project) = project {
        ProjectName::parse(project)?;
    }
    sqlite(
        root,
        store,
        project,
        identity,
        cancelled,
        &mut Events::new(&mut |event| {
            if events(event).is_err() {
                cancelled.store(true, Ordering::Relaxed);
            }
        }),
    )
}

fn sqlite(
    root: &Path,
    store: &str,
    project: Option<&str>,
    identity: &Identity,
    cancelled: &AtomicBool,
    events: &mut Events<'_>,
) -> Outcome {
    let path = paths::store_file(root, store);
    audit(
        store,
        project,
        "sqlite",
        cancelled,
        events,
        |options, observer| {
            crate::backend::sqlite::diagnostic::verify(&path, identity, project, options, observer)
        },
    )
}

fn audit(
    store: &str,
    project: Option<&str>,
    engine: &str,
    cancelled: &AtomicBool,
    events: &mut Events<'_>,
    scan: impl FnOnce(Options<'_>, &mut dyn FnMut(Observation)) -> Result<bool, SdkRefusal>,
) -> Outcome {
    let mut report = Report::default();
    let options = Options {
        quick: false,
        deadline: None,
        cancelled: Some(cancelled),
    };
    if !cancelled.load(Ordering::Relaxed) {
        match scan(options, &mut |found| report.observe(found, events)) {
            Ok(false) if project.is_some() && !cancelled.load(Ordering::Relaxed) => {
                let project = project.unwrap_or_default();
                return Err(refused(
                    "NoSuchProject",
                    format!("no project {store}/{project}"),
                ));
            }
            Err(error) => report.unavailable(if error.code == "Busy" {
                "busy"
            } else {
                "unavailable"
            }),
            _ => {}
        }
    }
    Ok(report.answer(store, project, engine, cancelled.load(Ordering::Relaxed)))
}
