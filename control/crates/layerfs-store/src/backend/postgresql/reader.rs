//! A PostgreSQL Store's host read session (#65): the one read-only session
//! a process holds for a Sandbox's host operations on a PostgreSQL Store.
//! A status finds its Branch's head on it, on every route: through a
//! machine's worker or in this process ([`branch`]). A mount reads nothing
//! here: its daemon checks the Store and finds the Branch by name (#64);
//! one that ends a
//! daemon first, or whose daemon does not start, asks the server on a
//! session of its own ([`reach_in_time`]). The full Store service
//! (writer, control reader, overlay template) opens only for Store calls
//! ([`crate::open`]).
//!
//! It opens with the light check (#63) under the binding the schema
//! records, keyed by the Store's path and the URL it dials, when a call
//! first reads; a call that reads nothing on the host (mount, exec, Commit,
//! unmount, close) opens nothing. The caller's lease covers each call; the
//! session itself holds none. The same reaper closes it after
//! [`crate::admin::open::cache::IDLE`] unused, and [`forget`] when the Store closes. A held session is checked with one empty query before a call
//! uses it; one that does not answer is dropped and a new one opens, so no
//! call runs on a broken connection and none is retried.
use crate::admin::open::args::{OpenArgs, PgSelection};
use crate::admin::record::store::StoreRecord;
use crate::Result;
use layerfs_history::HistoryCatalog as _;
use layerfs_home::reply::outcome::failed;
use layerfs_home::reply::outcome::{invalid_input, refused, unavailable};
use layerfs_protocol::sdk::SdkRefusal;
use std::path::Path;
use std::path::PathBuf;

mod held {
    use super::*;
    use layerfs_persistence::PostgresHandles;
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    struct Held {
        handles: Arc<PostgresHandles>,
        last: Instant,
    }

    type Key = (PathBuf, String);
    static HELD: Mutex<BTreeMap<Key, Held>> = Mutex::new(BTreeMap::new());

    fn key(key: &Path, postgresql: &PgSelection) -> Result<Key> {
        Ok((key.to_path_buf(), postgresql.url()?.to_owned()))
    }

    /// A new session dialled with `postgresql`; `Ok(None)` when the schema
    /// there records another binding than `record`'s. It closes at `until`
    /// when given, whatever it waits for then.
    pub fn open(
        record: &StoreRecord,
        postgresql: &PgSelection,
        until: Option<Instant>,
    ) -> Result<Option<PostgresHandles>> {
        let selection = light(postgresql, until)?;
        // the server is reached first, as a reach check needs; a
        // record without a full identity is refused after, unless its
        // binding already differs (the cursor key pages nothing here)
        let identity = crate::admin::record::identity::identity_in(record);
        let cursor = identity
            .as_ref()
            .map_or([1; 32], |identity| identity.cursor_key);
        let (binding, handles) =
            PostgresHandles::attach_read_only(&selection, cursor).map_err(|error| {
                crate::backend::postgresql::open::no_session(&error).unwrap_or_else(|| {
                    let said = crate::words::persistence(&error);
                    refused(
                        "Failed",
                        format!("reading schema {}: {said}", selection.schema),
                    )
                })
            })?;
        if record.binding() != Some(binding.as_slice()) {
            return Ok(None);
        }
        identity?;
        Ok(Some(handles))
    }

    fn insert(id: Key, handles: Arc<PostgresHandles>) {
        let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
        held.insert(
            id,
            Held {
                handles,
                last: Instant::now(),
            },
        );
    }

    /// The held session, checked locally and, once its connection has been
    /// silent as long as `PostgresStorage::usable` says (30 s by default),
    /// with one empty query; or a new one. With `until`, either closes then,
    /// whatever it waits for, unless the caller takes that back.
    pub fn session(
        key_path: &Path,
        record: &StoreRecord,
        postgresql: &PgSelection,
        until: Option<Instant>,
    ) -> Result<Option<Arc<PostgresHandles>>> {
        let id = key(key_path, postgresql)?;
        let kept = HELD
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(&id)
            .map(|held| {
                held.last = Instant::now();
                held.handles.clone()
            });
        if let Some(handles) = kept {
            if let Some(at) = until {
                handles.storage.closes_at(at);
            }
            if handles.storage.usable() {
                return Ok(Some(handles));
            }
            HELD.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        }
        crate::admin::open::close::reaper()?;
        let Some(handles) = open(record, postgresql, until)? else {
            return Ok(None);
        };
        let handles = Arc::new(handles);
        insert(id, handles.clone());
        Ok(Some(handles))
    }

