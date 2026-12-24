//! Resumable forward walk of a stored chunked mapping (#272).
//!
//! The walk visits one file's extents in logical order. Its stack holds the
//! pending children of every branch it has opened, so it is bounded by the
//! tree's depth times a page's entries, never by the file. A subtree that ends
//! at or before the caller's `start` is skipped without reading its page, and
//! the walk resumes where it stopped: a reader of ascending ranges descends
//! from the root once.
//!
//! Pages come from a [`PageSource`]. A source one page wide is read one page
//! per call, exactly as a page-at-a-time walk reads it. A wider source is
//! asked, on a miss, for the page and the following pending pages of its level
//! that start before the caller's `until`, at most [`PageSource::width`]
//! distinct pages. When those run out at the end of their parent with room
//! left, the next branch of the parent's level is opened in place if its page
//! is already fetched, and its children fill the call (sibling fill; a
//! non-root page holds at least `MIN_ENTRIES` children, so one such branch
//! fills it). Fetched pages wait in `ready` until the walk reaches them; one
//! the walk skips is dropped. Every page is checked against the summary its
//! parent, or the file state, gives it: level, bytes and extents, else
//! `InvalidRecord("mapping coverage")`.

use crate::error::{ContentError, ContentResult};
use crate::file::mapping::codec::decode_node_with_context;
use crate::file::mapping::node::{ExtentNode, ExtentSlice, FileState, NodeSummary};
use crate::object::ObjectId;
use std::sync::Arc;

/// Where a walk's mapping pages come from.
pub(crate) trait PageSource {
    /// Most pages one call names.
    fn width(&self) -> usize;
    /// The canonical pages `wanted` names, in order; each is an identity and
    /// whether it is the tree's root.
    fn pages(&mut self, wanted: &[(ObjectId, bool)]) -> ContentResult<Vec<Arc<Vec<u8>>>>;
}

/// One page per call, from a closure given the page's identity and whether it
/// is the tree's root.
pub(crate) struct SinglePage<F>(pub(crate) F);

impl<F: FnMut(ObjectId, bool) -> ContentResult<Arc<Vec<u8>>>> PageSource for SinglePage<F> {
    fn width(&self) -> usize {
        1
    }
    fn pages(&mut self, wanted: &[(ObjectId, bool)]) -> ContentResult<Vec<Arc<Vec<u8>>>> {
        wanted
            .iter()
            .map(|(id, root)| (self.0)(*id, *root))
            .collect()
    }
}

/// A subtree the walk has still to visit.
#[derive(Clone, Copy)]
struct Entry {
    summary: NodeSummary,
    root: bool,
    /// File offset of the subtree's first byte.
    base: u64,
}

impl Entry {
    fn key(&self) -> (ObjectId, bool) {
        (self.summary.id, self.root)
    }
}

type ReadyPage = ((ObjectId, bool), Arc<Vec<u8>>);

/// The frontier of one forward pass; see the module documentation.
pub(crate) struct MappingWalk {
    /// Pending subtrees, the next one last.
    stack: Vec<Entry>,
    leaf: std::vec::IntoIter<ExtentSlice>,
    position: u64,
    /// Fetched pages the walk has not reached yet.
    ready: Vec<ReadyPage>,
}

impl MappingWalk {
    /// A pass from the first extent of `state`'s tree. Reads nothing.
    pub(crate) fn new(state: FileState) -> Self {
        let summary = NodeSummary {
            id: state.mapping_root,
            bytes: state.logical_len,
            extents: state.extent_count,
            level: state.tree_level,
        };
        Self {
            stack: vec![Entry {
                summary,
                root: true,
                base: 0,
            }],
            leaf: Vec::new().into_iter(),
            position: 0,
            ready: Vec::new(),
        }
    }

    /// The next extent with its logical range. Subtrees that end at or before
    /// `start` are skipped unread; a leaf is returned from its first extent.
    /// `until` bounds what a wider source fetches ahead.
    pub(crate) fn next(
        &mut self,
        start: u64,
        until: u64,
        source: &mut dyn PageSource,
    ) -> ContentResult<Option<(u64, u64, ExtentSlice)>> {
        loop {
            if let Some(extent) = self.leaf.next() {
                let from = self.position;
                self.position = from
                    .checked_add(u64::from(extent.logical_length()))
                    .ok_or(ContentError::LengthOverflow)?;
                return Ok(Some((from, self.position, extent)));
            }
            let Some(entry) = self.stack.pop() else {
                return Ok(None);
            };
            // A subtree that ends at or before the requested start cannot
            // overlap it, and neither can any subtree before it.
            let end = entry
                .base
                .checked_add(entry.summary.bytes)
                .ok_or(ContentError::LengthOverflow)?;
            if start != 0 && end <= start {
                self.take_ready(entry.key());
                continue;
            }
            let canonical = match self.take_ready(entry.key()) {
                Some(page) => page,
                None => self.fetch(entry, until, source)?,
            };
            match checked(entry, &canonical)? {
                ExtentNode::Leaf { extents, .. } => {
                    self.leaf = extents.into_iter();
                    self.position = entry.base;
                }
                branch => {
                    let children = children(entry, branch)?;
                    self.stack.extend(children.into_iter().rev());
                }
            }
        }
    }

