//! Pages of a mapping under edit: opened, held and published.
//!
//! An edit takes pages apart and builds new ones from their entries. A page it
//! builds is held decoded and owned by the page above it, so splits and joins
//! move entries, and a page the edit drops is freed with its owner. A held page
//! is encoded, named and handed to the consumer once: when no later edit can
//! change it ([`Pages::seal`]), or when the edit ends ([`Pages::finish`]).

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

use crate::error::{ContentError, ContentResult};
use crate::file::mapping::{
    decode_node_with_context, emit_file_state, encode_node, page_at, ChildDescriptor, ExtentNode,
    ExtentSlice, FileState, NodeSummary, PageCache, PageSource, MAX_ENTRIES, READ_NAVIGATION_WAVE,
};
use crate::object::{
    AdvisoryPredecessors, AuthenticatedObjects, FinalizedConsumer, FinalizedObject, ObjectId,
    ObjectRole, PredecessorProvenance,
};

/// Bytes of held pages between two passes that publish the final ones.
const SEAL_BYTES: usize = 1024 * 1024;

/// Work of one edit.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct EditCounters {
    /// Stored pages read and held pages opened.
    pub nodes_read: u64,
    /// Mapping pages accepted by the consumer.
    pub nodes_created: u64,
    /// Payload objects accepted by the consumer.
    pub payloads_created: u64,
    /// Accepted canonical payload bytes.
    pub payload_bytes: u64,
    /// Most bytes the held pages took at once.
    pub peak_deferred_bytes: usize,
}

/// One subtree of the mapping under edit.
#[derive(Clone)]
pub(super) enum Tree {
    /// A page of the base, or one the consumer accepted: read only when a
    /// split or a join opens it.
    Stored(NodeSummary),
    /// A page of this edit. Only the pages of a run of zeroes, which one
    /// replacement names many times, have more than one owner.
    Held(Rc<Page>),
}

impl Tree {
    /// Logical bytes covered.
    pub(super) fn bytes(&self) -> u64 {
        match self {
            Self::Stored(page) => page.bytes,
            Self::Held(page) => page.bytes,
        }
    }

    /// Extents covered.
    fn extents(&self) -> u64 {
        match self {
            Self::Stored(page) => page.extents,
            Self::Held(page) => page.extents,
        }
    }

    /// Level of the top page; a leaf is level zero.
    pub(super) fn level(&self) -> u8 {
        match self {
            Self::Stored(page) => page.level,
            Self::Held(page) => page.level,
        }
    }
}

/// What one page holds, in logical order.
#[derive(Clone)]
pub(super) enum Entries {
    /// Payload slices of a leaf.
    Extents(Vec<ExtentSlice>),
    /// Children of a branch, all of one level.
    Children(Vec<Tree>),
}

impl Entries {
    /// A stored page's entries, each child with its own totals.
    pub(super) fn stored(node: ExtentNode) -> ContentResult<Self> {
        let (level, children) = match node {
            ExtentNode::Leaf { extents, .. } => return Ok(Self::Extents(extents)),
            ExtentNode::Branch {
                level, children, ..
            } => (level, children),
        };
        let mut bytes = 0_u64;
        let mut extents = 0_u64;
        let mut entries = Vec::with_capacity(children.len());
        for child in children {
            entries.push(Tree::Stored(NodeSummary {
                id: child.child_object_id,
                bytes: child
                    .cumulative_logical_end
                    .checked_sub(bytes)
                    .ok_or(ContentError::NonCanonicalOrdering)?,
                extents: child
                    .cumulative_extent_end
                    .checked_sub(extents)
                    .ok_or(ContentError::NonCanonicalOrdering)?,
                level: level - 1,
            }));
            bytes = child.cumulative_logical_end;
            extents = child.cumulative_extent_end;
        }
        Ok(Self::Children(entries))
    }

    /// Bytes and extents the entries cover.
    fn totals(&self) -> ContentResult<(u64, u64)> {
        let add = |total: (u64, u64), bytes: u64, extents: u64| {
            Some((total.0.checked_add(bytes)?, total.1.checked_add(extents)?))
        };
        match self {
            Self::Extents(extents) => extents.iter().try_fold((0, 0), |total, extent| {
                add(total, u64::from(extent.logical_length()), 1)
            }),
            Self::Children(children) => children.iter().try_fold((0, 0), |total, child| {
                add(total, child.bytes(), child.extents())
            }),
        }
        .ok_or(ContentError::LengthOverflow)
    }

