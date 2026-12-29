//! Splits and joins of a mapping under edit, with unchanged-subtree reuse.
//!
//! One edit is four operations over subtrees: split the mapping at the
//! replacement start, split the remainder at the end of the deleted range, and
//! join the replacement's own subtree between the two outer parts. A subtree is
//! either **stored** (identity plus checked size, extent count and level, read
//! only when a split or join needs its boundary) or **held**, a page this edit
//! built and has not published.
//!
//! This is the reference algorithm, not a mapping rebuild: an untouched subtree
//! is referenced by its stored identity and its bytes are never read again, so a
//! localized edit costs the affected paths and the join boundaries, never the
//! whole retained mapping. The partition rules below decide the identity of
//! every edited file: a change here changes roots.

use super::coalesce::coalesce_adjacent;
use super::pages::{Entries, Pages, Tree};
use crate::error::{ContentError, ContentResult};
use crate::file::mapping::{ExtentSlice, MAX_ENTRIES, MAX_LEVEL};

/// Splits one subtree at `offset`, in its own coordinates.
///
/// `root` says whether this subtree is the whole tree, which decides the
/// page-partition checks; it is not the position of the edit.
pub(super) fn split(
    pages: &mut Pages<'_>,
    tree: Tree,
    offset: u64,
    root: bool,
) -> ContentResult<(Option<Tree>, Option<Tree>)> {
    let length = tree.bytes();
    if offset > length {
        return Err(ContentError::InvalidRange {
            start: offset,
            end: offset,
            length,
        });
    }
    if offset == 0 {
        return Ok((None, Some(tree)));
    }
    if offset == length {
        return Ok((Some(tree), None));
    }
    match pages.open(tree, root)? {
        Entries::Extents(extents) => {
            let (left, right) = cut(extents, offset)?;
            Ok((Some(leaf(pages, left)?), Some(leaf(pages, right)?)))
        }
        Entries::Children(mut children) => {
            let mut before = 0;
            let index = children
                .iter()
                .position(|child| {
                    let end = before + child.bytes();
                    let holds = end >= offset;
                    if !holds {
                        before = end;
                    }
                    holds
                })
                .ok_or(ContentError::InvalidRecord("split child index"))?;
            let suffix = children.split_off(index + 1);
            let child = children
                .pop()
                .ok_or(ContentError::InvalidRecord("split child index"))?;
            let (left, right) = split(pages, child, offset - before, false)?;
            let prefix = root_from_children(pages, children)?;
            let suffix = root_from_children(pages, suffix)?;
            Ok((
                concat_optional(pages, prefix, left)?,
                concat_optional(pages, right, suffix)?,
            ))
        }
    }
}

/// Cuts a leaf's extents at `offset`, which lies inside them.
fn cut(
    mut extents: Vec<ExtentSlice>,
    offset: u64,
) -> ContentResult<(Vec<ExtentSlice>, Vec<ExtentSlice>)> {
    let mut start = 0_u64;
    let index = extents
        .iter()
        .position(|extent| {
            let end = start + u64::from(extent.logical_length());
            let across = end > offset;
            if !across {
                start = end;
            }
            across
        })
        .ok_or(ContentError::InvalidRecord("split extent index"))?;
    let mut right = extents.split_off(index);
    if start < offset {
        let across = right[0];
        let length = u32::try_from(offset - start).map_err(|_| ContentError::LengthOverflow)?;
        extents.push(ExtentSlice::new(
            across.payload_object_id(),
            across.source_offset(),
            length,
        )?);
        right[0] = ExtentSlice::new(
            across.payload_object_id(),
            across
                .source_offset()
                .checked_add(length)
                .ok_or(ContentError::LengthOverflow)?,
            across.logical_length() - length,
        )?;
    }
    Ok((extents, right))
}

/// Joins two optional subtrees, keeping both sides when either is absent.
pub(super) fn concat_optional(
    pages: &mut Pages<'_>,
    left: Option<Tree>,
    right: Option<Tree>,
) -> ContentResult<Option<Tree>> {
    match (left, right) {
        (None, value) | (value, None) => Ok(value),
        (Some(left), Some(right)) => {
            join(pages, Side::Closed(left), Side::Closed(right), 0).map(Some)
        }
    }
}

/// One side of a join: a subtree, or the page the join above already opened.
///
/// The boundary child of a taller side is opened under its **non-root** context,
/// the stricter one, and travels into the join instead of being read a second
/// time under the weaker root context.
enum Side {
    Closed(Tree),
    Open(u8, Entries),
}

impl Side {
    fn level(&self) -> u8 {
        match self {
            Self::Closed(tree) => tree.level(),
            Self::Open(level, _) => *level,
        }
    }

    fn open(self, pages: &mut Pages<'_>) -> ContentResult<Entries> {
        match self {
            Self::Closed(tree) => pages.open(tree, true),
            Self::Open(_, entries) => Ok(entries),
        }
    }

    fn children(self, pages: &mut Pages<'_>) -> ContentResult<Vec<Tree>> {
        match self.open(pages)? {
            Entries::Children(children) => Ok(children),
            Entries::Extents(_) => Err(ContentError::WrongLogicalRole),
        }
    }
}