    pub fn close_idle(idle: Duration) -> usize {
        let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
        let before = held.len();
        held.retain(|_, held| held.last.elapsed() < idle);
        before - held.len()
    }

    pub fn forget(key: &Path) {
        let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
        held.retain(|(path, _), _| path != key);
    }
}

/// A light-checked session dialled with `postgresql`, which closes at `until`
/// when given, whatever it waits for then.
fn light(
    postgresql: &PgSelection,
    until: Option<std::time::Instant>,
) -> Result<layerfs_persistence::PostgresSelection> {
    let (url, schema) = (postgresql.url()?, postgresql.schema()?);
    let selection =
        crate::backend::postgresql::open::selection(url, &schema, &postgresql.setting()?);
    Ok(layerfs_persistence::PostgresSelection {
        check: layerfs_persistence::PostgresCheck::Light,
        closes_at: until,
        ..selection
    })
}

fn another(store: &str) -> SdkRefusal {
    unavailable(format!(
        "the PostgreSQL server holds another Store than {store}"
    ))
}

/// The schema's binding was another Store's.
pub struct OtherStore;

/// Whether the Store of `handles` holds project `project`.
fn holds(handles: &layerfs_persistence::PostgresHandles, project: &str) -> Result<bool> {
    let found = layerfs_store_service::lookup::project_in(project, |name| {
        handles
            .history
            .layer_stack_named(name)
            .map_err(layerfs_store_service::lookup::history)
    });
    match found {
        Ok(_) => Ok(true),
        Err(refusal) if refusal.code == "NoSuchProject" => Ok(false),
        Err(refusal) => Err(refusal),
    }
}

/// Whether the server `postgresql` names holds the Store `record` describes
/// and the project `project`: `Err(OtherStore)` inside when its schema
/// records another binding, `Ok(false)` when it holds no such project. A
/// refusal says why no session was had. It asks on a session of its own,
/// answered within the URL's dial limit
/// and `READER_CHECK_TIMEOUT` (5 s; `LAYERFS_TEST_LOGIN_CHECK_MS`, hidden and
/// for tests only, shortens it) more, and closed with the answer. The
/// driver bounds only the dial, so a server that takes the login and then
/// answers nothing would otherwise hold the caller, and the lock it holds,
/// for good: here its connection closes at the limit, which ends the wait.
/// Nothing is left behind, and no other call waits on this session. One
/// attempt, no retry.
pub fn reach_in_time(
    record: &StoreRecord,
    postgresql: &PgSelection,
    project: &str,
) -> Result<std::result::Result<bool, OtherStore>> {
    let limit = own_limit(postgresql)?;
    let asked = std::time::Instant::now();
    let reached = match held::open(record, postgresql, Some(asked + limit)) {
        Ok(Some(handles)) => holds(&handles, project).map(Ok),
        Ok(None) => Ok(Err(OtherStore)),
        Err(refusal) => Err(refusal),
    };
    reached.map_err(|refusal| match asked.elapsed() < limit {
        true => refusal,
        false => unavailable(format!(
            "it took the login and did not answer the check within {} s",
            limit.as_secs()
        )),
    })
}

/// How long a session of its own is open at most ([`reach_in_time`]).
fn own_limit(postgresql: &PgSelection) -> Result<std::time::Duration> {
    let answer = layerfs_machine::test_wait(
        "LAYERFS_TEST_LOGIN_CHECK_MS",
        layerfs_persistence::READER_CHECK_TIMEOUT,
    );
    Ok(layerfs_persistence::postgresql_dial_limit(postgresql.url()?) + answer)
}

