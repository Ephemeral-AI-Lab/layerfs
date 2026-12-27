//! PostgreSQL Stores (#506): opening one for Store calls and attaching a
//! LayerFS schema.
//!
//! A PostgreSQL Store is one schema; its URL, which may hold a password, is
//! passed per call (`postgresql: { url }`) and never stored. Nothing
//! converts a SQLite Store into one (#533 step 10c): a project reaches
//! PostgreSQL only by an Init into it. The PostgreSQL engine is always
//! built beside SQLite (#726).
use crate::admin::open::args::{OpenArgs, PgSelection};
use crate::admin::record::identity as stores;
use crate::admin::record::identity::{Identity, Kind};
use layerfs_home::reply::outcome::{refused, Outcome};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_store_service::{OpenRefusal, StoreService};
use std::path::Path;

/// The `synchronous_commit` a Store connected without one uses (the
/// default since 2026-11-17, #732; `store.connect`'s row).
pub const DEFAULT_SYNCHRONOUS_COMMIT: &str = "local";

/// `synchronous_commit` as the call or record names it: off, local (the
/// default), remote_write, on or remote_apply
/// ([`crate::backend::postgresql::connect::synchronous_commit`]). A record keeps the
/// value it was connected with.
pub fn setting_of(given: Option<&str>) -> Result<String, SdkRefusal> {
    let given = given.unwrap_or(DEFAULT_SYNCHRONOUS_COMMIT);
    crate::backend::postgresql::connect::synchronous_commit(given)?;
    Ok(given.to_owned())
}

/// The schema a call names: `[a-z_][a-z0-9_]*`, at most 63 bytes.
pub fn schema_of(schema: Option<&str>) -> Result<String, SdkRefusal> {
    let schema = schema.ok_or_else(|| refused("InvalidInput", "postgresql.schema is required"))?;
    let valid = !schema.is_empty()
        && schema.len() <= 63
        && schema
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b == b'_')
        && schema
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
    if !valid {
        return Err(refused(
            "InvalidInput",
            format!("a PostgreSQL schema is [a-z_][a-z0-9_]*, at most 63 bytes, not {schema:?}"),
        ));
    }
    Ok(schema.to_owned())
}

/// The URL a call names, required.
pub fn url_of(url: Option<&str>) -> Result<&str, SdkRefusal> {
    url.ok_or_else(|| {
        refused(
            "InvalidInput",
            "postgresql.url is required (passed per call, never stored)",
        )
    })
}

pub fn selection(url: &str, schema: &str, sync: &str) -> layerfs_persistence::PostgresSelection {
    use layerfs_persistence::SynchronousCommit as S;
    let setting = match sync {
        "off" => S::Off,
        "remote_write" => S::RemoteWrite,
        "on" => S::On,
        "remote_apply" => S::RemoteApply,
        _ => S::Local,
    };
    layerfs_persistence::PostgresSelection::new(url, schema).with_synchronous_commit(setting)
}

/// Opens the PostgreSQL Store `identity` for this process's Store calls.
pub fn open(
    url: &str,
    schema: &str,
    sync: &str,
    identity: &Identity,
    template: &Path,
) -> Result<StoreService, SdkRefusal> {
    StoreService::open_postgres(
        &selection(url, schema, sync),
        &identity.binding,
        identity.cursor_key,
        template,
    )
    .map_err(open_refusal)
}

fn open_refusal(refusal: OpenRefusal) -> SdkRefusal {
    let reason = match refusal {
        OpenRefusal::Outdated(status) => {
            return refused(crate::admin::status::state::OLD_STORE, status)
        }
        OpenRefusal::Unsupported(reason) => reason.0,
        OpenRefusal::Missing(reason) | OpenRefusal::Busy(reason) | OpenRefusal::Failed(reason) => {
            reason
        }
    };
    refused("Failed", reason)
}

/// The binding key the schema of a call's `postgresql { url, schema,
/// synchronousCommit }` records, read once.
pub fn read_binding(postgresql: &PgSelection) -> Result<Vec<u8>, SdkRefusal> {
    binding(&postgresql.persistence()?)
}

/// The refusal for a PostgreSQL call that got no session, `None` for any
/// other failure: no connection was made, or the server answered it with
/// an error (no such database, failed authentication).
pub fn no_session(error: &layerfs_storage::port::PersistenceError) -> Option<SdkRefusal> {
    let layerfs_storage::port::PersistenceError::Refused { status, .. } = error else {
        return None;
    };
    let message = match status.as_str() {
        "Closed" => NO_CONNECTION,
        "Rejected" => "the server refused the session: the database does not exist, or the user or password is wrong",
        _ => return None,
    };
    Some(refused("Unavailable", message))
}

