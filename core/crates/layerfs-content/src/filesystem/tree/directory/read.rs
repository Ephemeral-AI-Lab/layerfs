//! Grouped directory lookups and bounded, resumable listing.
//!
//! A lookup walks one root-to-leaf path. A batch of lookups shares ancestor
//! acquisition instead of descending from the root once per name, and returns
//! results in demand order including duplicates. Listing is bounded by both entry
//! count and bytes, and its continuation is the last delivered name, so a caller
//! resumes exactly where it stopped across variable-length names and page
//! boundaries without rescanning or skipping.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::error::{ContentError, ContentResult};
use crate::filesystem::name::path::PathName;
use crate::filesystem::objects::MAXIMUM_READ_DEMANDS;
use crate::filesystem::tree::pages::decoded::{self, Decoded, Role};
use crate::filesystem::tree::pages::finish::DirectoryRoot;
use crate::filesystem::tree::pages::format::{
    CompactDirectory, Format, Wire, WireEntry, DIRECTORY_LEAF_SERIAL_BYTES, NAME_LENGTH_BYTES,
};
use crate::object::{AuthenticatedObjects, ObjectId};

/// Work one directory read performed.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DirectoryReadWork {
    /// Pages read.
    pub pages_read: u64,
    /// Canonical read waves issued.
    pub read_waves: u64,
    /// Names resolved.
    pub names_resolved: u64,
}

/// The names one listing has room for before it grows.
const LISTED_NAMES: usize = 256;

/// One bounded listing page.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ListingPage {
    /// Bindings in name order.
    pub entries: Vec<(PathName, u64)>,
    /// Name to resume after, when the page is not the end of the directory.
    pub continuation: Option<PathName>,
}

/// Resolves one name to its inode serial.
pub fn lookup(
    reader: &dyn AuthenticatedObjects,
    root: DirectoryRoot,
    name: &PathName,
) -> ContentResult<Option<u64>> {
    let mut work = DirectoryReadWork::default();
    lookup_counted(reader, root, name, &mut work)
}

/// Resolves one name to its inode serial and reports the work it cost.
pub fn lookup_counted(
    reader: &dyn AuthenticatedObjects,
    root: DirectoryRoot,
    name: &PathName,
    work: &mut DirectoryReadWork,
) -> ContentResult<Option<u64>> {
    let mut cursor = Binding::new(root.0);
    loop {
        work.pages_read = work.pages_read.saturating_add(1);
        work.read_waves = work.read_waves.saturating_add(1);
        let decoded = decoded::page(reader, cursor.id, Role::Directory)?;
        match cursor.step(&decoded, name)? {
            BindingStep::Leaf(answer) => return Ok(answer),
            BindingStep::PastEnd => return Ok(None),
            BindingStep::Child => {}
        }
    }
}

/// Whole leaf pages of one directory ([`leaves_of`]).
#[derive(Default)]
pub struct Leaves {
    /// Their bindings, the asked leaf's first.
    pub entries: Vec<(PathName, u64)>,
    /// The branch page right above them, and their places in it: none when
    /// the directory is one leaf.
    pub places: Option<(ObjectId, Vec<usize>)>,
}

