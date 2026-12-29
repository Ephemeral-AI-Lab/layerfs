//! The route of one Store call, chosen from records (H §7.7): a PostgreSQL
//! Store and a sqlite Store on a machine whose calls run here (`native` on
//! macOS and Linux) run in this process, under its lease; a sqlite Store
//! on any other machine runs in that machine's worker, started first if it
//! is not running. The caller sends the worker the Store's record with the
//! call, so a guest never reads the home; the worker finds the Store file
//! under its own root.
use crate::admin::host_worker;
use crate::admin::open::args::{OpenArgs, PgSelection};
use crate::admin::open::cache;
use crate::admin::open::lease;
use crate::admin::record::store::StoreRef;
use crate::admin::route::executor::{plan, Executor};
use crate::admin::route::methods::Access;
use crate::admin::route::place_view;
use crate::admin::route::resolve::Target;
use crate::data::StoreOp;
use layerfs_history::{BranchId, CommitId};
use layerfs_home::reply::events::Events;
use layerfs_home::reply::outcome::{refused, Outcome};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::path::Path;

/// Runs Store method `op` on the Store of `target`.
pub fn store_call(
    home: &Path,
    events: &mut Events<'_>,
    target: &Target,
    op: &StoreOp<'_>,
) -> Outcome {
    classified_call(home, events, target, op.route(), || op.engine_args())
}

pub(super) fn classified_call(
    home: &Path,
    events: &mut Events<'_>,
    target: &Target,
    (method, access): (&str, Access),
    args: impl FnOnce() -> Vec<(String, SdkValue)>,
) -> Outcome {
    target.record.unblocked()?;
    if access == Access::Unknown {
        return Err(refused(
            "UnknownMethod",
            format!("no Store method {method}"),
        ));
    }
    route(home, events, target, method, args())
}

fn route(
    home: &Path,
    events: &mut Events<'_>,
    target: &Target,
    method: &str,
    mut args: Vec<(String, SdkValue)>,
) -> Outcome {
    if let Some(outcome) = host_worker::read::routed(home, target, method, &args)
        .or_else(|| host_worker::write::routed(home, target, method, &mut args))
    {
        return outcome;
    }
    // The lease and record are taken under the Store lock. Keep the lease
    // through the worker reply, or hand it to the local service.
    let (lease, record) = lease::claim(home, &target.store)?;
    layerfs_home::log::trace::step("lease");
    args.push(("project".to_owned(), SdkValue::text(&target.project)));
    let open = if let StoreRef::Postgres { .. } = target.store_ref {
        let url = crate::admin::record::store::url(&target.record)?;
        let key = target.record.postgresql_key(home, &target.store);
        OpenArgs {
            store: Some(target.store.clone()),
            store_path: Some(key.display().to_string()),
            store_record: Some(record.into_record()),
            postgresql: Some(PgSelection {
                url: Some(url),
                ..PgSelection::default()
            }),
            ..OpenArgs::default()
        }
    } else {
        match plan(home, record.store_ref()?)? {
            Executor::Local => OpenArgs::in_root(home, &target.store, Some(record.into_record())),
            Executor::Worker(mut worker) => {
                args.extend([
                    ("store".to_owned(), SdkValue::text(&target.store)),
                    ("store_record".to_owned(), record.into_record()),
                ]);
                if place_view::admits(method) {
                    if let Some(place) = place_view::encoded_from_home(home) {
                        args.push(("place_view".to_owned(), place));
                    }
                }
                let request = SdkValue::map([
                    ("op", SdkValue::text(method)),
                    ("args", SdkValue::Map(args)),
                ]);
                return worker.call("store.call", request, &mut |event| events.event(event));
            }
        }
    };
    let open = open.with_project(&target.project);
    cache::run(method, &open, SdkValue::Map(args), Some(lease))
}

/// A `store.call` frame as a worker reads it.
pub struct CallFrame {
    /// The Store method.
    pub method: String,
    /// The Store it names.
    pub store: String,
    /// The engine's arguments, with the routing keys the open reads.
    pub fields: SdkValue,
}

impl CallFrame {
    /// What opens the Store: the frame's open fields, each what the field
    /// of the same name held as text (`None` when absent or not text).
    pub fn open(&self) -> OpenArgs {
        let fields = &self.fields;
        let text = |name: &str| fields.get_text(name).map(str::to_owned);
        OpenArgs {
            home: text("home").map(std::path::PathBuf::from),
            store: text("store"),
            project: text("project"),
            store_path: text("storePath"),
            store_record: fields.get("store_record").cloned(),
            postgresql: fields.get("postgresql").map(PgSelection::read),
        }
    }

    /// Reads `frame`: no method or no Store is `InvalidInput`.
    pub fn decode(frame: &SdkValue) -> Result<Self, SdkRefusal> {
        let method = frame
            .get_text("op")
            .ok_or_else(|| refused("InvalidInput", "Store operation name"))?;
        Self::from_fields(method.to_owned(), frame.get("args").cloned())
    }

    /// Consume the worker frame so the engine receives the original argument buffers.
    pub fn decode_owned(mut frame: SdkValue) -> Result<Self, SdkRefusal> {
        use layerfs_home::reply::values::take_field;
        let Some(SdkValue::Text(method)) = take_field(&mut frame, "op") else {
            return Err(refused("InvalidInput", "Store operation name"));
        };
        Self::from_fields(method, take_field(&mut frame, "args"))
    }

    fn from_fields(method: String, fields: Option<SdkValue>) -> Result<Self, SdkRefusal> {
        let fields = fields.unwrap_or_default();
        let store = fields
            .get_text("store")
            .ok_or_else(|| refused("InvalidInput", "a Store call names its Store"))?
            .to_owned();
        Ok(Self {
            method,
            store,
            fields,
        })
    }
}

/// The id and head of Branch `name` of `target`'s project when `target`
/// is a PostgreSQL Store this process holds no Store service of: read on
/// the process's held read session (#64), under the Store's lease as
/// [`store_call`] takes it. A per-call caller (a new CLI process each
/// time) then opens one light-checked connection for a status instead of a
/// Store service's writer and control reader (a mount reads none: its
/// daemon finds the Branch). `None` for a
/// sqlite Store and for one whose Store service this process already holds
/// open: [`store_call`] reads it there, opening nothing.
pub fn held_branch(
    home: &Path,
    target: &Target,
    name: &str,
) -> Result<Option<(BranchId, Option<CommitId>)>, SdkRefusal> {
    let StoreRef::Postgres { .. } = target.store_ref else {
        return Ok(None);
    };
    let key = target.record.postgresql_key(home, &target.store);
    if crate::admin::open::checkpoint::holds(&key) {
        return Ok(None);
    }
    target.record.unblocked()?;
    let (_lease, record) = lease::claim(home, &target.store)?;
    let postgresql = crate::backend::postgresql::connect::selection(&record)?;
    let key = record.postgresql_key(home, &target.store);
    let read = (target.project.as_str(), name);
    crate::backend::postgresql::reader::branch(&key, &record, &postgresql, read).map(Some)
}