/// A held session's open (#819 P-B) that the server refused before a
/// session existed: a server restarting or down after the held sessions
/// were lost, a dropped database or a changed login. Its engine text
/// (`Store open: ... Refused { status: "Rejected" }`, or `"Closed"` when
/// no connection was made) is said plainly with the check to run; the
/// code and the outcome stay as they are (a definite failure: nothing of
/// the call was sent, nothing was committed, nothing is resent). The
/// message names no address or login. Any other refusal is returned as
/// it is.
pub(crate) fn new_session_refused(store: &str, refusal: SdkRefusal) -> SdkRefusal {
    use layerfs_storage::port::PersistenceError::Refused;
    let status = |status: &str| {
        Refused {
            status: status.to_owned(),
        }
        .to_string()
    };
    let said = if refusal.message.ends_with(&status("Rejected")) {
        "the PostgreSQL server refused a new session (it may be restarting, or the database, user or password changed)"
    } else if refusal.message.ends_with(&status("Closed")) {
        "no new session to the PostgreSQL server could be made (it may be restarting or unreachable)"
    } else {
        return refusal;
    };
    let fix = format!(
        "layerfs store get {} --with live",
        layerfs_home::reply::outcome::shell_word(store)
    );
    let message = format!("{said}; nothing was sent and nothing was committed");
    layerfs_home::reply::outcome::with_fix(SdkRefusal { message, ..refusal }, fix)
}

/// A mount's refusal by Sandbox `sandbox`'s daemon of Store `store` that could
/// make no session to its PostgreSQL server
/// (Ephemeral-AI-Lab/layerfs#1277): the server refused the login or no
/// connection was made. Its engine text is said plainly, `Unavailable`, with
/// the check to run; it names no address or login. Any other refusal is
/// returned as it is, one whose outcome is not known (`attempted`) too.
pub fn daemon_session_refused(sandbox: &str, store: &str, refusal: SdkRefusal) -> SdkRefusal {
    use layerfs_storage::port::PersistenceError::Refused;
    if refusal.code != "Failed" || refusal.detail.get_bool("attempted") {
        return refusal;
    }
    let said = |status: &str| {
        let status = status.to_owned();
        let error = Refused { status };
        refusal.message.contains(&format!("{error:?}"))
    };
    let why = if said("Rejected") {
        "the server refused its login (it may be restarting, or the database, user or password changed)"
    } else if said("Closed") {
        "it could not reach the server (it may be restarting, or be unreachable from there)"
    } else {
        return refusal;
    };
    let message = format!(
        "nothing was mounted: the daemon of PostgreSQL Store {store} in Sandbox {sandbox} has no session: {why}"
    );
    let fix = format!(
        "layerfs store get {} --with live",
        layerfs_home::reply::outcome::shell_word(store)
    );
    let refusal = SdkRefusal {
        code: "Unavailable".to_owned(),
        message,
        ..refusal
    };
    layerfs_home::reply::outcome::with_fix(refusal, fix)
}

/// How [`no_session`] says that no connection was made.
const NO_CONNECTION: &str = "no connection to the server was made (it refused the connection, did not answer, or closed it)";

/// Whether a PostgreSQL refusal's `message` says that no connection to
/// the server was made at all: the name did not resolve, nothing listened
/// or nothing answered in time (the client's `error connecting to server`
/// and `timeout waiting for server`, a silent dial's limit, or
/// [`no_session`]'s words). A server that answered (a refused login, a
/// missing database, any other error it sent) was reached: `false`. The
/// one case where a machine's loopback hint can help.
pub fn not_connected(message: &str) -> bool {
    [
        NO_CONNECTION,
        "error connecting to server",
        "timeout waiting for server",
        "the server did not answer within",
        "the dial could not be started",
    ]
    .iter()
    .any(|said| message.contains(said))
}

/// The binding key the LayerFS schema `schema` records.
fn binding(selection: &layerfs_persistence::PostgresSelection) -> Result<Vec<u8>, SdkRefusal> {
    let schema = &selection.schema;
    (layerfs_persistence::PostgresHandles::binding(selection)).map_err(|error| {
        no_session(&error).unwrap_or_else(|| {
            let said = crate::words::persistence(&error);
            refused("Failed", format!("reading schema {schema}: {said}"))
        })
    })
}

/// The PostgreSQL Store a mount's daemon opens (#506), or None when the
/// call's Store is not one. The URL is the call's (`postgresql.url`) and goes
/// only into the daemon's private config. Nothing is read here: the daemon's
/// open checks the Store, and its bind finds the project.
pub fn sandbox_store(open: &OpenArgs) -> Result<Option<layerfs_protocol::DaemonStore>, SdkRefusal> {
    if !stores::postgresql(open)? {
        return Ok(None);
    }
    let identity = stores::identity(open)?;
    let Kind::Postgresql {
        schema,
        synchronous_commit,
    } = identity.kind
    else {
        return Err(refused("InvalidInput", "not a PostgreSQL Store"));
    };
    // the caller resolved the URL and rewrote it for the Sandbox's machine
    // (#535 §7.4); the daemon dials the same server as this side
    let url = url_of(open.postgresql.as_ref().and_then(|p| p.url.as_deref()))?.to_owned();
    Ok(Some(layerfs_protocol::DaemonStore::Postgres {
        url,
        blob_config: open
            .postgresql
            .as_ref()
            .and_then(|pg| pg.blob_config.clone()),
        schema,
        synchronous_commit,
        authority: layerfs_protocol::StoreAuthority {
            binding: identity.binding,
            cursor_key: identity.cursor_key,
        },
    }))
}

