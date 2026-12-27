//! Single-use Windows daemon setup, carried on the inherited anonymous pipe.
//! Unlike a Sandbox setup, this opens an already installed local database
//! or a PostgreSQL Store. No installer, socket address or fallback.
use super::{
    install::ControlError,
    store::{DaemonStore, StoreAuthority},
};
use crate::wire::{Reader, Writer};

const MAGIC: &[u8] = b"LFSWIN01";

/// An opening decision made by the caller. Never put this record in a
/// command line, the environment or an endpoint file.
pub struct WindowsSetup {
    /// Location and, for PostgreSQL, the resolved credentials and authority.
    pub store: DaemonStore,
    /// Only SQLite needs a separate authority (no volume manifest).
    pub local: Option<StoreAuthority>,
}
impl WindowsSetup {
    /// Upper bound on bytes the receiver may buffer.
    pub const LIMIT: usize = crate::wire::LIMIT;
    /// Check the selected provider and authority before a local open.
    pub fn check(&self) -> Result<(), ControlError> {
        self.store.valid()?;
        match (&self.store, &self.local) {
            (DaemonStore::Sqlite { install: None, .. }, Some(a))
                if a.binding.len() == 32 && a.cursor_key != [0; 32] =>
            {
                Ok(())
            }
            (DaemonStore::Postgres { schema, .. }, None) if schema == "layerfs" => Ok(()),
            _ => Err(ControlError("Windows daemon Store authority")),
        }
    }
    /// Encode once, before launching the child.
    pub fn encode(&self) -> Result<Vec<u8>, ControlError> {
        self.check()?;
        let mut w = Writer::new(MAGIC);
        self.store.encode(&mut w)?;
        if let Some(a) = &self.local {
            w.blob(&a.binding)?;
            w.put(&a.cursor_key)?;
        }
        Ok(w.0)
    }
    /// Reject partial, oversized, mixed or trailing input before opening anything.
    pub fn decode(bytes: &[u8]) -> Result<Self, ControlError> {
        let mut r = Reader::new(bytes, MAGIC)?;
        let store = DaemonStore::decode(&mut r)?;
        let local = if matches!(store, DaemonStore::Sqlite { .. }) {
            Some(StoreAuthority {
                binding: r.blob(32)?.to_vec(),
                cursor_key: r.array()?,
            })
        } else {
            None
        };
        r.finish()?;
        let setup = Self { store, local };
        setup.check()?;
        Ok(setup)
    }
}
