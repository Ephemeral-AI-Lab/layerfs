//! A host directory a Sandbox's private root binds (#535 §6.3): the side
//! root's whole `store/` folder (records layout 4), read-write at
//! [`crate::SANDBOX_STORE`], so the daemon of every sqlite Store on this
//! side finds its file there; a PostgreSQL Store's daemon uses none of it.
#[cfg(unix)]
use crate::RuntimeError;
use std::path::PathBuf;
#[cfg(unix)]
use std::path::{Component, Path};

/// One host directory, seen inside a Sandbox at `guest`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Bind {
    /// The host directory, absolute.
    pub host: PathBuf,
    /// Where the Sandbox sees it, absolute.
    pub guest: PathBuf,
    /// Writable; otherwise bound read-only.
    pub read_write: bool,
}

#[cfg(unix)]
impl Bind {
    /// The Stores' bind: the side root's `store/` folder `stores`, whose
    /// `<name>/store.sqlite` is sqlite Store `<name>`'s file, read-write at
    /// [`crate::SANDBOX_STORE`]. It is the same directory, so SQLite's WAL
    /// and the writers' directory lock see the same inode as every other
    /// opener on this kernel. Refuses a relative path, `.` or `..`, or `/`.
    pub fn stores(stores: &Path) -> Result<Self, RuntimeError> {
        let plain = stores.is_absolute()
            && stores != Path::new("/")
            && !(stores.components())
                .any(|c| matches!(c, Component::ParentDir | Component::CurDir));
        if !plain {
            return Err(RuntimeError::Protocol("namespaces Stores folder"));
        }
        Ok(Self {
            host: stores.to_owned(),
            guest: PathBuf::from(crate::SANDBOX_STORE),
            read_write: true,
        })
    }
}
