//! The base leaf pages that the edits to come open, demanded together.
//!
//! An edit opens the leaf page its range starts in and the one it ends in, and
//! joins what it leaves of them to the leaves before and after. A provider
//! answers a demand for many pages about as fast as one for a single page, and
//! the one behind a Commit answers it only after the objects the edit has
//! handed over before it. So before the first edit whose pages were not asked
//! for, those of the edits from it on are demanded in one call, into the memo
//! the edit reads its pages from.

use super::input::EditSequence;
use super::pages::Pages;
use crate::error::{ContentError, ContentResult};
use crate::file::mapping::{
    FileState, MappingWalk, SinglePage, READ_NAVIGATION_CACHE_PAGES, READ_NAVIGATION_WAVE,
};
use crate::object::ObjectId;

/// Most edits one call looks at. A provider that keeps the records it read last
/// reads each edit once when it keeps this many.
pub const EDITS_AHEAD: usize = 4_096;
/// Leaf pages one edit names at most: three around each end of its range.
const EDIT_LEAVES: usize = 6;
// The pages of one call stay in the memo until their edits read them.
const _: () = assert!(2 * READ_NAVIGATION_WAVE <= READ_NAVIGATION_CACHE_PAGES);

/// How far the leaf pages were asked for.
pub(super) struct LeavesAhead {
    /// The base's pages, up to the last edit looked at.
    walk: MappingWalk,
    /// The first edit not looked at.
    next: usize,
    /// Result position minus base position before that edit.
    shift: i128,
}

impl LeavesAhead {
    pub(super) fn new(base: FileState) -> Self {
        Self {
            walk: MappingWalk::new(base),
            next: 0,
            shift: 0,
        }
    }

    /// Before edit `index` is applied: has the leaf pages it opens in the memo
    /// of `pages`, with those of the edits after it, at most
    /// [`READ_NAVIGATION_WAVE`] pages and [`EDITS_AHEAD`] edits at a time.
    pub(super) fn reach(
        &mut self,
        index: usize,
        edits: &dyn EditSequence,
        pages: &mut Pages<'_>,
    ) -> ContentResult<()> {
        if index < self.next {
            return Ok(());
        }
        let end = edits.len().min(index.saturating_add(EDITS_AHEAD));
        let mut leaves: Vec<ObjectId> = Vec::new();
        while self.next < end && leaves.len() + EDIT_LEAVES <= READ_NAVIGATION_WAVE {
            let edit = edits.edit_at(self.next)?;
            let from = u64::try_from(i128::from(edit.start()) - self.shift).unwrap_or(0);
            let to = from
                .checked_add(edit.removed_len())
                .ok_or(ContentError::LengthOverflow)?;
            for offset in [from, to] {
                let source = &mut SinglePage(|page, _| pages.read_page(page));
                for leaf in self.walk.leaves(offset, source)?.into_iter().flatten() {
                    if !leaves.iter().rev().any(|known| *known == leaf) {
                        leaves.push(leaf);
                    }
                }
            }
            self.shift += i128::from(edit.replacement_len()) - i128::from(edit.removed_len());
            self.next += 1;
        }
        pages.read_ahead(&leaves)
    }
}