    /// Memory of a held page with these entries.
    fn held_bytes(&self) -> usize {
        std::mem::size_of::<Page>()
            + match self {
                Self::Extents(extents) => std::mem::size_of_val(extents.as_slice()),
                Self::Children(children) => std::mem::size_of_val(children.as_slice()),
            }
    }
}

/// One page of this edit, not yet encoded.
pub(super) struct Page {
    level: u8,
    bytes: u64,
    extents: u64,
    entries: Entries,
    /// Its identity once the consumer accepted it.
    published: Cell<Option<ObjectId>>,
    _charge: Charge,
}

impl Page {
    /// Extents covered.
    pub(super) const fn extents(&self) -> u64 {
        self.extents
    }
}

/// A held page's share of the bytes its edit holds.
struct Charge {
    held: Rc<Cell<usize>>,
    bytes: usize,
}

impl Drop for Charge {
    fn drop(&mut self) {
        self.held.set(self.held.get() - self.bytes);
    }
}

/// Most extents a tree whose top page is at `level` can hold.
pub(super) fn capacity(level: u8) -> u64 {
    (MAX_ENTRIES as u64).saturating_pow(u32::from(level) + 1)
}

/// The pages of one edit and the providers behind them.
pub(super) struct Pages<'a> {
    reader: &'a dyn AuthenticatedObjects,
    consumer: &'a mut dyn FinalizedConsumer,
    /// Stored pages this edit read, shared with its comparison pass.
    memo: &'a mut PageCache,
    /// The mapping the edit started from: each published page is offered its
    /// page at the same level and logical start as advisory delta base (#92).
    base: FileState,
    /// Bytes of the pages held now.
    held: Rc<Cell<usize>>,
    /// Held bytes that start the next pass of [`Self::seal`].
    seal_at: usize,
    /// Most pages the next call of the alignment's walk reads.
    walk_width: usize,
    pub(super) counters: EditCounters,
}

impl<'a> Pages<'a> {
    pub(super) fn new(
        reader: &'a dyn AuthenticatedObjects,
        consumer: &'a mut dyn FinalizedConsumer,
        memo: &'a mut PageCache,
        base: FileState,
    ) -> Self {
        Self {
            reader,
            consumer,
            memo,
            base,
            held: Rc::new(Cell::new(0)),
            seal_at: SEAL_BYTES,
            walk_width: 1,
            counters: EditCounters::default(),
        }
    }

    /// One stored mapping page's canonical body. A page the memo holds is lent,
    /// not demanded again, and is now its most recently used (#393).
    pub(super) fn read_page(&mut self, id: ObjectId) -> ContentResult<Arc<Vec<u8>>> {
        if let Some(canonical) = self.memo.shared_touch(id) {
            return Ok(canonical);
        }
        self.counters.nodes_read = self.counters.nodes_read.saturating_add(1);
        let canonical = self.reader.read_canonical_shared(id)?;
        self.memo.insert(id, canonical.clone());
        Ok(canonical)
    }

    /// Reads those of the stored pages `ids` that the memo lacks into it.
    pub(super) fn read_ahead(&mut self, ids: &[ObjectId]) -> ContentResult<()> {
        for (id, canonical) in self.missing(ids.iter().copied())? {
            self.memo.insert(id, canonical);
        }
        Ok(())
    }

    /// Those of the stored pages `ids` that the memo lacks, read in one demand.
    fn missing(
        &mut self,
        ids: impl Iterator<Item = ObjectId>,
    ) -> ContentResult<Vec<(ObjectId, Arc<Vec<u8>>)>> {
        let ids: Vec<ObjectId> = ids.filter(|id| self.memo.peek(*id).is_none()).collect();
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let pages = self.reader.read_canonical_shared_batch(&ids)?;
        if pages.len() != ids.len() {
            return Err(ContentError::BatchCardinality {
                requested: ids.len(),
                returned: pages.len(),
            });
        }
        let read = ids.len() as u64;
        self.counters.nodes_read = self.counters.nodes_read.saturating_add(read);
        Ok(ids.into_iter().zip(pages).collect())
    }

