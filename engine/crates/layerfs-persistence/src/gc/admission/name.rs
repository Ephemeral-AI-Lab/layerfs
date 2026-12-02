//! The kind-5 name key (design D, #848 §6.5).
//!
//! A named registration takes the key shared, re-reads its own side's
//! `record.json` under it, then inserts and commits; the sweep takes the same
//! key exclusively across its record check, its fresh per-generation Store
//! read, its phase marker and its deletes. The key is
//! `hash(catalog, sandbox)`: the framing names the Sandbox only, never the
//! machine or the generation, so a placed and a place-less registration of one
//! name meet the sweep at the same key.
//!
//! PostgreSQL has session advisory keys, and the key is one of them
//! ([`super::advisory::session_lock`], all-or-none in one statement, taken as a
//! try so the opposite mode is `Busy`, never a wait). SQLite has no advisory
//! keys, so the key is a `flock` on `<Store directory>/gc-name.lock`: the one
//! directory both the Store daemon (which registers) and the sweep open. It is
//! deliberately **not** the home's `.reconcile` lock: on docker the worker's
//! daemon runs in another container and cannot see a home file. If a
//! deployment does not share the Store directory between the daemon and the
//! sweep, this backend cannot close design D and A's single-writer seal is the
//! fallback (design-d.md §5 condition 3).
use super::intents::{advisory_key, session_lock, session_unlock, NAME_KIND};
use crate::backend::Engine;
use crate::history::provider::HistoryProvider;
use layerfs_history::error::{HistoryError, HistoryResult};
use layerfs_history::GcNameKey;
use std::sync::Arc;

/// The name key's file stem inside the SQLite Store directory: one file per
/// name key. A `.lock` name is outside every pack and sidecar the Store opens.
pub(crate) const LOCK_FILE: &str = "gc-name";

/// What holds the key: a PostgreSQL session level, or the SQLite open file
/// description the `flock` is attached to.
enum Held {
    Postgres {
        /// The session whose statement took the key. Kept so the release runs
        /// on the same connection (`Session::ready_pinned`); a reopen frees it
        /// with the connection.
        session: Arc<crate::backend::postgresql::session::connection::Session>,
        /// The one key, as `session_lock` returned it held.
        keys: Vec<crate::backend::postgresql::session::connection::SessionKey>,
        /// The connection epoch the key was taken at.
        epoch: u64,
    },
    Sqlite {
        /// The lock file, open for the life of the key. A `flock` is held per
        /// open file description and released when the last descriptor closes
        /// or the process ends, so a crash never leaves the name locked.
        file: std::fs::File,
    },
}

/// One held kind-5 name key.
pub(crate) struct NameGate(Held);

impl GcNameKey for NameGate {
    fn release(self: Box<Self>) -> HistoryResult<()> {
        let mut this = self;
        this.0.release()
    }
}

impl Drop for NameGate {
    fn drop(&mut self) {
        // A ticket dropped without an explicit release (an error path) gives
        // the key back best effort: the safety of the deletes never depends on
        // a caller remembering, and the next take finds the key free.
        let _ = self.0.release();
    }
}

impl Held {
    fn release(&mut self) -> HistoryResult<()> {
        match self {
            Self::Postgres {
                session,
                keys,
                epoch,
            } => {
                if keys.is_empty() {
                    return Ok(());
                }
                let keys = std::mem::take(keys);
                session_unlock(session, &keys, Some(*epoch))
            }
            Self::Sqlite { file } => {
                unlock_file(file);
                Ok(())
            }
        }
    }
}

/// Takes the name key of Sandbox `sandbox`: shared for every named
/// registration, exclusive for the sweep. Both are tries: meeting the opposite
/// mode is [`HistoryError::Busy`], never a wait, so a hung sweep cannot delay a
/// mount and a mount cannot delay a sweep.
///
/// # Errors
///
/// [`HistoryError::Busy`] when the opposite mode is held, and the backend's own
/// refusal (a `StaleStore`, a pooled PostgreSQL connection) as it is.
pub(crate) fn take(
    provider: &HistoryProvider,
    sandbox: &str,
    exclusive: bool,
) -> HistoryResult<NameGate> {
    if sandbox.is_empty() {
        // No name, no key: a registration that names no Sandbox is not one of
        // the named registrations the sweep excludes.
        return Err(HistoryError::InvalidInput("GC name key"));
    }
    match &provider.engine {
        Engine::Postgres(session) => {
            let id = sandbox.as_bytes().to_vec();
            let keys = vec![(NAME_KIND, id, !exclusive)];
            let (held, epoch) =
                session_lock(session, provider.catalog_id, &keys).map_err(|error| match error {
                    HistoryError::StaleStore | HistoryError::Unsupported(_) => error,
                    _ => HistoryError::Busy,
                })?;
            Ok(NameGate(Held::Postgres {
                session: Arc::clone(session),
                keys: held,
                epoch,
            }))
        }
        Engine::Sqlite(session) => Ok(NameGate(Held::Sqlite {
            // One file per name: the Store directory is one flock namespace,
            // and two Sandboxes' keys must never exclude each other.
            file: lock_file(
                &session.path,
                advisory_key(provider.catalog_id, NAME_KIND, sandbox.as_bytes()),
                exclusive,
            )?,
        })),
    }
}

/// Opens `<Store directory>/gc-name-<key>.lock` and takes the shared or
/// exclusive `flock` without waiting: `Busy` when another open file
/// description holds the other mode. One file per name key, so two Sandboxes
/// never exclude each other.
fn lock_file(store: &std::path::Path, key: i64, exclusive: bool) -> HistoryResult<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let directory = match store.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => std::path::PathBuf::from("."),
    };
    let path = directory.join(format!("{LOCK_FILE}-{:016x}.lock", key as u64));
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&path)
        .map_err(|_| HistoryError::Busy)?;
    match flock_try(&file, exclusive) {
        Ok(true) => Ok(file),
        // Contention is the retryable `Busy` the design names; any other
        // failure has no safer answer than the same retry (the key is not
        // held, so nothing was admitted under it).
        Ok(false) | Err(_) => Err(HistoryError::Busy),
    }
}

/// Takes the `flock` without waiting: `Ok(true)` held, `Ok(false)` another
/// open file description holds the other mode, `Err` any other failure.
#[allow(deprecated)] // nix's consuming `Flock` is not used here
fn flock_try(file: &std::fs::File, exclusive: bool) -> std::io::Result<bool> {
    use nix::fcntl::{flock, FlockArg};
    let arg = if exclusive {
        FlockArg::LockExclusiveNonblock
    } else {
        FlockArg::LockSharedNonblock
    };
    match flock(std::os::unix::io::AsRawFd::as_raw_fd(file), arg) {
        Ok(()) => Ok(true),
        Err(nix::errno::Errno::EWOULDBLOCK) => Ok(false),
        Err(errno) => Err(std::io::Error::from(errno)),
    }
}

/// Gives the SQLite key back explicitly: a child forked meanwhile shares the
/// open file description until its `exec`, so closing alone would leave it held.
#[allow(deprecated)] // nix's consuming `Flock` is not used here
fn unlock_file(file: &std::fs::File) {
    let _ = nix::fcntl::flock(
        std::os::unix::io::AsRawFd::as_raw_fd(file),
        nix::fcntl::FlockArg::Unlock,
    );
}

/// The kind-5 hashed key of one name, for tests that compare two names.
pub fn name_key(catalog: layerfs_history::CatalogId, sandbox: &str) -> i64 {
    advisory_key(catalog, NAME_KIND, sandbox.as_bytes())
}
