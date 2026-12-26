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
//! is at hand, and its children fill the call (sibling fill; a non-root page
//! holds at least `MIN_ENTRIES` children, so one such branch fills it).
//! Fetched pages wait in `ready` until the walk reaches them; one the walk
//! skips is dropped. A source may also have the pages other walks decoded
//! ([`PageSource::decoded`]): one the walk finds there is neither fetched nor
//! decoded again. A call leaves out the kept leaves among those that follow.
//! They still count towards its width, so the walk makes no more calls, unless
//! such a leaf is pushed out before its turn, by other readers or, where little
//! is kept, by the walk itself. A branch page is named even if it is kept: the
//! walk comes to it much later and may not find it any more. Every page, kept or not, is checked where the walk meets it: its
//! entry count as a root or an inner page, and the summary its parent, or the
//! file state, gives it: level, bytes and extents, else
//! `InvalidRecord("mapping coverage")`.

use crate::error::{ContentError, ContentResult};
use crate::file::mapping::node::{
    ChildDescriptor, ExtentNode, ExtentSlice, FileState, NodeSummary,
};
use crate::filesystem::tree::pages::decoded::{mapping_page, DecodedPages};
use crate::object::ObjectId;
use std::sync::Arc;

/// Where a walk's mapping pages come from.
pub(crate) trait PageSource {
    /// Most pages one call names.
    fn width(&self) -> usize;
    /// The canonical pages `wanted` names, in order; each is an identity and
    /// whether it is the tree's root.
    fn pages(&mut self, wanted: &[(ObjectId, bool)]) -> ContentResult<Vec<Arc<Vec<u8>>>>;
    /// The decoded pages the walk takes from and leaves its own in, if any.
    fn decoded(&self) -> Option<&DecodedPages> {
        None
    }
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
    /// File offset the subtree ends at.
    fn end(&self) -> ContentResult<u64> {
        self.base
            .checked_add(self.summary.bytes)
            .ok_or(ContentError::LengthOverflow)
    }
}

type ReadyPage = ((ObjectId, bool), Arc<Vec<u8>>);

