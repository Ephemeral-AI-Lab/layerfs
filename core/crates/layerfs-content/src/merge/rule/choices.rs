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
        let ours = (side == Side::Ours) == won;
        let choice = [u8::from(ours)];
        match self.spill.get(UNIT_LINK, key)? {
            None => self.spill.insert(UNIT_LINK, key, choice.to_vec()),
            Some(first) if first != choice && different()? => {
                self.conflict(path, ConflictKind::Content)
            }
            _ => Ok(()),
        }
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
        self.total = self
            .total
            .checked_add(1)
            .ok_or(ContentError::InvalidRecord("unit conflict count"))?;
        let index = self.prefix.partition_point(|c| c.path.as_str() <= path);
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
        Ok(())
    }
}
