//! Ordered difference of two immutable sorted trees that skips shared pages.
//!
//! Both trees are content-addressed B+trees in one canonical page grammar, so a
//! child page with the same identity on both sides holds the same rows. The
//! walk keeps one ordered frontier per side and expands a page only when its
//! identity differs from the page facing it. Unchanged subtrees are never read:
//! the pages read grow with the changed rows times the tree depth, not with the
//! size of either tree. Resident state is the two frontiers, bounded by depth
//! times page fan-out, and at most [`READ_AHEAD_PAGES`] pages read ahead.
//!
//! A page to expand is read together with the pages that follow it on its
//! side at the same level and that the walk will certainly expand too, in one
//! batched demand (#95): a Store then locates them and their pooled values in
//! one round trip instead of one per page. When both fronts expand at once,
//! both sides' pages go in that one demand (#810). A complete walk expands all
//! pages it reads ahead. A paged walk limits read-ahead to its window.
//!
//! Which pages are certain (#810 F4): each frontier page carries the largest
//! key its parent records for it. A page is skipped only against a page of
//! the same identity, so the same rows and the same largest key, on the other
//! side. The other side's unconsumed frontier is in key order: its visible
//! pages at the level are excluded by identity, and its hidden ones lie in
//! the visible pages above the level, which hold only keys above the key of
//! the item before the first of them. A following page whose largest key is
//! at most that key can therefore meet no identical page and is expanded.

use std::collections::{HashMap, HashSet, VecDeque};

use crate::error::{ContentError, ContentResult};
use crate::filesystem::limits::{MAXIMUM_PAGE_BYTES, MAXIMUM_TREE_LEVEL};
use crate::filesystem::tree::pages::format::Format;
use crate::object::{AuthenticatedObjects, ObjectId};

/// Work one difference walk performed.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DifferenceWork {
    /// Pages read and decoded.
    pub pages_read: u64,
    /// Pages skipped because both sides held the same identity.
    pub pages_shared: u64,
    /// Rows compared.
    pub rows_compared: u64,
}

impl DifferenceWork {
    /// Adds another walk's counts.
    pub fn add(&mut self, other: Self) {
        self.pages_read = self.pages_read.saturating_add(other.pages_read);
        self.pages_shared = self.pages_shared.saturating_add(other.pages_shared);
        self.rows_compared = self.rows_compared.saturating_add(other.rows_compared);
    }
}

/// Pages one walk keeps read ahead at most, so their bodies stay within
/// `READ_AHEAD_PAGES * MAXIMUM_PAGE_BYTES` (1 MiB); also the most one
/// batched demand asks for.
pub const READ_AHEAD_PAGES: usize = 128;
const _: () = assert!(READ_AHEAD_PAGES * MAXIMUM_PAGE_BYTES <= 1024 * 1024);

enum Item<K, V> {
    /// A page and the largest key its parent records for it (none for a
    /// root).
    Page {
        id: ObjectId,
        level: u8,
        max: Option<K>,
    },
    Row {
        key: K,
        value: V,
    },
}

/// Calls `visit(key, left, right)` once for every key whose value differs,
/// in key order. An absent tree (`None`) is empty.
pub(crate) fn difference<F: Format>(
    reader: &dyn AuthenticatedObjects,
    left: Option<ObjectId>,
    right: Option<ObjectId>,
    work: &mut DifferenceWork,
    mut visit: impl FnMut(&F::Key, Option<&F::Value>, Option<&F::Value>) -> ContentResult<()>,
) -> ContentResult<()>
where
    F::Value: PartialEq,
{
    let mut walk = Difference::<F>::new(left, right, None);
    let mut ahead = ReadAhead::new(READ_AHEAD_PAGES);
    while let Some((key, left, right)) = walk.next(reader, &mut ahead, work)? {
        visit(&key, left.as_ref(), right.as_ref())?;
    }
    Ok(())
}

type Frontier<F> = VecDeque<Item<<F as Format>::Key, <F as Format>::Value>>;
type Change<F> = (
    <F as Format>::Key,
    Option<<F as Format>::Value>,
    Option<<F as Format>::Value>,
);

/// A seekable ordered comparison. The frontiers survive a window refill.
pub(crate) struct Difference<F: Format> {
    left: Frontier<F>,
    right: Frontier<F>,
    from: Option<F::Key>,
}

/// Speculative bodies share one budget across an entire path walk.
pub(crate) struct ReadAhead {
    limit: usize,
    pages: HashMap<ObjectId, Vec<u8>>,
}

impl ReadAhead {
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            limit: limit.min(READ_AHEAD_PAGES),
            pages: HashMap::new(),
        }
    }

    fn room(&self) -> usize {
        self.limit - self.pages.len()
    }
}