    /// Takes `tree`'s top page apart. `root` is the context a stored page is
    /// checked in: only the page at the top of a mapping may be short.
    pub(super) fn open(&mut self, tree: Tree, root: bool) -> ContentResult<Entries> {
        match tree {
            Tree::Stored(summary) => {
                let node = decode_node_with_context(&self.read_page(summary.id)?, root)?;
                if node.level() != summary.level
                    || node.logical_len() != summary.bytes
                    || node.extent_count() != summary.extents
                {
                    return Err(ContentError::InvalidRecord("extent summary"));
                }
                Entries::stored(node)
            }
            Tree::Held(page) => {
                self.counters.nodes_read = self.counters.nodes_read.saturating_add(1);
                Ok(match Rc::try_unwrap(page) {
                    Ok(page) => page.entries,
                    Err(shared) => shared.entries.clone(),
                })
            }
        }
    }

    /// Holds one new page of `level`.
    pub(super) fn hold(&mut self, level: u8, entries: Entries) -> ContentResult<Rc<Page>> {
        let (bytes, extents) = entries.totals()?;
        let charge = Charge {
            held: Rc::clone(&self.held),
            bytes: entries.held_bytes(),
        };
        self.held.set(self.held.get() + charge.bytes);
        self.counters.peak_deferred_bytes = self.counters.peak_deferred_bytes.max(self.held.get());
        Ok(Rc::new(Page {
            level,
            bytes,
            extents,
            entries,
            published: Cell::new(None),
            _charge: charge,
        }))
    }

    /// Hands one payload of a replacement to the consumer.
    pub(super) fn payload(&mut self, object: FinalizedObject) -> ContentResult<()> {
        let length = object.canonical_len() as u64;
        self.consumer.accept(object)?;
        self.counters.payloads_created = self.counters.payloads_created.saturating_add(1);
        self.counters.payload_bytes = self.counters.payload_bytes.saturating_add(length);
        Ok(())
    }

    /// Hands `page`, which starts at `start` of the result, to the consumer
    /// after the held pages below it, and returns its summary.
    pub(super) fn publish(
        &mut self,
        page: &Page,
        start: u64,
        root: bool,
    ) -> ContentResult<NodeSummary> {
        let id = match page.published.get() {
            Some(id) => id,
            None => {
                let id = self.encode(page, start, root)?;
                page.published.set(Some(id));
                id
            }
        };
        Ok(NodeSummary {
            id,
            bytes: page.bytes,
            extents: page.extents,
            level: page.level,
        })
    }

    fn encode(&mut self, page: &Page, start: u64, root: bool) -> ContentResult<ObjectId> {
        let (role, node) = match &page.entries {
            Entries::Extents(extents) => (
                ObjectRole::ExtentLeaf,
                ExtentNode::Leaf {
                    subtree_logical_bytes: page.bytes,
                    extents: extents.clone(),
                },
            ),
            Entries::Children(entries) => {
                // No sum of the children passes the page's totals, which were
                // checked when it was built.
                let mut children = Vec::with_capacity(entries.len());
                let mut bytes = 0;
                let mut extents = 0;
                for child in entries {
                    let child_object_id = match child {
                        Tree::Stored(child) => child.id,
                        Tree::Held(child) => self.publish(child, start + bytes, false)?.id,
                    };
                    bytes += child.bytes();
                    extents += child.extents();
                    children.push(ChildDescriptor {
                        cumulative_logical_end: bytes,
                        cumulative_extent_end: extents,
                        child_object_id,
                    });
                }
                (
                    ObjectRole::ExtentBranch,
                    ExtentNode::Branch {
                        level: page.level,
                        subtree_logical_bytes: page.bytes,
                        subtree_extent_count: page.extents,
                        children,
                    },
                )
            }
        };
        let mut object = FinalizedObject::new(role, encode_node(&node, root)?)?
            .with_references(node.references());
        let id = object.id();
        let base = self.base;
        let hint = page_at(&base, page.level, start, &mut |id, _| self.read_page(id))?;
        if let Some(hint) = hint.filter(|hint| *hint != id) {
            let mut predecessors = AdvisoryPredecessors::new();
            predecessors.push(hint, PredecessorProvenance::OriginalBase)?;
            object = object.with_predecessors(predecessors);
        }
        self.consumer.accept(object)?;
        self.counters.nodes_created = self.counters.nodes_created.saturating_add(1);
        Ok(id)
    }