    /// The leaf page of byte `offset`, between the one before it and the one
    /// after it where this walk knows them. The leaves are not read, the
    /// branch pages above the byte are. A later call names this byte or one
    /// after it.
    pub(crate) fn leaves(
        &mut self,
        offset: u64,
        source: &mut dyn PageSource,
    ) -> ContentResult<[Option<ObjectId>; 3]> {
        let mut before = None;
        while let Some(entry) = self.stack.last().copied() {
            let end = entry
                .base
                .checked_add(entry.summary.bytes)
                .ok_or(ContentError::LengthOverflow)?;
            let leaf = entry.summary.level == 0;
            if end > offset && leaf {
                break;
            }
            self.stack.pop();
            if end > offset {
                let canonical = self.fetch(entry, offset, source)?;
                let opened = children(entry, checked(entry, &canonical)?)?;
                self.stack.extend(opened.into_iter().rev());
            } else {
                before = leaf.then_some(entry.summary.id);
            }
        }
        let mut pending = self.stack.iter().rev().map(|entry| entry.summary);
        let mut leaf = || pending.next().filter(|page| page.level == 0);
        let own = leaf().map(|page| page.id);
        let after = leaf().map(|page| page.id);
        Ok([before, own, after])
    }

    /// Drops the fetched pages the walk has not reached; one is fetched
    /// again if the walk reaches it. A walk kept between reads holds no
    /// page bytes ([`super::read::ReadStream`]).
    pub(crate) fn shed(&mut self) {
        self.ready = Vec::new();
    }

    fn take_ready(&mut self, key: (ObjectId, bool)) -> Option<Arc<Vec<u8>>> {
        let at = self.ready.iter().position(|(held, _)| *held == key)?;
        Some(self.ready.swap_remove(at).1)
    }

    /// Fetches `entry`'s page with the pending pages of its level that follow
    /// it, keeps those in `ready` and returns its own.
    fn fetch(
        &mut self,
        entry: Entry,
        until: u64,
        source: &mut dyn PageSource,
    ) -> ContentResult<Arc<Vec<u8>>> {
        let width = source.width().max(1);
        let level = entry.summary.level;
        let mut wanted = vec![entry.key()];
        let mut below = self.stack.len();
        while wanted.len() < width && below > 0 {
            let next = self.stack[below - 1];
            if next.base >= until {
                break;
            }
            let held = self.ready.iter().any(|(key, _)| *key == next.key());
            if next.summary.level == level {
                if !held && !wanted.contains(&next.key()) {
                    wanted.push(next.key());
                }
                below -= 1;
            } else if held && level.checked_add(1) == Some(next.summary.level) {
                // Sibling fill: open the next branch of the parent's level.
                let canonical = self
                    .take_ready(next.key())
                    .ok_or(ContentError::MissingObject)?;
                let opened = children(next, checked(next, &canonical)?)?;
                let count = opened.len();
                self.stack
                    .splice(below - 1..below, opened.into_iter().rev());
                below = below - 1 + count;
            } else {
                break;
            }
        }
        let mut pages = source.pages(&wanted)?;
        if pages.len() != wanted.len() {
            return Err(ContentError::BatchCardinality {
                requested: wanted.len(),
                returned: pages.len(),
            });
        }
        let own = pages.remove(0);
        self.ready.extend(wanted.into_iter().skip(1).zip(pages));
        Ok(own)
    }
}

/// `entry`'s page, decoded and checked against the summary it was given.
fn checked(entry: Entry, canonical: &[u8]) -> ContentResult<ExtentNode> {
    let node = decode_node_with_context(canonical, entry.root)?;
    if node.level() != entry.summary.level
        || node.logical_len() != entry.summary.bytes
        || node.extent_count() != entry.summary.extents
    {
        return Err(ContentError::InvalidRecord("mapping coverage"));
    }
    Ok(node)
}

/// The subtrees of branch `node`, `entry`'s page, in logical order.
fn children(entry: Entry, node: ExtentNode) -> ContentResult<Vec<Entry>> {
    let ExtentNode::Branch {
        level, children, ..
    } = node
    else {
        return Err(ContentError::InvalidRecord("mapping coverage"));
    };
    let child_level = level
        .checked_sub(1)
        .ok_or(ContentError::MappingDepthExceeded)?;
    let (mut bytes_before, mut extents_before) = (0_u64, 0_u64);
    let mut out = Vec::with_capacity(children.len());
    for child in &children {
        let order = || ContentError::InvalidRecord("mapping branch order");
        let bytes = child
            .cumulative_logical_end
            .checked_sub(bytes_before)
            .ok_or_else(order)?;
        let extents = child
            .cumulative_extent_end
            .checked_sub(extents_before)
            .ok_or_else(order)?;
        out.push(Entry {
            summary: NodeSummary {
                id: child.child_object_id,
                bytes,
                extents,
                level: child_level,
            },
            root: false,
            base: entry
                .base
                .checked_add(bytes_before)
                .ok_or(ContentError::LengthOverflow)?,
        });
        bytes_before = child.cumulative_logical_end;
        extents_before = child.cumulative_extent_end;
    }
    Ok(out)
}