/// Every binding of the leaf page that holds `name`, or would, and of up to
/// `more` other leaves of the same branch that `taken` does not name, the ones
/// after it first, in one demand.
pub fn leaves_of(
    reader: &dyn AuthenticatedObjects,
    root: DirectoryRoot,
    name: &PathName,
    more: usize,
    taken: impl Fn(ObjectId, usize) -> bool,
    work: &mut DirectoryReadWork,
) -> ContentResult<Leaves> {
    let mut cursor = Binding::new(root.0);
    let mut above: Option<(ObjectId, Arc<Decoded>)> = None;
    let mut found = Leaves::default();
    loop {
        work.pages_read = work.pages_read.saturating_add(1);
        work.read_waves = work.read_waves.saturating_add(1);
        let (id, decoded) = (
            cursor.id,
            decoded::page(reader, cursor.id, Role::Directory)?,
        );
        match cursor.step(&decoded, name)? {
            BindingStep::PastEnd => return Ok(found),
            BindingStep::Child => above = Some((id, decoded)),
            BindingStep::Leaf(_) => {
                take_leaf(&mut found.entries, decoded.directory_wire()?);
                break;
            }
        }
    }
    let Some((branch, page)) = above else {
        return Ok(found);
    };
    let rows = &page.directory_wire()?.entries;
    let at = rows.partition_point(|row| row.key < *name);
    let others: Vec<usize> = (at + 1..rows.len())
        .chain((0..at).rev())
        .filter(|place| !taken(branch, *place))
        .take(more)
        .collect();
    let child = |place: &usize| rows[*place].child;
    let ids: Vec<ObjectId> = others
        .iter()
        .map(child)
        .collect::<Option<_>>()
        .ok_or(ContentError::InvalidRecord("directory child"))?;
    if !ids.is_empty() {
        work.read_waves = work.read_waves.saturating_add(1);
        work.pages_read = work.pages_read.saturating_add(ids.len() as u64);
        for (leaf, place) in decoded::pages(reader, &ids, Role::Directory)?
            .iter()
            .zip(&others)
        {
            let wire = checked(leaf, false, Some(0), Some(&rows[*place].key))?;
            take_leaf(&mut found.entries, wire);
        }
    }
    found.places = Some((branch, std::iter::once(at).chain(others).collect()));
    Ok(found)
}

fn take_leaf(entries: &mut Vec<(PathName, u64)>, wire: &Wire<PathName, u64>) {
    let rows = wire.entries.iter();
    entries.extend(rows.filter_map(|row| Some((row.key.clone(), row.value?))));
}

/// One root-to-name descent. Point and history reads use the same fences
/// even when several historical roots share a decoded child.
pub(crate) struct Binding {
    pub(crate) id: ObjectId,
    expected: Option<(u8, PathName)>,
    minimum: Option<PathName>,
}

pub(crate) enum BindingStep {
    Leaf(Option<u64>),
    PastEnd,
    Child,
}

impl Binding {
    pub(crate) fn new(id: ObjectId) -> Self {
        Self {
            id,
            expected: None,
            minimum: None,
        }
    }

    pub(crate) fn step(
        &mut self,
        decoded: &Decoded,
        name: &PathName,
    ) -> ContentResult<BindingStep> {
        let wire = checked_binding(decoded, self.expected.as_ref(), self.minimum.as_ref())?;
        if wire.level == 0 {
            return Ok(BindingStep::Leaf(leaf_value(wire, name)));
        }
        let at = wire.entries.partition_point(|entry| entry.key < *name);
        if at == wire.entries.len() {
            return Ok(BindingStep::PastEnd);
        }
        *self = self.child(wire, at)?;
        Ok(BindingStep::Child)
    }

    /// Only the leftmost child inherits our lower fence. A grouped descent
    /// visits each selected child once, so it can move that fence too.
    fn child(&mut self, wire: &Wire<PathName, u64>, at: usize) -> ContentResult<Self> {
        let entry = &wire.entries[at];
        Ok(Self {
            id: entry
                .child
                .ok_or(ContentError::InvalidRecord("directory child"))?,
            expected: Some((wire.level - 1, entry.key.clone())),
            minimum: if at == 0 {
                self.minimum.take()
            } else {
                Some(wire.entries[at - 1].key.clone())
            },
        })
    }
}

fn leaf_value(wire: &Wire<PathName, u64>, name: &PathName) -> Option<u64> {
    wire.entries
        .binary_search_by(|entry| entry.key.cmp(name))
        .ok()
        .map(|at| wire.entries[at].value.expect("directory leaf value"))
}

/// Resolves many names, sharing each level's demand wave across the batch.
///
/// Requests that descend into the same child page are grouped, so one page is
/// read once per level instead of once per name. A wide level is issued in
/// authenticated group reads of at most `MAXIMUM_READ_DEMANDS` pages.
/// Results keep demand order and include every
/// duplicate request.
pub fn lookup_many(
    reader: &dyn AuthenticatedObjects,
    root: DirectoryRoot,
    names: &[PathName],
    work: &mut DirectoryReadWork,
) -> ContentResult<Vec<Option<u64>>> {
    lookup_by(reader, root, names.len(), |i| &names[i], work)
}

