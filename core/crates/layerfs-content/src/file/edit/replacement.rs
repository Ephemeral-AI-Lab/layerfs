//! The mapping pages of one replacement, until it is joined to its neighbours.
//!
//! A replacement is scanned into a tree of its own through the builder complete
//! construction uses. The two joins that place it, and the edits after it, open
//! only pages near its two ends, so the pages in between are published while
//! the scan still runs and a replacement of any length holds a few pages per
//! level.

use std::cell::RefCell;
use std::rc::Rc;

use super::pages::{capacity, Entries, Page, Pages, Tree};
use crate::error::{ContentError, ContentResult};
use crate::file::mapping::{decode_node_with_context, NodeSummary};
use crate::object::{FinalizedConsumer, FinalizedObject, ObjectId, ObjectRole};

/// Takes what the builder emits for one replacement.
///
/// The scan also reads base pages for its delta hints through the same
/// [`Pages`], so each use borrows them only for its own call.
pub(super) struct Replacement<'c, 'a, 'b> {
    pages: &'c RefCell<&'b mut Pages<'a>>,
    /// Where the replacement starts in the result.
    start: u64,
    levels: Vec<Level>,
}

/// The pages of one level that a join may still open.
#[derive(Default)]
struct Level {
    /// Extents of the pages taken so far. A page of a run of zeroes is taken
    /// once however often it is named, so this may only be too small.
    extents: u64,
    open: Vec<Open>,
}

struct Open {
    id: ObjectId,
    /// Where the page starts in the replacement.
    start: u64,
    /// Extents of the pages taken before it.
    before: u64,
    page: Rc<Page>,
}

impl<'c, 'a, 'b> Replacement<'c, 'a, 'b> {
    pub(super) fn new(pages: &'c RefCell<&'b mut Pages<'a>>, start: u64) -> Self {
        Self {
            pages,
            start,
            levels: Vec::new(),
        }
    }

    /// The finished replacement, whose top page the builder named `root`.
    pub(super) fn into_tree(self, root: NodeSummary) -> ContentResult<Tree> {
        self.levels
            .get(usize::from(root.level))
            .and_then(|level| level.open.iter().find(|open| open.id == root.id))
            .map(|open| Tree::Held(Rc::clone(&open.page)))
            .ok_or(ContentError::InvalidRecord("replacement root"))
    }

    /// Gives `entries`' children their held pages; the others are published.
    fn adopt(&self, level: usize, entries: &mut Entries) {
        let Entries::Children(children) = entries else {
            return;
        };
        let Some(below) = level
            .checked_sub(1)
            .and_then(|below| self.levels.get(below))
        else {
            return;
        };
        for child in children {
            if let Tree::Stored(summary) = child {
                if let Some(open) = below.open.iter().find(|open| open.id == summary.id) {
                    *child = Tree::Held(Rc::clone(&open.page));
                }
            }
        }
    }
}

impl FinalizedConsumer for Replacement<'_, '_, '_> {
    fn accept(&mut self, object: FinalizedObject) -> ContentResult<()> {
        match object.role() {
            ObjectRole::Chunk => self.pages.borrow_mut().payload(object),
            _ => Err(ContentError::WrongLogicalRole),
        }
    }

    fn accept_page(&mut self, object: FinalizedObject, start: u64) -> ContentResult<()> {
        let node = decode_node_with_context(object.canonical(), true)?;
        let level = node.level();
        let index = usize::from(level);
        let mut entries = Entries::stored(node)?;
        self.adopt(index, &mut entries);
        let mut pages = self.pages.borrow_mut();
        let page = pages.hold(level, entries)?;
        while self.levels.len() <= index {
            self.levels.push(Level::default());
        }
        let taken = &mut self.levels[index];
        let before = taken.extents;
        taken.extents = before
            .checked_add(page.extents())
            .ok_or(ContentError::LengthOverflow)?;
        taken.open.push(Open {
            id: object.id(),
            start,
            before,
            page,
        });
        // The rule of `Pages::seal`, from both ends of the replacement. One
        // capacity here: a long replacement's inner pages must publish while
        // it is scanned, which `edit/partition.rs` pins (with twice the
        // capacity a 16 MiB replacement's first page waited for the finish);
        // the #439 F4 margin is kept in `Pages::seal`, where the review found
        // a published page re-opened after an append merged two slices.
        let limit = capacity(level);
        let mut at = 0;
        while let Some(open) = taken.open.get(at) {
            let after = taken.extents - open.before - open.page.extents();
            if open.before > limit && after > limit {
                let open = taken.open.remove(at);
                pages.publish(&open.page, self.start + open.start, false)?;
            } else {
                at += 1;
            }
        }
        Ok(())
    }
}
