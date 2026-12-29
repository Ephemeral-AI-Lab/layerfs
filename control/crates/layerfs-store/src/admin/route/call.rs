//! The route of one Store call, chosen from records (H §7.7): a PostgreSQL
//! Store and a sqlite Store on a machine whose calls run here (`native` on
//! macOS and Linux) run in this process, under its lease; a sqlite Store
//! on any other machine runs in that machine's worker, started first if it
//! is not running. The caller sends the worker the Store's record with the
//! call, so a guest never reads the home; the worker finds the Store file
//! under its own root.
use crate::admin::open::args::{OpenArgs, PgSelection};
use crate::admin::open::cache;
use crate::admin::open::lease;
use crate::admin::record::store::{StoreRecord, StoreRef};
use crate::admin::route::executor::{plan, Executor};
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
    classified_call(home, events, target, op, op.write_access())
}

pub(super) fn classified_call(
    home: &Path,
    events: &mut Events<'_>,
    target: &Target,
    op: &StoreOp<'_>,
    access: Option<bool>,
) -> Outcome {
    target.record.unblocked()?;
    let method = op.method();
    if access.is_none() {
        return Err(refused(
            "UnknownMethod",
            format!("no Store method {method}"),
        ));
    }
    let mut args = op.engine_args();
    let home = home.to_path_buf();
    if let Some(outcome) = crate::admin::host_worker::read::routed(&home, target, method, &args) {
        return outcome;
    }
    if let Some(outcome) =
        crate::admin::host_worker::postgresql::routed(&home, target, method, &args)
    {
        return outcome;
    }
    if let Some(outcome) =
        crate::admin::host_worker::write::routed(&home, target, method, &mut args)
    {
        return outcome;
    }
    // the lease is taken under the Store's lock with the record read there:
    // a move or remove that started since `target` was read refuses it
    let (lease, record) = lease::claim(&home, &target.store)?;
    layerfs_home::log::trace::step("lease");
    if let StoreRef::Postgres { .. } = target.store_ref {
        return postgresql(&home, target, method, (args, &record), lease);
    }
    // the record read under the lock, parsed once (R4)
    match plan(&home, record.store_ref()?)? {
        Executor::Local => {
            let open = OpenArgs::in_root(&home, &target.store, Some(record.to_record().clone()))
                .with_project(&target.project);
            cache::run(
                method,
                &open,
                SdkValue::Map(with_project(args, target)),
                Some(lease),
            )
        }
        Executor::Worker(mut worker) => {
            // the host process holds the lease while it sends the call
            let _lease = lease;
            // only an admitting call carries the caller's place view
            let place = (crate::admin::route::place_view::admits(method))
                .then(|| crate::admin::route::place_view::encoded_from_home(&home))
                .flatten();
            let request = frame(method, with_project(args, target), target, &record, place);
            worker.call("store.call", request, &mut |event| events.event(event))
        }
    }
}

/// The `store.call` frame: `{ op, args }`, its args the call's, `project`,
/// `store` and `store_record`.
fn frame(
    method: &str,
    mut fields: Vec<(String, SdkValue)>,
    target: &Target,
    record: &StoreRecord,
    place: Option<SdkValue>,
) -> SdkValue {
    fields.extend([
        ("store".to_owned(), SdkValue::text(&target.store)),
        ("store_record".to_owned(), record.to_record().clone()),
    ]);
    if let Some(place) = place {
        fields.push(("place_view".to_owned(), place));
    }
    SdkValue::map([
        ("op", SdkValue::text(method)),
        ("args", SdkValue::Map(fields)),
    ])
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
        Self::from_fields(Self::method(frame)?, frame.get("args").cloned())
    }

    /// Consume the worker frame so the engine receives the original argument buffers.
    pub fn decode_owned(mut frame: SdkValue) -> Result<Self, SdkRefusal> {
        let method = Self::method(&frame)?;
        let fields = layerfs_home::reply::values::take_field(&mut frame, "args");
        Self::from_fields(method, fields)
    }

    fn method(frame: &SdkValue) -> Result<String, SdkRefusal> {
        frame
            .get_text("op")
            .map(str::to_owned)
            .ok_or_else(|| refused("InvalidInput", "Store operation name"))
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

/// A call's arguments with its project: what the engine call gets.
fn with_project(args: Vec<(String, SdkValue)>, target: &Target) -> Vec<(String, SdkValue)> {
    let mut fields = args;
    fields.push(("project".to_owned(), SdkValue::text(&target.project)));
    fields
}

/// A PostgreSQL Store's call in this process: its URL from the record, its
/// saved login put in now (H §7.4). Its lease is held while this
/// process keeps the Store open, as a sqlite Store's is: `store.disconnect`
/// refuses `InUse` meanwhile.
fn postgresql(
    home: &Path,
    target: &Target,
    method: &str,
    (args, record): (Vec<(String, SdkValue)>, &StoreRecord),
    lease: lease::Lease,
) -> Outcome {
    let url = crate::admin::record::store::url(&target.record)?;
    // one open service per PostgreSQL Store and binding, keyed by a path no
    // file has
    let key = target.record.postgresql_key(home, &target.store);
    let open = OpenArgs {
        home: None,
        store: Some(target.store.clone()),
        project: Some(target.project.clone()),
        store_path: Some(key.display().to_string()),
        store_record: Some(record.to_record().clone()),
        postgresql: Some(PgSelection {
            url: Some(url),
            ..PgSelection::default()
        }),
    };
    cache::run(
        method,
        &open,
        SdkValue::Map(with_project(args, target)),
        Some(lease),
    )
}
