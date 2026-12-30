//! Init into a PostgreSQL Store (#533 step 10b): `store.connect` makes the
//! fixed schema in an empty database, and `project.init` adds a project
//! to it through the same live add as a sqlite Store, in this process.
//! The schema's URL is the call's ([`PgProjectAdd::postgresql`]) and is
//! never stored.
use crate::admin::open::args::PgSelection;
use crate::admin::record::identity as stores;
use crate::admin::record::identity::Identity;
use crate::data::project::init::sqlite::ProjectAdd;
use layerfs_history::LayerStackId;
use layerfs_home::reply::outcome::{failed, invalid_input, Outcome};
use layerfs_protocol::sdk::hex;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::sync::{atomic::AtomicBool, Arc};

fn selection(pg: &PgSelection) -> Result<layerfs_persistence::StoreSelection, SdkRefusal> {
    let selection =
        crate::backend::postgresql::open::selection(pg.url()?, &pg.schema()?, &pg.setting()?);
    Ok(layerfs_persistence::StoreSelection::Postgres(selection))
}

/// Makes the schema `postgresql` names as an empty Store with
/// `identity`'s binding and cursor key. `Ok(false)` when the schema
/// exists already (nothing written).
pub fn create_schema(postgresql: &PgSelection, identity: &Identity) -> Result<bool, SdkRefusal> {
    use layerfs_history::HistoryCatalogConfig;
    use layerfs_project::store::{CreateRequest, InitError, ProjectApi};
    use layerfs_storage::port::PersistenceError;
    let made = ProjectApi::new().create_postgresql_store(CreateRequest {
        store: selection(postgresql)?,
        policy: layerfs_storage::StoragePolicy::frozen_default(),
        catalog: HistoryCatalogConfig {
            binding_key: identity.binding.clone(),
            cursor_key: identity.cursor_key,
            incarnation: 1,
        },
    });
    match made {
        Ok(()) => Ok(true),
        Err(InitError::Persistence(PersistenceError::Refused { status, .. }))
            if status == "schema exists" =>
        {
            Ok(false)
        }
        Err(error) => {
            if let InitError::Persistence(cause) = &error {
                if let Some(refusal) = crate::backend::postgresql::open::no_session(cause) {
                    return Err(refusal);
                }
            }
            Err(failed(format_args!(
                "the PostgreSQL Store could not be made: {}",
                crate::words::init_error(&error)
            )))
        }
    }
}

/// `project.init`'s add into a PostgreSQL Store: the add (with the Store's
/// record) and the server it dials. No `Debug`: the URL holds the password.
pub struct PgProjectAdd {
    /// The add.
    pub add: ProjectAdd,
    /// The Store's server.
    pub postgresql: PgSelection,
}

/// Inits the folder as the new project of the PostgreSQL Store. Answers
/// `{ layer, root, stack }`; the caller writes the project record.
pub fn add_project(request: &PgProjectAdd) -> Outcome {
    add_project_stoppable(request, None)
}

/// [`add_project`], checking `stop` between phases and per 8 MiB chunk.
pub fn add_project_stoppable(request: &PgProjectAdd, stop: Option<Arc<AtomicBool>>) -> Outcome {
    install(request, stop, super::sqlite::new_stack()?)
}

pub(super) fn install(
    request: &PgProjectAdd,
    stop: Option<Arc<AtomicBool>>,
    stack: LayerStackId,
) -> Outcome {
    let add = &request.add;
    let (store, name) = (add.store.as_str(), add.name.as_str());
    let identity = stores::identity(&add.open())?;
    if !matches!(identity.kind, stores::Kind::Postgresql { .. }) {
        return Err(invalid_input("the Store is not PostgreSQL"));
    }
    let deadline = crate::data::project::init::worker::deadline(add.timeout_ms)?;
    let commands = layerfs_project::CommandUser::default();
    let added = add
        .run(&identity, stack, deadline, stop, commands, || {
            selection(&request.postgresql)
        })?
        .map_err(|error| super::sqlite::add_failure(error, None, name, store))?;
    Ok(SdkValue::map([
        (
            "layer",
            SdkValue::text(hex(added.branch.branch.base_layer.as_slice())),
        ),
        (
            "root",
            SdkValue::text(hex(added.branch.effective_root.as_bytes())),
        ),
        ("stack", SdkValue::text(hex(stack.as_slice()))),
    ]))
}
