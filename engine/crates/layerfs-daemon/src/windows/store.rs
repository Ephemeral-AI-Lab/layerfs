//! One opener for local CLI operations and native daemon bootstrap.
use super::{local::read, Directory, Result};
use layerfs_persistence::{
    PersistenceConfig, PostgresSelection, SqlitePersistenceProfile, StoreSelection,
    SynchronousCommit,
};
use layerfs_protocol::{provision::windows::WindowsSetup, DaemonStore, StoreAuthority, StoreKind};
use layerfs_win32::private;
use std::path::Path;

pub struct Store {
    pub selection: StoreSelection,
    pub binding: Vec<u8>,
    pub cursor: [u8; 32],
}

pub fn postgres(url: String, schema: String, sync: &str) -> Result<PostgresSelection> {
    let setting = match sync {
        "off" => SynchronousCommit::Off,
        "local" => SynchronousCommit::Local,
        "remote_write" => SynchronousCommit::RemoteWrite,
        "on" => SynchronousCommit::On,
        "remote_apply" => SynchronousCommit::RemoteApply,
        _ => {
            return Err(
                "expected synchronous_commit off, local, remote_write, on or remote_apply".into(),
            )
        }
    };
    Ok(PostgresSelection::new(url, schema).with_synchronous_commit(setting))
}

impl Store {
    pub fn from_setup(setup: WindowsSetup) -> Result<Self> {
        setup.check()?;
        let (selection, authority) = match setup.store {
            DaemonStore::Sqlite { locator, .. } => (
                StoreSelection::Sqlite(
                    PersistenceConfig::sqlite(locator)
                        .with_sqlite_profile(SqlitePersistenceProfile::Normal),
                ),
                setup.local.ok_or("missing local authority")?,
            ),
            DaemonStore::Postgres {
                url,
                schema,
                synchronous_commit,
                authority,
            } => (
                StoreSelection::Postgres(postgres(url, schema, &synchronous_commit)?),
                authority,
            ),
        };
        Ok(Self {
            selection,
            binding: authority.binding,
            cursor: authority.cursor_key,
        })
    }
    pub(super) fn kind(&self) -> StoreKind {
        match &self.selection {
            StoreSelection::Sqlite(_) => StoreKind::Sqlite,
            StoreSelection::Postgres(_) => StoreKind::Postgresql,
        }
    }
    pub(super) fn check_location(&self, home: &Directory, name: &str) -> Result<()> {
        let path = home.directory().join(format!("store-{name}"));
        let (kind, current) = identity(&path)?;
        if kind != self.kind()
            || current.binding != self.binding
            || current.cursor_key != self.cursor
        {
            return Err("native Store identity changed".into());
        }
        if let StoreSelection::Sqlite(config) = &self.selection {
            if config.path != path.join("store.sqlite") {
                return Err("unexpected local Store path".into());
            }
        }
        Ok(())
    }
}

const PG_MAGIC: &[u8] = b"LFSPG001";

/// The PostgreSQL record contains only the binding and local cursor key.
/// A separately protected login is bound to it.
pub fn postgres_record(authority: &StoreAuthority) -> Result<Vec<u8>> {
    if !(1..=128).contains(&authority.binding.len()) || authority.cursor_key == [0; 32] {
        return Err("invalid PostgreSQL Store authority".into());
    }
    Ok([PG_MAGIC, &authority.cursor_key, &authority.binding].concat())
}

/// The same private directory cannot stand for two Store types. SQLite
/// continues to use the original 64-byte record, without a migration.
pub fn identity(path: &Path) -> Result<(StoreKind, StoreAuthority)> {
    private::check(path)?;
    if path.join("smb-route").try_exists()? || path.join("smb-pending").try_exists()? {
        return Err("expected a native Store".into());
    }
    let pg = path.join("pg-authority");
    let local = path.join("authority");
    match (pg.try_exists()?, local.try_exists()?) {
        (true, false) if !path.join("store.sqlite").try_exists()? => {
            let record = read(&pg)?;
            let data = record
                .strip_prefix(PG_MAGIC)
                .ok_or("unknown PostgreSQL Store format")?;
            if !(33..=160).contains(&data.len()) {
                return Err("invalid PostgreSQL Store authority".into());
            }
            let authority = StoreAuthority {
                cursor_key: data[..32].try_into()?,
                binding: data[32..].to_vec(),
            };
            if authority.cursor_key == [0; 32] {
                return Err("invalid PostgreSQL cursor key".into());
            }
            Ok((StoreKind::Postgresql, authority))
        }
        (false, true) if !path.join("login.dpapi").try_exists()? => {
            let record = read(&local)?;
            if record.len() != 64 {
                return Err("invalid native Store authority".into());
            }
            Ok((
                StoreKind::Sqlite,
                StoreAuthority {
                    binding: record[..32].to_vec(),
                    cursor_key: record[32..].try_into()?,
                },
            ))
        }
        _ => Err("expected exactly one native Store record".into()),
    }
}