/// A PostgreSQL server's status at `url`, for `schemas`: one connection, made
/// once: `{ reachable: true, serverVersion, latencyMs, latencyUs, schemas: {
/// name: bytes | null } }` (null for a schema the server lacks), or, when
/// the server is not reached or refuses the login, `{ reachable: false,
/// error: { code: Unavailable | Denied, message } }`. A failed query after
/// connecting is refused `Failed`.
pub fn status(url: &str, schemas: &[String]) -> Outcome {
    use layerfs_persistence::PostgresStatusError as E;
    use layerfs_protocol::sdk::SdkValue;
    let unreached = |code: &str, message: String| {
        SdkValue::map([
            ("reachable", SdkValue::Bool(false)),
            (
                "error",
                SdkValue::map([
                    ("code", SdkValue::text(code)),
                    ("message", SdkValue::text(message)),
                ]),
            ),
        ])
    };
    match layerfs_persistence::postgresql_status(url, schemas) {
        Ok(status) => Ok(SdkValue::map([
            ("reachable", SdkValue::Bool(true)),
            ("serverVersion", SdkValue::text(status.server_version)),
            (
                "latencyMs",
                SdkValue::Int(status.latency.as_millis() as i64),
            ),
            (
                "latencyUs",
                SdkValue::Int(status.latency.as_micros() as i64),
            ),
            (
                "schemas",
                SdkValue::Map(
                    status
                        .schemas
                        .into_iter()
                        .map(|(name, bytes)| {
                            (
                                name,
                                bytes.map_or(SdkValue::Null, |b| SdkValue::Int(b as i64)),
                            )
                        })
                        .collect(),
                ),
            ),
        ])),
        Err(error @ E::Unreachable(..)) => Ok(unreached("Unavailable", error.to_string())),
        Err(error @ E::Denied(..)) => Ok(unreached("Denied", error.to_string())),
        Err(error @ E::Failed(_)) => Err(refused("Failed", error.to_string())),
    }
}

/// The open service of a PostgreSQL Store, from the call's
/// `postgresql: { url }` and the Store's record (#506).
pub fn open_postgres(
    postgresql: Option<&PgSelection>,
    identity: &Identity,
    template: &Path,
) -> Result<StoreService, SdkRefusal> {
    open_postgres_held(postgresql, identity, template)
}

/// A host worker's held writable service (#819 P-B writes): opened as
/// [`open_postgres`] does, the copy of the URL made for it overwritten
/// after; the service's own copies hold the login while it stays open.
pub(crate) fn open_postgres_held(
    postgresql: Option<&PgSelection>,
    identity: &Identity,
    template: &Path,
) -> Result<StoreService, SdkRefusal> {
    let (url, schema, sync) = resolve_postgres(postgresql, identity)?;
    let mut chosen = selection(url, schema, sync);
    if let Some(pg) = postgresql {
        pg.configure(&mut chosen)?;
    }
    let opened =
        StoreService::open_postgres(&chosen, &identity.binding, identity.cursor_key, template);
    layerfs_home::secret::wipe::text(std::mem::take(&mut chosen.url));
    opened.map_err(open_refusal)
}

/// The fresh command's Store-call session, Full-checked once at open.
pub(crate) fn open_read_only(
    postgresql: Option<&PgSelection>,
    identity: &Identity,
    next: Option<(&str, &SdkValue)>,
) -> Result<StoreService, SdkRefusal> {
    let (url, schema, sync) = resolve_postgres(postgresql, identity)?;
    let mut chosen = selection(url, schema, sync);
    if let Some(pg) = postgresql {
        pg.configure(&mut chosen)?;
    }
    let opened = StoreService::open_postgres_read_only(
        &chosen,
        &identity.binding,
        identity.cursor_key,
        next,
    );
    // this copy of the URL may hold the login (#819 P-B)
    layerfs_home::secret::wipe::text(std::mem::take(&mut chosen.url));
    opened.map_err(open_refusal)
}

fn resolve_postgres<'a>(
    postgresql: Option<&'a PgSelection>,
    identity: &'a Identity,
) -> Result<(&'a str, &'a str, &'a str), SdkRefusal> {
    let Kind::Postgresql {
        schema,
        synchronous_commit,
    } = &identity.kind
    else {
        return Err(refused("InvalidInput", "not a PostgreSQL Store"));
    };
    let url = postgresql
        .and_then(|given| given.url.as_deref())
        .ok_or_else(|| {
            refused(
                "InvalidInput",
                "a PostgreSQL Store call needs postgresql.url (passed per call, never stored)",
            )
        })?;
    Ok((url, schema, synchronous_commit))
}