impl<F: Format> Difference<F>
where
    F::Value: PartialEq,
{
    /// The optional lower boundary is inclusive on both sides.
    pub(crate) fn new(
        left: Option<ObjectId>,
        right: Option<ObjectId>,
        from: Option<F::Key>,
    ) -> Self {
        let start = |root: Option<ObjectId>| {
            root.map(|id| Item::Page {
                id,
                level: MAXIMUM_TREE_LEVEL,
                max: None,
            })
            .into_iter()
            .collect()
        };
        Self {
            left: start(left),
            right: start(right),
            from,
        }
    }

    pub(crate) fn next(
        &mut self,
        reader: &dyn AuthenticatedObjects,
        ahead: &mut ReadAhead,
        work: &mut DifferenceWork,
    ) -> ContentResult<Option<Change<F>>> {
        let (left, right) = (&mut self.left, &mut self.right);
        loop {
            let expand = match (left.front(), right.front()) {
                (None, None) => return Ok(None),
                (Some(Item::Page { id: a, .. }), Some(Item::Page { id: b, .. })) if a == b => {
                    left.pop_front();
                    right.pop_front();
                    work.pages_shared = work.pages_shared.saturating_add(1);
                    continue;
                }
                (Some(Item::Page { level: a, .. }), Some(Item::Page { level: b, .. })) => {
                    (a >= b, b >= a)
                }
                (Some(Item::Page { .. }), _) => (true, false),
                (_, Some(Item::Page { .. })) => (false, true),
                (Some(Item::Row { key: a, value: x }), Some(Item::Row { key: b, value: y })) => {
                    work.rows_compared = work.rows_compared.saturating_add(1);
                    match a.cmp(b) {
                        std::cmp::Ordering::Less => {
                            let (key, value) = pop_row(left);
                            return Ok(Some((key, Some(value), None)));
                        }
                        std::cmp::Ordering::Greater => {
                            let (key, value) = pop_row(right);
                            return Ok(Some((key, None, Some(value))));
                        }
                        std::cmp::Ordering::Equal if x != y => {
                            let (key, before) = pop_row(left);
                            let (_, after) = pop_row(right);
                            return Ok(Some((key, Some(before), Some(after))));
                        }
                        std::cmp::Ordering::Equal => {
                            left.pop_front();
                            right.pop_front();
                            continue;
                        }
                    }
                }
                (Some(Item::Row { .. }), None) => {
                    let (key, value) = pop_row(left);
                    return Ok(Some((key, Some(value), None)));
                }
                (None, Some(Item::Row { .. })) => {
                    let (key, value) = pop_row(right);
                    return Ok(Some((key, None, Some(value))));
                }
            };
            if expand.0 && expand.1 {
                fill(reader, left, right, ahead)?;
            }
            if expand.0 {
                open::<F>(reader, left, right, ahead, work, self.from.as_ref())?;
            }
            if expand.1 {
                open::<F>(reader, right, left, ahead, work, self.from.as_ref())?;
            }
        }
    }

    /// Passes over every key below `key` without reading it: the rows and
    /// pages that lie wholly before it leave both frontiers unread, and a page
    /// opened later keeps only its rows at or after it. A walk asked about a
    /// few ascending keys so reads the pages on the way to them, not every
    /// differing page in between. A key at or below the walk's lower boundary
    /// changes nothing.
    pub(crate) fn seek(&mut self, key: &F::Key, ahead: &mut ReadAhead) {
        if self.from.as_ref().is_some_and(|from| from >= key) {
            return;
        }
        for side in [&mut self.left, &mut self.right] {
            while let Some(item) = side.front() {
                let before = match item {
                    Item::Row { key: row, .. } => row < key,
                    Item::Page { max, .. } => max.as_ref().is_some_and(|max| max < key),
                };
                if !before {
                    break;
                }
                if let Some(Item::Page { id, .. }) = side.pop_front() {
                    ahead.pages.remove(&id);
                }
            }
        }
        self.from = Some(key.clone());
    }
}

/// One page of a [`LeafProbe`] frontier: its identity, its level (a root's
/// is not known before it is read) and the largest key its parent records
/// for it (none for a root).
struct Probed<K> {
    id: ObjectId,
    level: u8,
    max: Option<K>,
}

/// Counts the leaf pages two trees of one format do not share, reading only
/// their branch pages (and a root that is a leaf). Shared pages are skipped
/// as [`Difference`] skips them; two different leaves facing each other are
/// passed unread, the one whose keys end first first. Where leaf boundaries
/// moved the count is not exact: it ranks the sides of a merge, nothing more.
pub(crate) struct LeafProbe<F: Format> {
    left: VecDeque<Probed<F::Key>>,
    right: VecDeque<Probed<F::Key>>,
    /// Leaf pages passed that the other tree does not hold there.
    pub(crate) leaves: u64,
}