    /// Publishes the pages before `position` that no later edit can change,
    /// whenever another [`SEAL_BYTES`] of pages are held. Later edits start at
    /// or after `position`, so what stays held is a few pages per level around
    /// it, whatever the number of edits.
    ///
    /// A split or a join opens a page before the position only when the tree
    /// that follows it is no taller than the page itself. That tree starts
    /// where the page ends and reaches the position, and no edit removes an
    /// extent that starts before the position. So a page is final once more
    /// extents start between its end and the position than a tree of its level
    /// can hold.
    pub(super) fn seal(&mut self, tree: &mut Tree, position: u64) -> ContentResult<()> {
        if self.held.get() < self.seal_at {
            return Ok(());
        }
        if let Tree::Held(page) = tree {
            if let Some(page) = Rc::get_mut(page) {
                self.seal_below(page, 0, position, 0)?;
            }
        }
        self.seal_at = self.held.get() + SEAL_BYTES;
        Ok(())
    }

    /// [`Self::seal`] for the pages below `page`, which starts at `start`;
    /// `after` extents lie between its end and the position.
    fn seal_below(
        &mut self,
        page: &mut Page,
        start: u64,
        position: u64,
        after: u64,
    ) -> ContentResult<()> {
        let Entries::Children(children) = &mut page.entries else {
            return Ok(());
        };
        // Twice the extents a tree of the child's level can hold: a later
        // append merges two contiguous slices of one chunk at a seam before
        // this position (coalesce_adjacent), so the page may gain up to one
        // extent's worth of following content in the tree the join reaches;
        // the review's F4 case (a leaf with 129 extents after it, merged to
        // 128) is why one capacity is not a margin. Held pages before the
        // position stay a few pages per level.
        let limit = capacity(page.level - 1).saturating_mul(2);
        // Extents between the child at hand and the position. The child the
        // position lies in adds none: the count may only be too small.
        let mut following = after;
        let mut end = start;
        for child in children.iter() {
            end += child.bytes();
            if end > position {
                break;
            }
            following += child.extents();
        }
        let mut start = start;
        for child in children {
            if start >= position {
                break;
            }
            let end = start + child.bytes();
            let after = if end <= position {
                following -= child.extents();
                following
            } else {
                0
            };
            if let Tree::Held(held) = child {
                if after > limit {
                    *child = Tree::Stored(self.publish(held, start, false)?);
                } else if let Some(held) = Rc::get_mut(held) {
                    self.seal_below(held, start, position, after)?;
                }
            }
            start = end;
        }
        Ok(())
    }

    /// Publishes what is still held of `mapping`, then the file state that
    /// opens it, and returns the file's root.
    pub(super) fn finish(&mut self, mapping: &Tree) -> ContentResult<ObjectId> {
        let mapping = match mapping {
            Tree::Stored(mapping) => *mapping,
            Tree::Held(page) => self.publish(page, 0, true)?,
        };
        emit_file_state(self.consumer, mapping)
    }
}

/// The pages the alignment of one replacement walks. A long replacement walks
/// every leaf of the range it replaces, once and in order: each call reads
/// twice the pages of the one before it, up to [`READ_NAVIGATION_WAVE`]. A
/// single page it reads (one edit's boundary) is kept in the memo, so the join
/// that follows opens it without a second read. A wave of pages waits with the
/// walk, not in the memo: a long replacement's waves would push the pages read
/// ahead for later edits out of the memo and read them again.
impl PageSource for Pages<'_> {
    fn width(&self) -> usize {
        self.walk_width
    }

    fn pages(&mut self, wanted: &[(ObjectId, bool)]) -> ContentResult<Vec<Arc<Vec<u8>>>> {
        let mut read = self.missing(wanted.iter().map(|(id, _)| *id))?.into_iter();
        if read.len() == self.walk_width {
            self.walk_width = (2 * self.walk_width).min(READ_NAVIGATION_WAVE);
        }
        let held = |(id, _): &(ObjectId, bool)| match self.memo.shared_touch(*id) {
            Some(canonical) => Some(canonical),
            None => read.next().map(|(_, canonical)| canonical),
        };
        let pages: Option<Vec<_>> = wanted.iter().map(held).collect();
        let pages = pages.ok_or(ContentError::MissingObject)?;
        if let ([(id, _)], [canonical]) = (wanted, pages.as_slice()) {
            self.memo.insert(*id, Arc::clone(canonical));
        }
        Ok(pages)
    }
}
