//! Runtime SQLite page-cache resizing and release on an open overlay.
use crate::backing::connection::Overlay;
use crate::OverlayResult;

impl Overlay {
    /// Current dynamic SQLite `cache_size` target applied to this overlay
    /// connection, in KiB.
    pub fn pager_kib(&self) -> u32 {
        self.pager_kib.get()
    }

    /// Adjusts this connection's SQLite `PRAGMA cache_size` target to
    /// `-(kib as i64)` (minimum 1 KiB) without mutating overlay database
    /// content or marking overlay writes.
    pub fn set_pager_kib(&self, kib: u32) -> OverlayResult<()> {
        let bounded = kib.max(1);
        if self.pager_kib.get() == bounded {
            return Ok(());
        }
        self.connection
            .pragma_update(None, "cache_size", -i64::from(bounded))?;
        self.pager_kib.set(bounded);
        Ok(())
    }

    /// Queries SQLite's live `PRAGMA cache_size` directly from the connection.
    pub fn query_cache_size(&self) -> OverlayResult<i64> {
        let val: i64 = self
            .connection
            .pragma_query_value(None, "cache_size", |row| row.get(0))?;
        Ok(val)
    }

    /// Asks SQLite to free purgeable page-cache pages on this connection
    /// (`sqlite3_db_release_memory`); other connections keep their pages.
    /// Does not count as a write.
    pub fn release_cache_memory(&self) -> OverlayResult<()> {
        self.connection.release_memory()?;
        Ok(())
    }
}