/// One step of a [`LeafProbe`].
enum Step {
    Shared,
    /// Pass the facing leaf ending first (`Less`: the left one), or both.
    Pass(std::cmp::Ordering),
    /// Read the front page, of the left tree when true.
    Open(bool),
}

impl<F: Format> LeafProbe<F> {
    pub(crate) fn new(left: ObjectId, right: ObjectId) -> Self {
        let root = |id| {
            VecDeque::from([Probed {
                id,
                level: MAXIMUM_TREE_LEVEL,
                max: None,
            }])
        };
        Self {
            left: root(left),
            right: root(right),
            leaves: 0,
        }
    }

    /// Takes at most `steps` steps; true once both trees are passed.
    pub(crate) fn run(
        &mut self,
        reader: &dyn AuthenticatedObjects,
        steps: u64,
        work: &mut DifferenceWork,
    ) -> ContentResult<bool> {
        for _ in 0..steps {
            let step = match (self.left.front(), self.right.front()) {
                (None, None) => break,
                (Some(a), Some(b)) if a.id == b.id => Step::Shared,
                (Some(a), Some(b)) if a.level == 0 && b.level == 0 => {
                    // A root's keys end last.
                    Step::Pass(match (&a.max, &b.max) {
                        (Some(x), Some(y)) => x.cmp(y),
                        (Some(_), None) => std::cmp::Ordering::Less,
                        (None, Some(_)) => std::cmp::Ordering::Greater,
                        (None, None) => std::cmp::Ordering::Equal,
                    })
                }
                (Some(a), Some(b)) => Step::Open(a.level >= b.level),
                (Some(a), None) if a.level == 0 => Step::Pass(std::cmp::Ordering::Less),
                (Some(_), None) => Step::Open(true),
                (None, Some(b)) if b.level == 0 => Step::Pass(std::cmp::Ordering::Greater),
                (None, Some(_)) => Step::Open(false),
            };
            match step {
                Step::Shared => {
                    self.left.pop_front();
                    self.right.pop_front();
                    work.pages_shared = work.pages_shared.saturating_add(1);
                }
                Step::Pass(order) => {
                    if order.is_le() {
                        self.left.pop_front();
                        self.leaves += 1;
                    }
                    if order.is_ge() {
                        self.right.pop_front();
                        self.leaves += 1;
                    }
                }
                Step::Open(left) => {
                    let side = if left {
                        &mut self.left
                    } else {
                        &mut self.right
                    };
                    probe_open::<F>(reader, side, work)?;
                }
            }
        }
        Ok(self.left.is_empty() && self.right.is_empty())
    }
}

/// Replaces a probe's front branch page with its child pages; a root that is
/// a leaf stays, now known as one.
fn probe_open<F: Format>(
    reader: &dyn AuthenticatedObjects,
    side: &mut VecDeque<Probed<F::Key>>,
    work: &mut DifferenceWork,
) -> ContentResult<()> {
    let page = side
        .pop_front()
        .ok_or(ContentError::InvalidRecord("probe frontier"))?;
    let wire = F::decode(&reader.read_canonical(page.id)?)?;
    work.pages_read = work.pages_read.saturating_add(1);
    if wire.level == 0 {
        side.push_front(Probed { level: 0, ..page });
        return Ok(());
    }
    for entry in wire.entries.into_iter().rev() {
        let id = entry
            .child
            .ok_or(ContentError::InvalidRecord("sorted page row"))?;
        side.push_front(Probed {
            id,
            level: wire.level - 1,
            max: Some(entry.key),
        });
    }
    Ok(())
}

fn pop_row<K, V>(side: &mut VecDeque<Item<K, V>>) -> (K, V) {
    match side.pop_front() {
        Some(Item::Row { key, value }) => (key, value),
        _ => unreachable!("the frontier starts with a row"),
    }
}