impl ListingPage {
    /// Resolve the listed names in another directory, in listing order.
    pub fn lookup_in(
        &self,
        reader: &dyn AuthenticatedObjects,
        root: DirectoryRoot,
        work: &mut DirectoryReadWork,
    ) -> ContentResult<Vec<Option<u64>>> {
        let entries = &self.entries;
        lookup_by(reader, root, entries.len(), |i| &entries[i].0, work)
    }
}

fn lookup_by<'n>(
    reader: &dyn AuthenticatedObjects,
    root: DirectoryRoot,
    count: usize,
    name: impl Fn(usize) -> &'n PathName,
    work: &mut DirectoryReadWork,
) -> ContentResult<Vec<Option<u64>>> {
    if count == 0 {
        return Ok(Vec::new());
    }
    let roots = vec![(Binding::new(root.0), (0..count).collect())];
    descend(reader, roots, count, name, work)
}

/// Resolves names of several directories: answer `i` is `demands[i].1` in the
/// directory `demands[i].0`, in demand order, duplicates included.
///
/// Every directory descends together, one level per wave, so the waves number
/// the height of the tallest directory, not the directories.
pub fn lookup_directories(
    reader: &dyn AuthenticatedObjects,
    demands: &[(DirectoryRoot, PathName)],
    work: &mut DirectoryReadWork,
) -> ContentResult<Vec<Option<u64>>> {
    lookup_names(reader, demands, work)
}

/// A demand may borrow the name its caller already holds for the wave.
pub(crate) fn lookup_names<N: std::borrow::Borrow<PathName>>(
    reader: &dyn AuthenticatedObjects,
    demands: &[(DirectoryRoot, N)],
    work: &mut DirectoryReadWork,
) -> ContentResult<Vec<Option<u64>>> {
    lookup_indexed(
        reader,
        demands.iter().map(|(root, _)| Some(*root)),
        |index| demands[index].1.borrow(),
        work,
    )
}

/// Group the original name indices by root. A missing or non-directory
/// parent leaves its answer empty without issuing a directory demand.
pub(crate) fn lookup_indexed<'n>(
    reader: &dyn AuthenticatedObjects,
    parents: impl ExactSizeIterator<Item = Option<DirectoryRoot>>,
    name: impl Fn(usize) -> &'n PathName,
    work: &mut DirectoryReadWork,
) -> ContentResult<Vec<Option<u64>>> {
    let count = parents.len();
    let mut roots: BTreeMap<ObjectId, Vec<usize>> = BTreeMap::new();
    for (index, root) in parents.enumerate() {
        if let Some(root) = root {
            roots.entry(root.0).or_default().push(index);
        }
    }
    let roots = roots
        .into_iter()
        .map(|(root, indices)| (Binding::new(root), indices))
        .collect();
    descend(reader, roots, count, name, work)
}

/// Resolves `count` names, `name(i)` each, under the roots that name their
/// indices, one grouped demand wave per level.
fn descend<'n>(
    reader: &dyn AuthenticatedObjects,
    mut level: Vec<(Binding, Vec<usize>)>,
    count: usize,
    name: impl Fn(usize) -> &'n PathName,
    work: &mut DirectoryReadWork,
) -> ContentResult<Vec<Option<u64>>> {
    let mut answers = vec![None; count];
    let mut depth = 0_u8;
    while !level.is_empty() {
        if depth > crate::filesystem::limits::MAXIMUM_TREE_LEVEL {
            return Err(ContentError::MappingDepthExceeded);
        }
        let mut next = Vec::new();
        for demands in level.chunks_mut(MAXIMUM_READ_DEMANDS) {
            // Two directories may share a page below their roots.
            let mut places = BTreeMap::new();
            let mut ids = Vec::with_capacity(demands.len());
            for (demand, _) in demands.iter() {
                places.entry(demand.id).or_insert_with(|| {
                    ids.push(demand.id);
                    ids.len() - 1
                });
            }
            let pages = decoded::pages(reader, &ids, Role::Directory)?;
            work.read_waves = work.read_waves.saturating_add(1);
            for (demand, indices) in demands {
                let decoded =
                    pages
                        .get(places[&demand.id])
                        .ok_or(ContentError::BatchCardinality {
                            requested: ids.len(),
                            returned: pages.len(),
                        })?;
                work.pages_read = work.pages_read.saturating_add(1);
                let wire =
                    checked_binding(decoded, demand.expected.as_ref(), demand.minimum.as_ref())?;
                if wire.level == 0 {
                    for &index in indices.iter() {
                        answers[index] = leaf_value(wire, name(index));
                    }
                    continue;
                }
                let mut groups: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
                for &index in indices.iter() {
                    let position = wire
                        .entries
                        .partition_point(|entry| entry.key < *name(index));
                    if position < wire.entries.len() {
                        groups.entry(position).or_default().push(index);
                    }
                }
                for (position, group) in groups {
                    next.push((demand.child(wire, position)?, group));
                }
            }
        }
        level = next;
        depth = depth.saturating_add(1);
    }
    work.names_resolved = work.names_resolved.saturating_add(count as u64);
    Ok(answers)
}

