//! What `store get --with live` reads beside the Store crate's own `live`
//! section (layerfs-project#227 §5): the retained done operator-audit of a
//! sqlite Store (`gc_audit`, which left the doctor). Read where the Store
//! lives, without changing a row: this process for a Store on a machine
//! whose calls run here, else its machine's worker (`store.diagnose`, its
//! shallow cut `schema`, which carries the page).
use layerfs_home::disk::paths;
use layerfs_home::reply::outcome::refused;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_store::admin::record::identity::{self, Identity};
use layerfs_store::admin::record::store::{StoreRecord, StoreRef};
use layerfs_store::admin::route::executor::{self, Executor};
use std::path::Path;
use std::time::{Duration, Instant};

/// The rows of the audit's first page a `get` shows.
const PAGE: u32 = 16;

/// The `gc_audit` section of Store `name`: the first page of its retained
/// done operator-audit rows, `{ items, .. }` as the Store answers it
/// (preview and admission filter them; nothing here changes them). Null for
/// a PostgreSQL Store, which keeps no such audit, and when it could not be
/// read (its record, its machine or its worker did not answer).
pub fn gc_audit(home: &Path, name: &str) -> SdkValue {
    match read(home, name) {
        Ok(page) if matches!(page.get("items"), Some(SdkValue::List(_))) => page,
        _ => SdkValue::Null,
    }
}

fn read(home: &Path, name: &str) -> Result<SdkValue, SdkRefusal> {
    let record = StoreRecord::of(home, name)?;
    let StoreRef::Sqlite { machine, .. } = record.store_ref()? else {
        return Err(refused(
            "Unsupported",
            "a PostgreSQL Store keeps no done audit",
        ));
    };
    let identity = identity::identity_in(&record)?;
    match executor::on_machine_read(home, machine)? {
        Executor::Local => layerfs_store::backend::sqlite::diagnostic::done_audit(
            &paths::store_file(home, name),
            &identity,
            0,
            PAGE,
        ),
        Executor::Worker(_) => {
            let cut = remote(home, name, machine, &identity)?;
            cut.get("gc_audit")
                .cloned()
                .ok_or_else(|| refused("Failed", "the worker answered no done audit"))
        }
    }
}

/// The worker's shallow cut of Store `name` on machine `machine`: one
/// diagnostic connection within 5 s, nothing resent.
fn remote(
    home: &Path,
    name: &str,
    machine: &str,
    identity: &Identity,
) -> Result<SdkValue, SdkRefusal> {
    use layerfs_machine::route::{diagnostic_connect, Endpoint};
    let saved = layerfs_home::secret::keys::worker_secret(home, machine)?
        .ok_or_else(|| refused("Unavailable", "it records no worker endpoint"))?;
    let endpoint = Endpoint {
        address: saved.address,
        secret: saved.secret,
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    let connection = diagnostic_connect(&endpoint, deadline)?;
    let args = SdkValue::map([
        ("store", SdkValue::text(name)),
        ("binding", SdkValue::Bytes(identity.binding.clone())),
        ("cursor", SdkValue::Bytes(identity.cursor_key.to_vec())),
        ("cut", SdkValue::text("schema")),
        ("heads", SdkValue::Bool(false)),
        ("timeout_ms", SdkValue::Int(5000)),
    ]);
    connection.diagnose_store(args, Some(deadline), &mut |_| Ok(()))
}