/// Joins two subtrees, which may have different heights.
fn join(pages: &mut Pages<'_>, left: Side, right: Side, depth: u8) -> ContentResult<Tree> {
    if depth > MAX_LEVEL {
        return Err(ContentError::MappingDepthExceeded);
    }
    if left.level() == right.level() {
        let left = left.open(pages)?;
        let right = right.open(pages)?;
        return match (left, right) {
            (Entries::Extents(mut extents), Entries::Extents(other)) => {
                append(&mut extents, other);
                root_from_extents(pages, extents)
            }
            (Entries::Children(mut children), Entries::Children(other)) => {
                children.extend(other);
                root_from_children(pages, children)?
                    .ok_or(ContentError::InvalidRecord("empty branch concat"))
            }
            _ => Err(ContentError::WrongLogicalRole),
        };
    }
    // The taller side is dismantled into the page at the boundary, which the
    // shorter side joins, and a page of the rest.
    if left.level() > right.level() {
        let mut children = left.children(pages)?;
        let last = children
            .pop()
            .ok_or(ContentError::InvalidRecord("empty branch"))?;
        let last = Side::Open(last.level(), pages.open(last, false)?);
        let prefix = root_from_children(pages, children)?;
        let boundary = join(pages, last, right, depth + 1)?;
        return match prefix {
            None => Ok(boundary),
            Some(prefix) => adjoin(pages, prefix, boundary, depth),
        };
    }
    let mut children = right.children(pages)?;
    if children.is_empty() {
        return Err(ContentError::InvalidRecord("empty branch"));
    }
    let first = children.remove(0);
    let first = Side::Open(first.level(), pages.open(first, false)?);
    let boundary = join(pages, left, first, depth + 1)?;
    match root_from_children(pages, children)? {
        None => Ok(boundary),
        Some(suffix) => adjoin(pages, boundary, suffix, depth),
    }
}

/// Joins a joined boundary page and the rest of the taller side, whose levels
/// differ by at most one: the lower one becomes a child of the higher.
fn adjoin(pages: &mut Pages<'_>, left: Tree, right: Tree, depth: u8) -> ContentResult<Tree> {
    let (left_level, right_level) = (left.level(), right.level());
    let children = if left_level == right_level {
        return join(pages, Side::Closed(left), Side::Closed(right), depth + 1);
    } else if left_level.checked_add(1) == Some(right_level) {
        let mut children = Side::Closed(right).children(pages)?;
        children.insert(0, left);
        children
    } else if right_level.checked_add(1) == Some(left_level) {
        let mut children = Side::Closed(left).children(pages)?;
        children.push(right);
        children
    } else {
        return Err(ContentError::InvalidRecord("concat levels"));
    };
    root_from_children(pages, children)?.ok_or(ContentError::InvalidRecord("empty concat"))
}

/// Appends a leaf's extents to those before it.
///
/// Only the pair at the seam can be contiguous slices of one payload, which the
/// canonical partition forbids from staying separate: every page is canonical.
fn append(extents: &mut Vec<ExtentSlice>, mut other: Vec<ExtentSlice>) {
    if let (Some(last), Some(first)) = (extents.last().copied(), other.first_mut()) {
        if let Some(merged) = coalesce_adjacent(last, *first) {
            extents.pop();
            *first = merged;
        }
    }
    extents.append(&mut other);
}

/// Root for a whole list of extents, half-partitioning when the page is full.
fn root_from_extents(pages: &mut Pages<'_>, mut extents: Vec<ExtentSlice>) -> ContentResult<Tree> {
    if extents.len() <= MAX_ENTRIES {
        return leaf(pages, extents);
    }
    let right = extents.split_off(extents.len() / 2);
    let left = leaf(pages, extents)?;
    let right = leaf(pages, right)?;
    branch(pages, vec![left, right])
}

/// Root for a whole list of children, collapsing one child and half-partitioning
/// when the page is full.
fn root_from_children(
    pages: &mut Pages<'_>,
    mut children: Vec<Tree>,
) -> ContentResult<Option<Tree>> {
    if children.len() <= 1 {
        return Ok(children.pop());
    }
    if children.len() <= MAX_ENTRIES {
        return branch(pages, children).map(Some);
    }
    let right = children.split_off(children.len() / 2);
    let left = branch(pages, children)?;
    let right = branch(pages, right)?;
    branch(pages, vec![left, right]).map(Some)
}

/// Holds one leaf page.
pub(super) fn leaf(pages: &mut Pages<'_>, extents: Vec<ExtentSlice>) -> ContentResult<Tree> {
    pages.hold(0, Entries::Extents(extents)).map(Tree::Held)
}

/// Holds one branch page over children of one level.
fn branch(pages: &mut Pages<'_>, children: Vec<Tree>) -> ContentResult<Tree> {
    let below = children
        .first()
        .ok_or(ContentError::InvalidRecord("empty branch"))?
        .level();
    if children.iter().any(|child| child.level() != below) {
        return Err(ContentError::InvalidRecord("mixed branch levels"));
    }
    let level = below
        .checked_add(1)
        .ok_or(ContentError::MappingDepthExceeded)?;
    pages
        .hold(level, Entries::Children(children))
        .map(Tree::Held)
}