/// Lists bindings strictly after `after`, bounded by count and bytes.
///
/// The continuation is the last name delivered, so a resumed call starts exactly
/// after it. Names are charged by their real encoded width, so a page stops on
/// the entry that would exceed the byte bound rather than on a fixed count, and
/// a subtree whose largest key is not past the cursor is skipped without a read.
pub fn list_after(
    reader: &dyn AuthenticatedObjects,
    root: DirectoryRoot,
    after: Option<&PathName>,
    max_entries: usize,
    max_bytes: usize,
    work: &mut DirectoryReadWork,
) -> ContentResult<ListingPage> {
    list_after_bytes(
        reader,
        root,
        after.map(PathName::as_bytes),
        max_entries,
        max_bytes,
        work,
    )
}
/// Lists after a binary resume boundary. The cursor is not a stored name and
/// need not satisfy the canonical UTF-8 name grammar; encoded names are unchanged.
pub fn list_after_bytes(
    reader: &dyn AuthenticatedObjects,
    root: DirectoryRoot,
    after: Option<&[u8]>,
    max_entries: usize,
    max_bytes: usize,
    work: &mut DirectoryReadWork,
) -> ContentResult<ListingPage> {
    list_with(reader, root, after, max_entries, max_bytes, work, false)
}

/// [`list_after_bytes`] for sequential multi-leaf pagination: on a leaf miss,
/// warms up to [`LEAVES_AHEAD`] neighbouring leaves (<= 256 KiB) via per-object
/// reads when supported, leaving short and cached reads untouched.
pub fn list_after_bytes_ahead(
    reader: &dyn AuthenticatedObjects,
    root: DirectoryRoot,
    after: Option<&[u8]>,
    max_entries: usize,
    max_bytes: usize,
    work: &mut DirectoryReadWork,
) -> ContentResult<ListingPage> {
    list_with(reader, root, after, max_entries, max_bytes, work, true)
}

/// Minimum window for [`list_after_bytes_ahead`] to warm neighbouring leaves.
const AHEAD_MIN_ENTRIES: usize = 8;
const AHEAD_MIN_BYTES: usize = 4096;

