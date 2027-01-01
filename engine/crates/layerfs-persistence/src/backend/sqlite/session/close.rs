//! Connection custody at the last Session close, including quarantined owners.
use super::connection::State;
use crate::backend::sqlite::lane::writer_admission::Writer;
use rusqlite::config::DbConfig;
use rusqlite::Connection;
use std::ops::Deref;
use std::path::Path;

/// Allows checked seal and last-owner Drop to close before releasing admission.
pub(crate) struct ConnectionSlot(Option<Connection>);

impl ConnectionSlot {
    pub(crate) fn new(connection: Connection) -> Self {
        Self(Some(connection))
    }

    pub(crate) fn take(&mut self) -> Option<Connection> {
        self.0.take()
    }

    pub(crate) fn restore(&mut self, connection: Connection) {
        self.0 = Some(connection);
    }

    fn is_closed(&self) -> bool {
        self.0.is_none()
    }
}

impl Deref for ConnectionSlot {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        self.0.as_ref().expect("live Session connection")
    }
}

impl State {
    /// Ends SQLite's custody of a quarantined connection while the calling
    /// thread holds the Store's writer lane (finding #2). `sqlite3_close`
    /// rolls back any transaction the uncertain attempt left open and frees
    /// SQLite's file locks, so the lane can be released to other processes;
    /// nothing is replayed and the Session stays quarantined, refusing every
    /// later call before it touches the connection. The checkpoint thread's
    /// connection may now be SQLite's last, and it closes without the lane,
    /// so it is told to close without checkpointing or removing `-wal`/`-shm`.
    /// `true`: SQLite holds no transaction for this State. `false`: the close
    /// was refused with a transaction still open, and the caller keeps the
    /// lane. (rusqlite flushes its statement cache first and every statement
    /// or BLOB handle borrows the connection, so an owned connection has
    /// nothing left for SQLite to refuse the close on.)
    pub(crate) fn close_quarantined(
        &mut self,
        background: Option<&super::checkpointer::Checkpointer>,
    ) -> bool {
        debug_assert!(self.quarantined);
        let Some(connection) = self.connection.take() else {
            return true;
        };
        if let Some(background) = background {
            background.close_quietly();
        }
        match connection.close() {
            Ok(()) => true,
            Err((connection, _)) => {
                let idle = connection.is_autocommit();
                self.connection.restore(connection);
                idle
            }
        }
    }
}

impl Drop for State {
    fn drop(&mut self) {
        if self.connection.is_closed() {
            return;
        }
        let writer = match (self.writer_hold.take(), &self.close_lane) {
            // An uncertain transaction already owns the lane. Taking it again
            // through an independent directory descriptor would deadlock.
            (Some(writer), _) => Some(writer),
            // A read-only connection, or a diagnostic one that found the Store
            // held, cannot checkpoint or remove the WAL and SHM files, so its
            // close takes no lane.
            (None, None) => None,
            // A writable close, and a diagnostic one that found the Store
            // unheld, wait for the lane like any write: the close may be
            // SQLite's last, which checkpoints and removes the WAL and SHM
            // files that a pull's verify and a restore's in-use check rely on
            // ([`close_under_lane`]).
            (None, Some(path)) => {
                if let Some(connection) = self.connection.take() {
                    close_under_lane(connection, path);
                }
                return;
            }
        };
        // The background connection has already ended; a writable close that
        // holds the lane may be SQLite's last and checkpoint/delete the WAL
        // and SHM files.
        drop(self.connection.take());
        drop(writer);
    }
}

/// Closes `connection`, which may be SQLite's last and so checkpoint and
/// remove the WAL and SHM files, under the writer lane of the Store at
/// `path`: a writable Session's last close, and a diagnostic open's that
/// found the Store unheld (`connection.rs` `unheld`). It waits for the lane
/// like any write. If the wait itself fails (interrupted, or the Store's
/// directory cannot be opened), SQLite's checkpoint-on-close is turned off
/// first, so the close takes no exclusive lock and removes nothing; there is
/// no second attempt at the lane. If even that fails, nothing can report it:
/// the connection is kept until process exit rather than tear the WAL down
/// unadmitted.
pub(crate) fn close_under_lane(connection: Connection, path: &Path) {
    let writer = match Writer::acquire(path) {
        Ok(writer) => Some(writer),
        Err(_) => {
            let quiet = connection.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true);
            if quiet.is_err() {
                std::mem::forget(connection);
                return;
            }
            None
        }
    };
    drop(connection);
    drop(writer);
}

impl super::connection::Session {
    /// Consumes this Session for a consuming compaction handoff: ends the
    /// checkpointer first, closes the main connection under the already held
    /// writer lane (placed into `State` so close never re-acquires it), drops
    /// Store S (`lifetime`), and returns the still-held writer lane.
    pub(crate) fn close_for_handoff(mut self, writer: Writer) -> Writer {
        drop(self.background.take());
        let slot = self.state;
        let mut state = slot.into_inner().unwrap_or_else(|p| p.into_inner());
        drop(state.connection.take());
        drop(state);
        drop(self.lifetime);
        writer
    }
}