/// Replaces the front page with its rows or child pages, in key order. A
/// page not read ahead is read with the pages [`ahead_of`] adds.
fn open<F: Format>(
    reader: &dyn AuthenticatedObjects,
    side: &mut VecDeque<Item<F::Key, F::Value>>,
    other: &VecDeque<Item<F::Key, F::Value>>,
    ahead: &mut ReadAhead,
    work: &mut DifferenceWork,
    from: Option<&F::Key>,
) -> ContentResult<()> {
    let Some(Item::Page { id, level, .. }) = side.pop_front() else {
        return Err(ContentError::InvalidRecord("difference frontier"));
    };
    let body = match ahead.pages.remove(&id) {
        Some(body) => body,
        None => {
            let ids = ahead_of(id, level, side, other, &ahead.pages, ahead.room(), &[]);
            if ids.len() == 1 {
                reader.read_canonical(id)?
            } else {
                read_ahead(reader, &ids, &mut ahead.pages)?;
                ahead
                    .pages
                    .remove(&id)
                    .ok_or(ContentError::InvalidRecord("read-ahead cardinality"))?
            }
        }
    };
    let wire = F::decode(&body)?;
    work.pages_read = work.pages_read.saturating_add(1);
    for entry in wire.entries.into_iter().rev() {
        // A branch row's key is its child's maximum. The whole child lies
        // before the resume point when that maximum does.
        if from.is_some_and(|from| &entry.key < from) {
            break;
        }
        let item = match (entry.child, entry.value) {
            (Some(child), None) if wire.level > 0 => Item::Page {
                id: child,
                level: wire.level - 1,
                max: Some(entry.key),
            },
            (None, Some(value)) if wire.level == 0 => Item::Row {
                key: entry.key,
                value,
            },
            _ => return Err(ContentError::InvalidRecord("sorted page row")),
        };
        side.push_front(item);
    }
    Ok(())
}

/// Reads `ids` in one demand and keeps their bodies ahead.
fn read_ahead(
    reader: &dyn AuthenticatedObjects,
    ids: &[ObjectId],
    ahead: &mut HashMap<ObjectId, Vec<u8>>,
) -> ContentResult<()> {
    let bodies = reader.read_canonical_batch(ids)?;
    if bodies.len() != ids.len() {
        return Err(ContentError::InvalidRecord("read-ahead cardinality"));
    }
    ahead.extend(ids.iter().copied().zip(bodies));
    Ok(())
}

/// Before both fronts expand at one level: reads both front pages and the
/// pages [`ahead_of`] adds on each side in one demand. Fewer than two pages
/// are left to [`open`], which reads them as before.
fn fill<K: Ord, V>(
    reader: &dyn AuthenticatedObjects,
    l: &VecDeque<Item<K, V>>,
    r: &VecDeque<Item<K, V>>,
    ahead: &mut ReadAhead,
) -> ContentResult<()> {
    let mut ids = Vec::new();
    for (side, other) in [(l, r), (r, l)] {
        let Some(Item::Page { id, level, .. }) = side.front() else {
            continue;
        };
        let room = ahead.room().saturating_sub(ids.len());
        if room == 0 || ahead.pages.contains_key(id) || ids.contains(id) {
            continue;
        }
        let more = ahead_of(*id, *level, side, other, &ahead.pages, room, &ids);
        ids.extend(more);
    }
    if ids.len() < 2 {
        return Ok(());
    }
    read_ahead(reader, &ids, &mut ahead.pages)
}

/// `id`, then the pages after it on `side` at the same `level` that the walk
/// will certainly expand, at most `room` in all, none of `taken`. A page
/// whose identity `other` shows now may be skipped as shared, so it is left
/// out. When `other` holds a page above `level`, a page of `other` hidden
/// below it could share an identity too; those hold only keys above the key
/// of the item before `other`'s first such page, so only the pages whose
/// largest key is at most that key are taken (the module's rule). Every
/// page taken then meets rows, lower pages or a different page and is
/// expanded. Stops at the first row or page of another level.
fn ahead_of<K: Ord, V>(
    id: ObjectId,
    level: u8,
    side: &VecDeque<Item<K, V>>,
    other: &VecDeque<Item<K, V>>,
    ahead: &HashMap<ObjectId, Vec<u8>>,
    room: usize,
    taken: &[ObjectId],
) -> Vec<ObjectId> {
    let mut ids = vec![id];
    if room <= 1 {
        return ids;
    }
    let mut facing = HashSet::new();
    // `Some(bound)` once a page above `level` is found: the largest key a
    // taken page may have (`None`: no page may be taken).
    let mut bound: Option<Option<&K>> = None;
    let mut before: Option<&K> = None;
    for item in other {
        match item {
            Item::Page { level: above, .. } if *above > level => {
                bound = Some(before);
                break;
            }
            Item::Page { id, max, .. } => {
                facing.insert(*id);
                before = max.as_ref();
            }
            Item::Row { key, .. } => before = Some(key),
        }
    }
    if bound == Some(None) {
        return ids;
    }
    for item in side {
        match item {
            Item::Page {
                id: next,
                level: same,
                max,
            } if *same == level => {
                if *next == id {
                    continue;
                }
                if ids.len() == room {
                    break;
                }
                if let Some(Some(bound)) = bound {
                    if max.as_ref().is_none_or(|max| max > bound) {
                        break;
                    }
                }
                if !facing.contains(next)
                    && !ahead.contains_key(next)
                    && !ids.contains(next)
                    && !taken.contains(next)
                {
                    ids.push(*next);
                }
            }
            _ => break,
        }
    }
    ids
}