fn list_with(
    reader: &dyn AuthenticatedObjects,
    root: DirectoryRoot,
    after: Option<&[u8]>,
    max_entries: usize,
    max_bytes: usize,
    work: &mut DirectoryReadWork,
    ahead: bool,
) -> ContentResult<ListingPage> {
    if after.is_some_and(|key| key.len() > 255) {
        return Err(ContentError::PathLimitExceeded);
    }
    if max_entries == 0 || max_bytes == 0 {
        return Err(ContentError::InvalidRecord("listing limit"));
    }
    let mut page = ListingPage {
        entries: Vec::with_capacity(max_entries.min(LISTED_NAMES)),
        continuation: None,
    };
    let mut bytes = 0_usize;
    let mut take = |name: &PathName, serial: u64| {
        let width = NAME_LENGTH_BYTES + DIRECTORY_LEAF_SERIAL_BYTES + name.as_bytes().len();
        if bytes + width > max_bytes || page.entries.len() == max_entries {
            // One row must fit: an empty page with no continuation is
            // what an exhausted directory looks like, and reporting it
            // for a bound the caller set too low would be a lie.
            let Some((last, _)) = page.entries.last() else {
                return Err(ContentError::ObjectLimitExceeded {
                    limit: max_bytes,
                    actual: width,
                });
            };
            page.continuation = Some(last.clone());
            return Ok(false);
        }
        bytes += width;
        page.entries.push((name.clone(), serial));
        Ok(true)
    };
    let ahead = ahead && max_entries >= AHEAD_MIN_ENTRIES && max_bytes >= AHEAD_MIN_BYTES;
    if ahead {
        visit_after_bytes_ahead(reader, root, after, work, &mut take)?;
    } else {
        visit_after(reader, root, after, work, |k, v, _| take(k, v))?;
    }
    Ok(page)
}

/// Visits bindings strictly after a byte cursor in name order until `each`
/// returns `Ok(false)` or the directory ends, reading one page at a time.
pub fn visit_after_bytes(
    reader: &dyn AuthenticatedObjects,
    root: DirectoryRoot,
    after: Option<&[u8]>,
    work: &mut DirectoryReadWork,
    mut each: impl FnMut(&PathName, u64) -> ContentResult<bool>,
) -> ContentResult<()> {
    if after.is_some_and(|key| key.len() > 255) {
        return Err(ContentError::PathLimitExceeded);
    }
    visit_after(reader, root, after, work, |k, v, _| each(k, v))
}

/// Visits names in byte order after a cursor its caller checked. The traversal keeps its
/// directory-page stack until the last name or the callback's first false.
/// The final callback argument marks the first visited row in each leaf.
pub(crate) fn visit_after(
    reader: &dyn AuthenticatedObjects,
    root: DirectoryRoot,
    after: Option<&[u8]>,
    work: &mut DirectoryReadWork,
    mut each: impl FnMut(&PathName, u64, bool) -> ContentResult<bool>,
) -> ContentResult<()> {
    // The branch pages above the next page, each at the row that names it.
    let mut above: Vec<(Arc<Decoded>, usize)> = Vec::new();
    let mut id = root.0;
    loop {
        let decoded = decoded::page(reader, id, Role::Directory)?;
        work.pages_read = work.pages_read.saturating_add(1);
        work.read_waves = work.read_waves.saturating_add(1);
        let maximum = match above.last() {
            Some((page, at)) => Some(&page.directory_wire()?.entries[*at].key),
            None => None,
        };
        let wire = checked(&decoded, above.is_empty(), None, maximum)?;
        // A row at or before the cursor is passed, and so is the page it names.
        let from = after.map_or(0, |cursor| {
            wire.entries
                .partition_point(|entry| entry.key.as_bytes() <= cursor)
        });
        if wire.level == 0 {
            for (i, entry) in wire.entries[from..].iter().enumerate() {
                let serial = entry.value.expect("directory leaf value");
                if !each(&entry.key, serial, i == 0)? {
                    return Ok(());
                }
            }
            if let Some((_, at)) = above.last_mut() {
                *at += 1;
            }
        } else {
            above.push((decoded, from));
        }
        id = loop {
            let Some((page, at)) = above.last() else {
                return Ok(());
            };
            if let Some(entry) = page.directory_wire()?.entries.get(*at) {
                break entry
                    .child
                    .ok_or(ContentError::InvalidRecord("directory child"))?;
            }
            above.pop();
            if let Some((_, at)) = above.last_mut() {
                *at += 1;
            }
        };
    }
}

/// Leaf pages one demand of [`visit_ahead`] reads: at most 256 KiB of
/// canonical bytes.
const LEAVES_AHEAD: usize = 32;

/// A queued page and the level and largest name its parent recorded.
type Pending = (ObjectId, Option<(u8, PathName)>);

fn is_leaf(page: &Pending) -> bool {
    matches!(page, (_, Some((0, _))))
}

