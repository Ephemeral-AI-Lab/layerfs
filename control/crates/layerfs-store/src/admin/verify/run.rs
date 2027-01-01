//! Places the audit alongside the Store without a lease or a writable open.
use super::layers::Report;
use crate::admin::{
    record::{
        identity::{self, Identity},
        store::{StoreRecord, StoreRef},
    },
    route::executor::{self, Executor},
};
use crate::backend::{postgresql, sqlite};
use layerfs_home::{
    disk::paths,
    names::{ProjectName, StoreName},
    reply::{
        events::Events,
        outcome::{refused, Outcome},
    },
};
use layerfs_persistence::diagnostic::Options;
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
    let source = match record.store_ref()? {
        StoreRef::Postgres { .. } => Source::Postgres(&record),
        StoreRef::Sqlite { machine, .. } => match executor::on_machine_read(home, machine)? {
            Executor::Local => Source::Sqlite(home),
            Executor::Worker(mut worker) => {
                let request = SdkValue::map([
                    ("store", SdkValue::text(store)),
                    ("project", SdkValue::opt_text(project)),
                    ("binding", SdkValue::Bytes(identity.binding)),
                    ("cursor", SdkValue::Bytes(identity.cursor_key.to_vec())),
                    ("cut", SdkValue::text(CUT)),
                ]);
                return worker.verify(request, cancelled, &mut |event| {
                    events.event(event);
                    Ok(())
                });
            }
        },
    };
    audit(source, store, project, &identity, cancelled, events)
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
    audit(
        Source::Sqlite(root),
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

enum Source<'a> {
    Sqlite(&'a Path),
    Postgres(&'a StoreRecord),
}

fn audit(
    source: Source<'_>,
    store: &str,
    project: Option<&str>,
    identity: &Identity,
    cancelled: &AtomicBool,
    events: &mut Events<'_>,
) -> Outcome {
    let mut report = Report::default();
    let options = Options {
        cancelled: Some(cancelled),
        ..Options::default()
    };
    let engine = match source {
        Source::Sqlite(_) => "sqlite",
        Source::Postgres(_) => "postgresql",
    };
    if !cancelled.load(Ordering::Relaxed) {
        let mut observer = |found| report.observe(found, events);
        let result = match source {
            Source::Sqlite(root) => {
                let path = paths::store_file(root, store);
                sqlite::diagnostic::verify(&path, identity, project, options, &mut observer)
            }
            Source::Postgres(record) => {
                postgresql::diagnostic::verify(record, identity, project, options, &mut observer)
            }
        };
        match result {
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
