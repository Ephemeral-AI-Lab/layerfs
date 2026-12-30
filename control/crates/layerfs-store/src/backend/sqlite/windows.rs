//! The local NTFS Store and project authority for the Windows NFS route.
//! All selections are explicit. Never adopt a worker's Store, sweep an
//! unfinished entry or fall back to a different machine or profile.
#[path = "windows_fork.rs"]
mod branch;
#[path = "windows_project.rs"]
mod project;
pub use branch::fork;
pub(crate) use branch::get_commit;
#[path = "windows_loss.rs"]
mod loss;
pub use loss::MountCustody;
#[path = "windows_registration.rs"]
mod registration;
pub use project::{init, installed, installed_with_custody};
pub use registration::{consume_cli_drain, release_cli_loss, CliRegistration, ReleasedCliMount};

use crate::admin::record::store::{StoreKind, StoreRecord, PROFILE};
use layerfs_history::HistoryCatalogConfig;
use layerfs_home::{
    disk::{self, paths},
    lock::home,
    names::StoreName,
    record::token::random,
    reply::{
        outcome::{refused, Outcome},
        time,
    },
};
use layerfs_os::windows_store::{Directory, Record, Store};
use layerfs_persistence::{PersistenceConfig, SqlitePersistenceProfile, StoreSelection};
use layerfs_project::store::{CreateRequest, ProjectApi};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_storage::StoragePolicy;
use std::{
    io,
    path::{Path, PathBuf},
};

const ROUTE: &str = "windows-nfs";
const MACHINE: &str = "native";
type Result<T> = std::result::Result<T, SdkRefusal>;

fn invalid() -> SdkRefusal {
    refused(
        "InvalidInput",
        "expected a matching native Windows Normal Store record",
    )
}
fn private(error: io::Error) -> SdkRefusal {
    match error.kind() {
        io::ErrorKind::AlreadyExists => {
            refused("Exists", "the Store or project directory already exists")
        }
        io::ErrorKind::NotFound => refused("NotFound", "missing local Store or project"),
        _ => refused(
            "Unsupported",
            "expected unaliased private local NTFS with inheritable user access",
        ),
    }
}

fn selection(file: &Path) -> StoreSelection {
    StoreSelection::Sqlite(
        PersistenceConfig::sqlite(file).with_sqlite_profile(SqlitePersistenceProfile::Normal),
    )
}

/// Create one private Normal Store. A partial creation retains its directory.
pub fn create(home: &Path, name: &StoreName) -> Outcome {
    let name = name.as_str();
    let _lock = home::take(home)?;
    let dir = paths::store_dir(home, name);
    let parent = dir.parent().ok_or_else(invalid)?;
    disk::private_dir(parent)?;
    let binding = random()?;
    let cursor = random()?;
    let _dir = Directory::create(&dir).map_err(private)?;
    let file = paths::store_file(home, name);
    let request = CreateRequest {
        store: selection(&file),
        policy: StoragePolicy::frozen_default(),
        catalog: HistoryCatalogConfig {
            binding_key: binding.to_vec(),
            cursor_key: cursor,
            incarnation: 1,
        },
    };
    let sealed = ProjectApi::new().create_store(request).map_err(|_| {
        refused(
            "Unresolved",
            "Store creation did not finish. Preserve the directory and examine the result before further operations",
        )
    })?;
    let version = sealed.sqlite_version;
    let record = StoreRecord::from_record(
        name,
        SdkValue::map([
            ("name", SdkValue::text(name)),
            ("kind", SdkValue::text("sqlite")),
            ("binding", SdkValue::Bytes(binding.to_vec())),
            ("cursor", SdkValue::Bytes(cursor.to_vec())),
        ]),
    )
    .created_on(MACHINE)
    .with("route", SdkValue::text(ROUTE))
    .with("sqlite", SdkValue::text(&version));
    let created = record.to_record().get_int("created").ok_or_else(invalid)?;
    let _store = Store::open(&file).map_err(private)?;
    let record_path = paths::store_record(home, name);
    let _slot = Directory::fresh(&record_path).map_err(private)?;
    record
        .write(home)
        .and_then(|()| Record::pin(&record_path).map_err(private))
        .map_err(|_| {
            refused(
                "Unresolved",
                "the Store is sealed but the private Store record is unconfirmed. Retain both files",
            )
        })?;
    Ok(SdkValue::map([
        ("outcome", SdkValue::text("created")),
        ("store", SdkValue::text(name)),
        ("engine", SdkValue::text("sqlite")),
        ("machine", SdkValue::text(MACHINE)),
        ("profile", SdkValue::text(PROFILE)),
        ("sqlite_version", SdkValue::text(version)),
        ("created_at", SdkValue::text(time::iso(created))),
    ]))
}

struct Local {
    file: PathBuf,
    binding: Vec<u8>,
    cursor: [u8; 32],
    _record: Record,
    _store: Store,
}

impl Local {
    fn open(home: &Path, name: &StoreName) -> Result<Self> {
        let name = name.as_str();
        let pin = Record::pin(&paths::store_record(home, name)).map_err(private)?;
        let record = StoreRecord::of(home, name)?;
        // A live add can postdate creation. Its SQLite version need not
        // match the version that originally created the Store.
        let version = record.text("sqlite").ok_or_else(invalid)?;
        if record.kind()? != StoreKind::Sqlite
            || record.field("v") != Some(&SdkValue::Int(disk::RECORD_VERSION))
            || record
                .field(crate::admin::record::store::LEFTOVERS)
                .is_some()
            || version.is_empty()
            || version.len() > 64
            || !version.bytes().all(|byte| byte.is_ascii_graphic())
            || record.text("name") != Some(name)
            || record.text("machine") != Some(MACHINE)
            || record.text("route") != Some(ROUTE)
            || record.text("profile") != Some(PROFILE)
            || record.field("op").is_some()
        {
            return Err(invalid());
        }
        let binding = record
            .binding()
            .filter(|key| key.len() == 32)
            .ok_or_else(invalid)?
            .to_vec();
        let Some(SdkValue::Bytes(cursor)) = record.field("cursor") else {
            return Err(invalid());
        };
        let cursor: [u8; 32] = cursor.as_slice().try_into().map_err(|_| invalid())?;
        if binding == [0; 32] || cursor == [0; 32] {
            return Err(invalid());
        }
        let file = paths::store_file(home, name);
        let store = Store::open(&file).map_err(private)?;
        store.sidecars().map_err(private)?;
        Ok(Self {
            file,
            binding,
            cursor,
            _record: pin,
            _store: store,
        })
    }
}