/// Both read-ahead policies consume pages in stack order. A grouped demand
/// contains only leaves, checked before use, so it cannot queue more children.
fn next_entries<'a>(
    waiting: &mut Vec<Pending>,
    decoded: &'a Decoded,
    after: Option<&[u8]>,
) -> ContentResult<&'a [WireEntry<PathName, u64>]> {
    let (_, expected) = waiting.pop().expect("one queued page per decode");
    let wire = checked_binding(decoded, expected.as_ref(), None)?;
    let from = after.map_or(0, |cursor| {
        wire.entries
            .partition_point(|entry| entry.key.as_bytes() <= cursor)
    });
    let entries = &wire.entries[from..];
    if wire.level == 0 {
        return Ok(entries);
    }
    for entry in entries.iter().rev() {
        let child = entry
            .child
            .ok_or(ContentError::InvalidRecord("directory child"))?;
        waiting.push((child, Some((wire.level - 1, entry.key.clone()))));
    }
    Ok(&[])
}

fn visit_next(
    waiting: &mut Vec<Pending>,
    decoded: &Decoded,
    after: Option<&[u8]>,
    each: &mut impl FnMut(&PathName, u64) -> ContentResult<bool>,
) -> ContentResult<bool> {
    for entry in next_entries(waiting, decoded, after)? {
        if !each(&entry.key, entry.value.expect("directory leaf value"))? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Visits bindings strictly after a byte cursor in name order, serving an
/// already-cached leaf alone and warming up to [`LEAVES_AHEAD`] neighbouring
/// leaves in one per-object demand without retrying failed leaves.
fn visit_after_bytes_ahead(
    reader: &dyn AuthenticatedObjects,
    root: DirectoryRoot,
    after: Option<&[u8]>,
    work: &mut DirectoryReadWork,
    mut each: impl FnMut(&PathName, u64) -> ContentResult<bool>,
) -> ContentResult<()> {
    let can_ahead = reader.decoded_pages().is_some() && reader.batches_read_ahead();
    let mut waiting = vec![(root.0, None)];
    let mut failed: Vec<(ObjectId, crate::object::DeferredError)> = Vec::new();
    while let Some((next, rest)) = waiting.split_last() {
        let id = next.0;
        let decoded = if is_leaf(next) {
            if let Some(pos) = failed.iter().position(|(failed_id, _)| *failed_id == id) {
                return Err((failed.swap_remove(pos).1)());
            }
            if let Some(cached) = decoded::cached_page(reader, id, Role::Directory)? {
                cached
            } else if can_ahead {
                let mut ahead_ids = Vec::new();
                for page in rest.iter().rev() {
                    if ahead_ids.len() + 1 >= LEAVES_AHEAD || !is_leaf(page) {
                        break;
                    }
                    if !failed.iter().any(|(failed_id, _)| *failed_id == page.0) {
                        ahead_ids.push(page.0);
                    }
                }
                let (page, batch_failed) =
                    decoded::page_ahead(reader, id, &ahead_ids, Role::Directory)?;
                failed.extend(batch_failed);
                page
            } else {
                decoded::page(reader, id, Role::Directory)?
            }
        } else {
            decoded::page(reader, id, Role::Directory)?
        };
        work.read_waves = work.read_waves.saturating_add(1);
        work.pages_read = work.pages_read.saturating_add(1);
        if !visit_next(&mut waiting, &decoded, after, &mut each)? {
            break;
        }
    }
    Ok(())
}

/// Visits the bindings after `after` in name order until the first false, for
/// a caller that mostly needs them all. Read up to [`LEAVES_AHEAD`] neighbouring
/// leaves per demand. The stack retains their summaries until each is visited.
pub(crate) fn visit_ahead(
    reader: &dyn AuthenticatedObjects,
    root: DirectoryRoot,
    after: Option<&PathName>,
    mut each: impl FnMut(&PathName, u64) -> ContentResult<bool>,
) -> ContentResult<()> {
    let after = after.map(PathName::as_bytes);
    let mut waiting = vec![(root.0, None)];
    while let Some((next, rest)) = waiting.split_last() {
        let decoded = if is_leaf(next) {
            if let Some(cached) = decoded::cached_page(reader, next.0, Role::Directory)? {
                cached
            } else {
                let mut ids = vec![next.0];
                for page in rest.iter().rev() {
                    if ids.len() == LEAVES_AHEAD || !is_leaf(page) {
                        break;
                    }
                    ids.push(page.0);
                }
                let pages = decoded::pages(reader, &ids, Role::Directory)?;
                drop(ids);
                for page in pages {
                    if !visit_next(&mut waiting, &page, after, &mut each)? {
                        return Ok(());
                    }
                }
                continue;
            }
        } else {
            decoded::page(reader, next.0, Role::Directory)?
        };
        if !visit_next(&mut waiting, &decoded, after, &mut each)? {
            break;
        }
    }
    Ok(())
}

/// Visits the serial of every binding, for a caller that needs them all. The
/// order is that of the names.
pub fn visit_serials(
    reader: &dyn AuthenticatedObjects,
    root: DirectoryRoot,
    mut each: impl FnMut(u64) -> ContentResult<()>,
) -> ContentResult<()> {
    visit_ahead(reader, root, None, |_, serial| each(serial).map(|()| true))
}

/// The checks a read applies to one decoded page where it found it: the
/// fill rule off the root, at least two rows in a branch, and the level and
/// largest name its parent recorded.
fn checked<'d>(
    decoded: &'d Decoded,
    root: bool,
    expected_level: Option<u8>,
    maximum: Option<&PathName>,
) -> ContentResult<&'d Wire<PathName, u64>> {
    let wire = decoded.directory_wire()?;
    if (!root && !<CompactDirectory as Format>::filled(wire.size, wire.entries.len(), wire.level))
        || (wire.level > 0 && wire.entries.len() < 2)
    {
        return Err(ContentError::NonCanonicalPagePartition);
    }
    if expected_level.is_some_and(|level| wire.level != level) {
        return Err(ContentError::InvalidRecord("directory child summary"));
    }
    if maximum.is_some_and(|maximum| wire.entries.last().map(|entry| &entry.key) != Some(maximum)) {
        return Err(ContentError::InvalidRecord("directory child summary"));
    }
    Ok(wire)
}