/// The frontier of one forward pass; see the module documentation.
pub(crate) struct MappingWalk {
    /// Pending subtrees, the next one last.
    stack: Vec<Entry>,
    /// The leaf at hand and how many of its extents are behind the walk.
    leaf: Option<(Arc<ExtentNode>, usize)>,
    /// File offset of the next extent of that leaf.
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
            leaf: None,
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
        while self.leaf.is_none() && self.open(start, until, source)? {}
        self.take()
    }

    /// [`Self::next`], but the extents of a leaf that end at or before `start`
    /// are passed over as well: what a read of the bytes from `start` needs.
    pub(crate) fn next_past(
        &mut self,
        start: u64,
        until: u64,
        source: &mut dyn PageSource,
    ) -> ContentResult<Option<(u64, u64, ExtentSlice)>> {
        self.pass(start)?;
        while self.leaf.is_none() && self.open(start, until, source)? {
            self.pass(start)?;
        }
        self.take()
    }

    /// Takes the next extent of the leaf at hand, which the walk leaves with
    /// its last one.
    fn take(&mut self) -> ContentResult<Option<(u64, u64, ExtentSlice)>> {
        let Some((page, passed)) = &mut self.leaf else {
            return Ok(None);
        };
        let extents = page.extents();
        let taken = extents.get(*passed).copied();
        *passed += 1;
        if *passed >= extents.len() {
            self.leaf = None;
        }
        let Some(extent) = taken else {
            return Ok(None);
        };
        let from = self.position;
        self.position = after(from, extent)?;
        Ok(Some((from, self.position, extent)))
    }

    /// Passes over the extents of the leaf at hand that end at or before
    /// `start`, and leaves it if all of them do.
    fn pass(&mut self, start: u64) -> ContentResult<()> {
        let Some((page, passed)) = &mut self.leaf else {
            return Ok(());
        };
        for extent in &page.extents()[*passed..] {
            let end = after(self.position, *extent)?;
            if end > start {
                return Ok(());
            }
            self.position = end;
            *passed += 1;
        }
        self.leaf = None;
        Ok(())
    }

    /// Opens the next leaf that has extents and ends past `start`; false at
    /// the end of the mapping.
    fn open(&mut self, start: u64, until: u64, source: &mut dyn PageSource) -> ContentResult<bool> {
        while let Some(entry) = self.stack.pop() {
            // A subtree that ends at or before the requested start cannot
            // overlap it, and neither can any subtree before it.
            let end = entry.end()?;
            if start != 0 && end <= start {
                self.take_ready(entry.key());
                continue;
            }
            let page = self.page(entry, until, source)?;
            if entry.summary.level > 0 {
                self.stack.extend(children(entry, &page, start)?.rev());
            } else if !page.extents().is_empty() {
                self.leaf = Some((page, 0));
                self.position = entry.base;
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// `entry`'s page, checked where it stands: at hand, or fetched with the
    /// pages that follow it ([`Self::fetch`]).
    fn page(
        &mut self,
        entry: Entry,
        until: u64,
        source: &mut dyn PageSource,
    ) -> ContentResult<Arc<ExtentNode>> {
        if let Some(page) = self.at_hand(entry, source)? {
            return Ok(page);
        }
        let canonical = self.fetch(entry, until, source)?;
        covers(
            entry,
            mapping_page(source.decoded(), entry.key(), &canonical)?,
        )
    }

    /// `entry`'s page if it takes no call, checked where it stands: kept
    /// decoded, or fetched before and waiting in `ready`, which it leaves.
    fn at_hand(
        &mut self,
        entry: Entry,
        source: &mut dyn PageSource,
    ) -> ContentResult<Option<Arc<ExtentNode>>> {
        let ready = self.take_ready(entry.key());
        let decoded = source.decoded();
        let kept = match decoded {
            Some(pages) => pages.mapping(entry.key())?,
            None => None,
        };
        let page = match (kept, ready) {
            (Some(page), _) => page,
            (None, Some(canonical)) => mapping_page(decoded, entry.key(), &canonical)?,
            (None, None) => return Ok(None),
        };
        covers(entry, page).map(Some)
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
            let end = entry.end()?;
            let leaf = entry.summary.level == 0;
            if end > offset && leaf {
                break;
            }
            self.stack.pop();
            if end > offset {
                let page = self.page(entry, offset, source)?;
                self.stack.extend(children(entry, &page, 0)?.rev());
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
            if next.summary.level == level {
                let held = self.ready.iter().any(|(key, _)| *key == next.key());
                if !held && !wanted.contains(&next.key()) {
                    wanted.push(next.key());
                }
                below -= 1;
            } else if level.checked_add(1) == Some(next.summary.level) {
                // Sibling fill: open the next branch of the parent's level.
                let Some(page) = self.at_hand(next, source)? else {
                    break;
                };
                let opened = children(next, &page, 0)?;
                let count = opened.len();
                self.stack.splice(below - 1..below, opened.rev());
                below = below - 1 + count;
            } else {
                break;
            }
        }
        let followed = level == 0 && wanted.len() > 1;
        if let Some(decoded) = source.decoded().filter(|_| followed) {
            // The leaves after its own, none of them a root, that are not kept.
            let ahead = wanted.split_off(1).into_iter().map(|(id, _)| id);
            let lacking = decoded.lacks_mappings(ahead.collect())?;
            wanted.extend(lacking.into_iter().map(|id| (id, false)));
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

/// Where `extent` ends when it starts at `from`.
fn after(from: u64, extent: ExtentSlice) -> ContentResult<u64> {
    from.checked_add(u64::from(extent.logical_length()))
        .ok_or(ContentError::LengthOverflow)
}

/// `entry`'s `page`, compared with the summary its parent gave it.
fn covers(entry: Entry, page: Arc<ExtentNode>) -> ContentResult<Arc<ExtentNode>> {
    if page.level() != entry.summary.level
        || page.logical_len() != entry.summary.bytes
        || page.extent_count() != entry.summary.extents
    {
        return Err(ContentError::InvalidRecord("mapping coverage"));
    }
    Ok(page)
}

/// The subtrees of branch `page`, `entry`'s own, that end past `start`, in
/// logical order; all of them from 0. Decoding the page checked that their
/// ends only grow and that the last one is the page's own, and [`covers`]
/// that this is `entry`'s: no sum below passes the entry's end.
fn children(
    entry: Entry,
    page: &ExtentNode,
    start: u64,
) -> ContentResult<impl DoubleEndedIterator<Item = Entry> + ExactSizeIterator + '_> {
    let ExtentNode::Branch {
        level, children, ..
    } = page
    else {
        return Err(ContentError::InvalidRecord("mapping coverage"));
    };
    let level = level
        .checked_sub(1)
        .ok_or(ContentError::MappingDepthExceeded)?;
    entry.end()?;
    let behind = |child: &ChildDescriptor| entry.base + child.cumulative_logical_end <= start;
    let first = children.partition_point(behind);
    Ok((first..children.len()).map(move |index| {
        let (bytes, extents) = match index.checked_sub(1).map(|before| &children[before]) {
            Some(before) => (before.cumulative_logical_end, before.cumulative_extent_end),
            None => (0, 0),
        };
        let child = &children[index];
        Entry {
            summary: NodeSummary {
                id: child.child_object_id,
                bytes: child.cumulative_logical_end - bytes,
                extents: child.cumulative_extent_end - extents,
                level,
            },
            root: false,
            base: entry.base + bytes,
        }
    }))
}
