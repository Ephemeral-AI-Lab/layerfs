//! The worker op `store.diagnose` (layerfs-project#227 §7.1: one worker
//! client per op, both sides here): the shallow cut of a sqlite Store that
//! lives on a worker machine, `cut: schema`, made where its file is. It
//! reaches the file and stops after its id and format, reading no data:
//! `{ found, format, unsupported, busy, identity_error, outdated,
//! schema_error, heads, heads_error, mount_holders, gc_audit }`
//! ([`shallow`]); `gc_audit` is not the doctor's: `store get --with live`
//! reads it through this cut on a worker machine. With
//! `project`, it answers only that project's manifest as the Sandboxes on
//! that machine read it, `{ manifest }` ([`manifest`],
//! Ephemeral-AI-Lab/layerfs#749). Any other cut is refused: the data audits
//! left the doctors (`project doctor --full` with its `project` cut is
//! removed with no alias; S2 adds `verify`).
use crate::doctor::probe::Probe;
use layerfs_home::disk::paths;
use layerfs_home::reply::outcome::{refused, Outcome};
use layerfs_home::reply::values::map_of;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_store::admin::record::identity::{self, Identity};
use std::path::Path;
use std::time::Duration;

/// The one cut the op takes.
pub const CUT: &str = "schema";

/// Asks machine `machine`'s worker for the shallow cut of Store `store`,
/// with `extra` fields (`heads`, `project`): one diagnostic connection
/// within the probe's budget, nothing resent.
pub fn ask(
    probe: &Probe<'_>,
    (store, machine): (&str, &str),
    identity: &Identity,
    extra: Vec<(&str, SdkValue)>,
) -> Result<SdkValue, SdkRefusal> {
    use layerfs_machine::route::{diagnostic_connect, Endpoint};
    let saved = layerfs_home::secret::keys::worker_secret(probe.home, machine)?
        .ok_or_else(|| refused("Unavailable", "it records no worker endpoint"))?;
    let endpoint = Endpoint {
        address: saved.address,
        secret: saved.secret,
    };
    let connect = std::time::Instant::now() + probe.limit(Duration::from_secs(5));
    let connection = diagnostic_connect(&endpoint, connect)?;
    let left = probe.limit(Duration::MAX).as_millis();
    let mut fields = vec![
        ("store", SdkValue::text(store)),
        ("binding", SdkValue::Bytes(identity.binding.clone())),
        ("cursor", SdkValue::Bytes(identity.cursor_key.to_vec())),
        ("cut", SdkValue::text(CUT)),
        (
            "timeout_ms",
            SdkValue::Int(i64::try_from(left).unwrap_or(i64::MAX).max(1)),
        ),
    ];
    fields.extend(extra);
    connection.diagnose_store(map_of(fields), Some(probe.deadline), &mut |_| Ok(()))
}

/// The worker's `store.diagnose` of Store `store` under its fixed root
/// (`cut: schema`; caller paths and leases are not used). Same signature
/// as the op it replaces, so the worker's table switches by its re-export.
pub fn in_worker(
    root: &Path,
    args: SdkValue,
    events: &mut dyn FnMut(SdkValue) -> Result<(), SdkRefusal>,
) -> Outcome {
    let _ = events;
    let name = args
        .get_text("store")
        .ok_or_else(|| refused("InvalidInput", "store required"))?;
    layerfs_home::names::StoreName::parse(name)?;
    if args.get_text("cut") != Some(CUT) {
        return Err(refused(
            "InvalidInput",
            "store.diagnose takes cut: schema (the shallow cut); the data audits left the doctors",
        ));
    }
    if let Some(project) = args.get_text("project") {
        return Ok(SdkValue::map([("manifest", manifest(root, name, project))]));
    }
    let bytes = |key: &str| match args.get(key) {
        Some(SdkValue::Bytes(bytes)) => Ok(bytes.clone()),
        _ => Err(refused("InvalidInput", format!("{key} bytes required"))),
    };
    let identity = Identity {
        kind: identity::Kind::Sqlite,
        binding: bytes("binding")?,
        cursor_key: bytes("cursor")?
            .try_into()
            .map_err(|_| refused("InvalidInput", "cursor width"))?,
    };
    let heads = args.get("heads") == Some(&SdkValue::Bool(true));
    Ok(shallow(&paths::store_file(root, name), &identity, heads))
}