/// Both point-read paths check the queried child's level and key fences.
fn checked_binding<'d>(
    decoded: &'d Decoded,
    expected: Option<&(u8, PathName)>,
    minimum: Option<&PathName>,
) -> ContentResult<&'d Wire<PathName, u64>> {
    let wire = checked(
        decoded,
        expected.is_none(),
        expected.map(|(level, _)| *level),
        expected.map(|(_, maximum)| maximum),
    )?;
    if minimum.is_some_and(|minimum| {
        wire.entries
            .first()
            .is_some_and(|entry| &entry.key <= minimum)
    }) {
        return Err(ContentError::NonCanonicalOrdering);
    }
    Ok(wire)
}

/// [`root_shape`] of each of `roots`, in order, read as one grouped demand
/// (#810 F3). At most [`crate::filesystem::MAXIMUM_READ_DEMANDS`] roots.
pub fn root_shapes(
    reader: &dyn AuthenticatedObjects,
    roots: &[DirectoryRoot],
) -> ContentResult<Vec<(u8, u64)>> {
    if roots.len() > crate::filesystem::objects::MAXIMUM_READ_DEMANDS {
        return Err(ContentError::ObjectLimitExceeded {
            limit: crate::filesystem::objects::MAXIMUM_READ_DEMANDS,
            actual: roots.len(),
        });
    }
    let ids: Vec<ObjectId> = roots.iter().map(|root| root.0).collect();
    decoded::pages(reader, &ids, Role::Directory)?
        .iter()
        .map(|decoded| {
            let wire = decoded.directory_wire()?;
            Ok((wire.level, wire.count))
        })
        .collect()
}

/// The recorded level and subtree row count of a directory's root page.
pub fn root_shape(
    reader: &dyn AuthenticatedObjects,
    root: DirectoryRoot,
) -> ContentResult<(u8, u64)> {
    let decoded = decoded::page(reader, root.0, Role::Directory)?;
    let wire = decoded.directory_wire()?;
    Ok((wire.level, wire.count))
}