/// A writable session of its own of the PostgreSQL Store `args` names,
/// bounded as [`reach_in_time`]'s is: whatever is asked on it after the limit
/// is refused at once.
pub(crate) fn writes_in_time(args: &OpenArgs) -> Result<layerfs_persistence::PostgresHandles> {
    let (record, postgresql) = named(args)?;
    let identity = crate::admin::record::identity::identity_in(&record)?;
    let selection = light(
        postgresql,
        Some(std::time::Instant::now() + own_limit(postgresql)?),
    )?;
    layerfs_persistence::PostgresHandles::open_writable(
        &selection,
        &identity.binding,
        identity.cursor_key,
    )
    .map_err(failed)
}

/// The id and head of Branch `name` of project `project`, read on this
/// process's held session of the PostgreSQL Store `record` keyed by `key`,
/// dialled with `postgresql` (a Sandbox's status reads its head here, not
/// through a Store service): one light-checked connection
/// at most, and none when this process already holds a usable one. The
/// refusals are the Store service's lookup's.
pub(crate) fn branch(
    key: &Path,
    record: &StoreRecord,
    postgresql: &PgSelection,
    named: (&str, &str),
) -> Result<(layerfs_history::BranchId, Option<layerfs_history::CommitId>)> {
    let handles =
        held::session(key, record, postgresql, None)?.ok_or_else(|| another(record.name()))?;
    branch_on(&handles, named)
}

/// [`branch`] on the session of `handles`.
pub(crate) fn branch_on(
    handles: &layerfs_persistence::PostgresHandles,
    (project, name): (&str, &str),
) -> Result<(layerfs_history::BranchId, Option<layerfs_history::CommitId>)> {
    use layerfs_store_service::lookup;
    let stack = lookup::project_in(project, |wanted| {
        (handles.history.layer_stack_named(wanted)).map_err(lookup::history)
    })?;
    let branch = lookup::branch_in(name, |wanted| {
        (handles.history.branch_named(stack.id, wanted)).map_err(lookup::history)
    })?;
    Ok((branch.id, branch.head_commit))
}

/// How long [`head`] waits for the server, a dial included.
const HEAD: std::time::Duration = std::time::Duration::from_secs(2);

/// The newest Commit of `branch`, read in one round trip on the held
/// session; `None` when it has none. Missing or retired Branch refuses
/// `NoSuchBranch`. A server that has not answered within [`HEAD`] is not
/// waited for: a status tells what its Workspace holds without it.
pub fn head(
    args: &OpenArgs,
    branch: layerfs_history::BranchId,
) -> Result<Option<layerfs_history::CommitId>> {
    let key = PathBuf::from(args.store_path.as_deref().unwrap_or(""));
    let (record, postgresql) = named(args)?;
    let until = std::time::Instant::now() + HEAD;
    let held = held::session(&key, &record, postgresql, Some(until))?
        .ok_or_else(|| another(record.name()))?;
    let found = held.history.branch(branch);
    held.storage.stays_open(until);
    let record = (found.map_err(failed)?)
        .ok_or_else(|| layerfs_home::reply::outcome::refused("NoSuchBranch", "Branch not found"))?;
    Ok(record.head_commit)
}

/// The record of the call's Store and what it dials.
fn named(args: &OpenArgs) -> Result<(StoreRecord, &PgSelection)> {
    let store = args.store.as_deref().unwrap_or("");
    let record = StoreRecord::from_record(store, args.store_record.clone().unwrap_or_default());
    let postgresql = args.postgresql.as_ref().ok_or_else(|| {
        invalid_input("a PostgreSQL Sandbox call carries its server's resolved postgresql value")
    })?;
    Ok((record, postgresql))
}

/// Closes every held session unused for at least `idle`; how many.
pub fn close_idle(idle: std::time::Duration) -> usize {
    held::close_idle(idle)
}

/// Closes the held sessions of the Store at `key` (its disconnect or move).
pub fn forget(key: &Path) {
    held::forget(key);
}
