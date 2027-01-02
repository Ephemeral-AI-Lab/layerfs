//! Fixed captured membership and publication/reply-attempt ordering primitives.
use crate::{
    db::integer, sql, Capture, Overlay, OverlayError, OverlayResult, Publication, StatementKind,
};

impl Overlay {
    /// Final captured name bindings, indexed by their sealed generation. The
    /// resume key is (parent,binary name); no OFFSET or active-domain filtering.
    pub fn captured_directory_entries(
        &self,
        capture: Capture,
        after: Option<(u64, &[u8])>,
    ) -> OverlayResult<Vec<crate::DirectoryEntry>> {
        self.checked_capture(capture)?;
        let (parent, name) = after.unwrap_or((0, &[]));
        if name.len() > 255 {
            return Err(OverlayError::Invalid("captured name cursor"));
        }
        self.query(
            StatementKind::Capture,
            sql::DIRECTORY_ENTRY_CAPTURE,
            &[&capture.generation.0, &integer(parent)?, &name],
            24 + name.len() as u64,
            entry,
        )
    }
    /// Readiness observation before a capture attempt. Waiting callers retain
    /// their original operation and wake on reply-attempt progress, without retry.
    pub fn capture_ready(&self) -> OverlayResult<bool> {
        let state = self.live()?;
        if state.captured.is_some() {
            return Err(OverlayError::CaptureInFlight);
        }
        if state.consolidating.is_some() {
            return Ok(false);
        }
        // The last reply attempt of the namespace owes this waiter a turn.
        Ok(!self.tickets.watch())
    }
    /// Records a send attempt, including a lost reply, on the owner's turn.
    /// It never removes published inode/name/byte state and never claims
    /// kernel delivery. A replying thread records its attempt through
    /// `reply_tickets` instead; its last attempt wakes capture readiness.
    pub fn reply_attempted(&self, publication: Publication) -> OverlayResult<()> {
        self.state()?;
        self.tickets.attempted(publication)?;
        Ok(())
    }
    /// Seals existing rows without copying them. The daemon parks capture until
    /// earlier reply attempts settle; this method does not block a SQL owner.
    pub fn capture(&self) -> OverlayResult<Capture> {
        self.atomic_cleanup(|| {
            let state = self.live()?;
            if state.captured.is_some() {
                return Err(OverlayError::CaptureInFlight);
            }
            if state.consolidating.is_some() {
                return Err(OverlayError::Consolidating);
            }
            if self.tickets.pending() {
                return Err(OverlayError::ReplyAttemptsPending);
            }
            if !self.open.borrow().replaced.rows.is_empty() {
                return Err(OverlayError::RenamedWhileOpen);
            }
            let next = state
                .active
                .0
                .checked_add(1)
                .ok_or(OverlayError::Invalid("generation exhausted"))?;
            self.capture_digests(&state)?;
            self.change_state(|current| {
                current.captured = Some(state.active);
                current.captured_revision = Some(state.revision);
                current.active = crate::Generation(next);
                current.sealed_inodes = std::mem::take(&mut current.dirty_inodes);
                current.sealed_directory_entries =
                    std::mem::take(&mut current.dirty_directory_entries);
                Ok(())
            })?;
            Ok(Capture {
                engine: self.identity,
                generation: state.active,
                revision: state.revision,
                base_root: state.base_root,
            })
        })
    }
    /// Changed serials that overlap an active inode, a binding under it, or
    /// a retained orphan. One memory probe and at most two index seeks per
    /// serial, independent of the number of changes since capture (#776 R3).
    pub fn active_overlap(&self, changed: &[u64]) -> OverlayResult<Vec<u64>> {
        let state = self.live()?;
        let mut overlap = Vec::new();
        for &serial in changed {
            let key = integer(serial)?;
            let probe = |sql: &str| -> OverlayResult<bool> {
                let rows = self.query(
                    StatementKind::Capture,
                    sql,
                    &[&state.active.0, &key],
                    16,
                    |_| Ok(()),
                )?;
                Ok(!rows.is_empty())
            };
            // A merge can restore a serial we unlinked before capture (for
            // example, a new hard link in the other Workspace). Its orphan
            // shadows the installed inode in inode_at and read_kernel_visit.
            // Even a deferred orphan has an owner, but no active SQL row.
            if (self.orphan_seen.get() && self.orphan(key)?.is_some())
                || probe(sql::INODE_IN_GENERATION)?
                || probe(sql::ENTRY_UNDER_IN_GENERATION)?
            {
                overlap.push(serial);
            }
        }
        Ok(overlap)
    }
    pub(crate) fn checked_capture(&self, capture: Capture) -> OverlayResult<()> {
        let state = self.state()?;
        if capture.engine != self.identity
            || state.captured != Some(capture.generation)
            || state.captured_revision != Some(capture.revision)
            || state.base_root != capture.base_root
        {
            return Err(OverlayError::Stale);
        }
        Ok(())
    }
}

/// One captured or active name binding row.
pub(super) fn entry(row: &rusqlite::Row<'_>) -> rusqlite::Result<crate::DirectoryEntry> {
    Ok(crate::DirectoryEntry {
        inherited: row.get(3)?,
        parent: crate::db::unsigned(row, 0)?,
        name: row.get(1)?,
        serial: row
            .get::<_, Option<i64>>(2)?
            .map(|v| u64::try_from(v).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(2, v)))
            .transpose()?,
    })
}
