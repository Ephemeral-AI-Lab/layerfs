//! Checks shared by the two unit reverts. Each revert keeps its own build
//! records, but selected inode values and conflict identities span both.
use super::super::plan::spill::{single, Spill, UNIT_CONFLICT, UNIT_LINK};
use crate::error::{ContentError, ContentResult};
use crate::merge::{Conflict, ConflictKind, Side};
use crate::IndexedConstructionBacking;

/// Per-merge scratch. The caller takes the ordered prefix and the full
/// distinct count after both walks, before ordinary merge can apply rules.
pub struct UnitChecks<'a> {
    spill: Spill<'a>,
    limit: usize,
    total: usize,
    prefix: Vec<Conflict>,
}

impl<'a> UnitChecks<'a> {
    /// Retain at most the number of records the caller can display.
    pub fn new(records: &'a mut dyn IndexedConstructionBacking, limit: usize) -> Self {
        Self {
            spill: Spill::new(records),
            limit,
            total: 0,
            prefix: Vec::new(),
        }
    }

    /// Total distinct conflicts, then the first ones in path order.
    pub fn finish(self) -> (usize, Vec<Conflict>) {
        (self.total, self.prefix)
    }

    /// A serial can appear under unrelated new names in the two walks.
    /// Record the original side, independent of which root is being reverted.
    pub(super) fn select(
        &mut self,
        path: &str,
        serial: u64,
        side: Side,
        won: bool,
        different: impl FnOnce() -> ContentResult<bool>,
    ) -> ContentResult<()> {
        let key = single(serial);
        // Both roots are immutable. Opposing choices for this serial
        // compare the same two values at every alias. Count it once,
        // naming the least selected path even if it appears last.
        const OURS: u8 = 1;
        const THEIRS: u8 = 2;
        const BOTH: u8 = OURS | THEIRS;
        let choice = if (side == Side::Ours) == won {
            OURS
        } else {
            THEIRS
        };
        let record = |mask, name: &str| {
            let mut bytes = Vec::with_capacity(1 + name.len());
            bytes.push(mask);
            bytes.extend_from_slice(name.as_bytes());
            bytes
        };
        let Some(old) = self.spill.get(UNIT_LINK, key)? else {
            return self.spill.insert(UNIT_LINK, key, record(choice, path));
        };
        let invalid = || ContentError::InvalidRecord("merge unit link choice");
        let (&mask, bytes) = old.split_first().ok_or_else(invalid)?;
        match mask {
            0 => return Ok(()), // Equal values in both roots.
            OURS | THEIRS | BOTH => {}
            _ => return Err(invalid()),
        }
        let previous = std::str::from_utf8(bytes).map_err(|_| invalid())?;
        let selected = mask | choice;
        if selected == mask && previous <= path {
            return Ok(());
        }
        let least = previous.min(path);
        if selected == BOTH {
            if mask != BOTH {
                if !different()? {
                    return self.spill.replace(UNIT_LINK, key, old, vec![0]);
                }
                self.count()?;
            } else {
                // The representative only moves earlier, so an evicted
                // entry never needs to be recovered from the backing.
                self.prefix
                    .retain(|item| item.kind != ConflictKind::Content || item.path != previous);
            }
            self.retain(least, ConflictKind::Content);
        }
        let next = record(selected, least);
        self.spill.replace(UNIT_LINK, key, old, next)
    }

    pub(super) fn conflict(&mut self, path: &str, kind: ConflictKind) -> ContentResult<()> {
        // Either walk can report the same blocker. Keep fixed-size points
        // in the backed index even after the response prefix is full.
        let mut hash = blake3::Hasher::new();
        hash.update(kind.as_str().as_bytes());
        hash.update(path.as_bytes());
        let key = *hash.finalize().as_bytes();
        if self.spill.get(UNIT_CONFLICT, key)?.is_some() {
            return Ok(());
        }
        self.spill.insert(UNIT_CONFLICT, key, Vec::new())?;
        self.count()?;
        self.retain(path, kind);
        Ok(())
    }

    fn count(&mut self) -> ContentResult<()> {
        self.total = self
            .total
            .checked_add(1)
            .ok_or(ContentError::InvalidRecord("unit conflict count"))?;
        Ok(())
    }

    fn retain(&mut self, path: &str, kind: ConflictKind) {
        let index = self
            .prefix
            .partition_point(|c| (c.path.as_str(), c.kind.as_str()) <= (path, kind.as_str()));
        if index < self.limit {
            if self.prefix.len() == self.limit {
                self.prefix.pop();
            }
            self.prefix.insert(
                index,
                Conflict {
                    path: path.to_owned(),
                    kind,
                    hunks: Vec::new(),
                },
            );
        }
    }
}