/// The shallow cut of the sqlite file at `path`, as this process or a
/// worker makes it: `found`; `format` from its header
/// ([`super::schema::sqlite_format`]); then one of `unsupported` (this
/// host cannot open a sqlite Store), `busy` (another writer holds the
/// file: neither its id nor its schema was read), `identity_error` (a file
/// of another Store), `outdated` (an older schema version) or
/// `schema_error`; its `heads` (or `heads_error`) only when `heads` and the
/// schema check passed; and `mount_holders`, the Store's live mount
/// admissions, at most 65 rows (or `{ error }`); `gc_audit`, one page of
/// 16 retained `done` audit rows for `store get --with live` (or
/// `{ error }`). Nothing is written.
pub fn shallow(path: &Path, identity: &Identity, heads: bool) -> SdkValue {
    use layerfs_store::backend::sqlite::diagnostic as engine;
    let mut fields = vec![("found", SdkValue::Bool(path.is_file()))];
    if !path.is_file() {
        return map_of(fields);
    }
    fields.push(("format", super::schema::sqlite_format(path)));
    match engine::sqlite_schema(path, identity) {
        Err(error) if error.code == "Unsupported" => {
            fields.push(("unsupported", SdkValue::Text(error.message)));
            return map_of(fields);
        }
        Err(error) if error.code == "Busy" => {
            fields.push(("busy", SdkValue::Text(error.message)));
            return map_of(fields);
        }
        Err(error) => {
            let why = SdkValue::Text(error.message.clone());
            match engine::sqlite_identity(path, identity) {
                Ok(false) => fields.push(("identity_error", why)),
                _ if error.code == layerfs_store::admin::status::state::OLD_STORE => {
                    fields.push(("outdated", why))
                }
                _ => fields.push(("schema_error", why)),
            }
            return map_of(fields);
        }
        Ok(()) if heads => match layerfs_store::backup::copy::heads(path) {
            Ok(now) => fields.push((
                "heads",
                SdkValue::text(layerfs_store::backup::bucket::pieces::hex(&now)),
            )),
            Err(why) => fields.push(("heads_error", SdkValue::Text(why))),
        },
        Ok(()) => {}
    }
    fields.push((
        "mount_holders",
        match engine::mount_holders(path, identity) {
            Ok(rows) => rows,
            Err(error) => SdkValue::map([("error", SdkValue::text(error.message))]),
        },
    ));
    fields.push((
        "gc_audit",
        match engine::done_audit(path, identity, 0, 16) {
            Ok(page) => page,
            Err(error) => SdkValue::map([("error", SdkValue::text(error.message))]),
        },
    ));
    map_of(fields)
}

/// Project `project` of Store `store`'s manifest as a Sandbox under `root`
/// (a home, or a worker's root) reads it
/// (`layerfs_store::data::project::record::discovery::project`):
/// `{ state: complete }`, `{ state: missing }` when there is no record
/// there, or `{ state: incomplete, message }` when its `manifest` is
/// missing or does not decode, or it carries no `installed` Store.
pub fn manifest(root: &Path, store: &str, project: &str) -> SdkValue {
    use layerfs_store::data::project::record::discovery;
    let state = |state: &str, message: Option<String>| {
        SdkValue::map([
            ("state", SdkValue::text(state)),
            ("message", SdkValue::opt_text(message)),
        ])
    };
    match discovery::project(Some(root), Some(store), Some(project)) {
        Ok(found) if found.installed.is_some() => state("complete", None),
        Ok(_) => state(
            "incomplete",
            Some("the project record's `installed` is missing".to_owned()),
        ),
        Err(refusal) if refusal.code == "NoSuchProject" => state("missing", Some(refusal.message)),
        Err(refusal) => state("incomplete", Some(refusal.message)),
    }
}
