//! Decoded inode, directory and file mapping pages kept for reuse (#364
//! item 3, layerfs-project#412).
//!
//! A read decodes a whole canonical page to find one row. A provider may
//! keep the decoded rows of pages it already authenticated, so a later read
//! of the same immutable page skips the copy and the decode. Nothing else is
//! skipped: the page-intrinsic checks ran when the page was decoded, and
//! every check that depends on where a read found the page (root or not,
//! the level and largest key, or the bytes and extents, its parent
//! summarized, the left sibling's key) runs again on every use. The cache
//! holds a fixed budget of charged bytes and releases the least recently used
//! pages first; an evicted page costs the same read and decode again and
//! nothing else. No read needs it.
//!
//! The mapping pages of files stored in chunks have a fixed share of the
//! budget ([`MAPPING_SHARE`]) and release their own oldest within it, so the
//! reads of one huge file never push out the pages of the trees.
use crate::error::{ContentError, ContentResult};
use crate::file::mapping::{decode_node_with_context, ExtentNode};
use crate::filesystem::limits::MAXIMUM_PAGE_BYTES;
use crate::filesystem::name::path::PathName;
use crate::filesystem::tree::pages::format::{
    CompactDirectory, CompactInodes, Format, Wire, WireEntry,
};
use crate::object::inode_leaf::InodeValue;
use crate::object::{AuthenticatedObjects, IdentityMap, ObjectId, Recency};
use std::sync::{Arc, Mutex};

/// Charged bytes of decoded pages one daemon keeps: a fixed accounting of
/// the stored rows (see [`DecodedPages::charge`]), not a measured allocation.
pub const DECODED_PAGE_BYTES: usize = 16 * 1024 * 1024;
/// File mapping pages hold at most this part of the budget: 2 MiB of a
/// daemon's, about 400 pages, which map some 800 MB. A read that finds a page
/// here does not touch its canonical bytes, which leave the reader's cache
/// meanwhile, so random reads spread over more than that ask for pages again:
/// with half of this, 4 to 8 % more often than without kept pages (#412).
const MAPPING_SHARE: usize = 8;
/// What one kept page is charged beyond its rows: its map entry and its place
/// in the order of use.
const PAGE_CHARGE: usize = 128;

/// Cumulative observations of one cache.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DecodedWork {
    /// Page reads answered from a kept decode.
    pub hits: u64,
    /// Page reads that decoded canonical bytes.
    pub misses: u64,
    /// Pages released to stay within the budget.
    pub evictions: u64,
    /// Charged bytes kept now.
    pub charged: usize,
    /// Those of file mapping pages among them.
    pub mapping_bytes: usize,
    /// Pages kept now.
    pub pages: usize,
}

/// One decoded page.
pub(crate) enum Decoded {
    Inodes(Wire<u64, InodeValue>),
    Directory(Wire<PathName, u64>),
}
/// The grammar a read decodes a page with.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Role {
    Inodes,
    Directory,
}
impl Role {
    fn decode(self, canonical: &[u8]) -> ContentResult<Decoded> {
        Ok(match self {
            Self::Inodes => Decoded::Inodes(CompactInodes::decode(canonical)?),
            Self::Directory => Decoded::Directory(CompactDirectory::decode(canonical)?),
        })
    }
    fn of(page: &Decoded) -> Self {
        match page {
            Decoded::Inodes(_) => Self::Inodes,
            Decoded::Directory(_) => Self::Directory,
        }
    }
}

/// Pages of one kind in the order they were last used.
struct Kept<P> {
    /// Each page, its place in `order` and its charge.
    pages: IdentityMap<(Arc<P>, u32, usize)>,
    order: Recency<ObjectId>,
    charged: usize,
}
impl<P> Default for Kept<P> {
    fn default() -> Self {
        Self {
            pages: IdentityMap::default(),
            order: Recency::default(),
            charged: 0,
        }
    }
}
impl<P> Kept<P> {
    fn insert(&mut self, id: ObjectId, page: Arc<P>, charge: usize) {
        self.pages.insert(id, (page, self.order.add(id), charge));
        self.charged += charge;
    }
    /// Releases the page used longest ago; false when none is kept.
    fn release_oldest(&mut self) -> bool {
        let pages = &mut self.pages;
        let moved = |id, to| {
            if let Some((_, place, _)) = pages.get_mut(&id) {
                *place = to;
            }
        };
        let Some(oldest) = self.order.pop_oldest(moved) else {
            return false;
        };
        if let Some((_, _, released)) = self.pages.remove(&oldest) {
            self.charged -= released;
        }
        true
    }
}

#[derive(Default)]
struct State {
    /// Inode and directory pages.
    trees: Kept<Decoded>,
    /// Pages of file mappings.
    mappings: Kept<ExtentNode>,
    work: DecodedWork,
}
impl State {
    fn charged(&self) -> usize {
        self.trees.charged + self.mappings.charged
    }
    /// Releases pages until `charge` fits `budget`: those of trees, which
    /// have what the mappings' share leaves, then those of mappings.
    fn make_room(&mut self, charge: usize, budget: usize) {
        while self.charged() + charge > budget {
            if !self.trees.release_oldest() && !self.mappings.release_oldest() {
                break;
            }
            self.work.evictions += 1;
        }
    }
}

/// Decoded pages by object identity, within a fixed budget.
pub struct DecodedPages {
    budget: usize,
    state: Mutex<State>,
}
impl DecodedPages {
    /// An empty cache of at most `budget` charged bytes.
    pub fn new(budget: usize) -> Self {
        Self {
            budget,
            state: Mutex::new(State::default()),
        }
    }
    /// Cumulative counters and the current charge.
    pub fn work(&self) -> DecodedWork {
        self.state.lock().map_or_else(
            |_| DecodedWork::default(),
            |state| DecodedWork {
                charged: state.charged(),
                mapping_bytes: state.mappings.charged,
                pages: state.trees.pages.len() + state.mappings.pages.len(),
                ..state.work
            },
        )
    }
    fn state(&self) -> ContentResult<std::sync::MutexGuard<'_, State>> {
        self.state
            .lock()
            .map_err(|_| ContentError::ProviderFailure {
                what: "decoded page cache",
            })
    }
    /// The kept page of `id` when it was decoded with `role`'s grammar.
    fn get(&self, id: ObjectId, role: Role) -> ContentResult<Option<Arc<Decoded>>> {
        let mut state = self.state()?;
        let State { trees, work, .. } = &mut *state;
        let found = trees.pages.get(&id);
        let Some((page, place, _)) = found.filter(|(page, ..)| Role::of(page) == role) else {
            return Ok(None);
        };
        trees.order.touch(*place);
        work.hits += 1;
        Ok(Some(page.clone()))
    }
    fn get_many(&self, ids: &[ObjectId], role: Role) -> ContentResult<Vec<Option<Arc<Decoded>>>> {
        let mut state = self.state()?;
        let State { trees, work, .. } = &mut *state;
        let mut found = Vec::with_capacity(ids.len());
        for id in ids {
            let hit = trees
                .pages
                .get(id)
                .filter(|(page, ..)| Role::of(page) == role)
                .map(|(page, place, _)| {
                    trees.order.touch(*place);
                    work.hits += 1;
                    page.clone()
                });
            found.push(hit);
        }
        Ok(found)
    }
    fn put(&self, id: ObjectId, page: Arc<Decoded>) -> ContentResult<()> {
        let charge = Self::charge(&page);
        let mut state = self.state()?;
        if state.trees.pages.contains_key(&id) {
            return Ok(());
        }
        state.work.misses += 1;
        if charge > self.budget {
            return Ok(());
        }
        state.make_room(charge, self.budget);
        state.trees.insert(id, page, charge);
        Ok(())
    }
    fn put_many(&self, decoded: &[(ObjectId, Arc<Decoded>)]) -> ContentResult<()> {
        if decoded.is_empty() {
            return Ok(());
        }
        let charged: Vec<(ObjectId, &Arc<Decoded>, usize)> = decoded
            .iter()
            .map(|(id, page)| (*id, page, Self::charge(page)))
            .collect();
        let mut state = self.state()?;
        for (id, page, charge) in charged {
            if state.trees.pages.contains_key(&id) {
                continue;
            }
            state.work.misses += 1;
            if charge > self.budget {
                continue;
            }
            state.make_room(charge, self.budget);
            state.trees.insert(id, page.clone(), charge);
        }
        Ok(())
    }
    /// The kept mapping page of `id`, its entry count checked where its reader
    /// found it: as the root of a mapping or as an inner page. The reader
    /// compares it with the summary that named it.
    pub(crate) fn mapping(
        &self,
        (id, root): (ObjectId, bool),
    ) -> ContentResult<Option<Arc<ExtentNode>>> {
        let page = {
            let mut state = self.state()?;
            let State { mappings, work, .. } = &mut *state;
            let Some((page, place, _)) = mappings.pages.get(&id) else {
                return Ok(None);
            };
            mappings.order.touch(*place);
            work.hits += 1;
            page.clone()
        };
        page.check_count(root)?;
        Ok(Some(page))
    }
    fn get_mappings_many(
        &self,
        wanted: &[(ObjectId, bool)],
    ) -> ContentResult<Vec<Option<Arc<ExtentNode>>>> {
        let mut found = Vec::with_capacity(wanted.len());
        {
            let mut state = self.state()?;
            let State { mappings, work, .. } = &mut *state;
            for (id, _) in wanted {
                let hit = mappings.pages.get(id).map(|(page, place, _)| {
                    mappings.order.touch(*place);
                    work.hits += 1;
                    page.clone()
                });
                found.push(hit);
            }
        }
        for (slot, (_, root)) in found.iter().zip(wanted) {
            if let Some(page) = slot {
                page.check_count(*root)?;
            }
        }
        Ok(found)
    }
    fn put_mappings_many(&self, decoded: &[(ObjectId, Arc<ExtentNode>)]) -> ContentResult<()> {
        if decoded.is_empty() {
            return Ok(());
        }
        let charged: Vec<(ObjectId, &Arc<ExtentNode>, usize)> = decoded
            .iter()
            .map(|(id, page)| (*id, page, PAGE_CHARGE + page.entry_bytes()))
            .collect();
        let share = self.budget / MAPPING_SHARE;
        let mut state = self.state()?;
        for (id, page, charge) in charged {
            if state.mappings.pages.contains_key(&id) {
                continue;
            }
            state.work.misses += 1;
            if charge > share {
                continue;
            }
            while state.mappings.charged + charge > share && state.mappings.release_oldest() {
                state.work.evictions += 1;
            }
            state.make_room(charge, self.budget);
            state.mappings.insert(id, page.clone(), charge);
        }
        Ok(())
    }
    /// Those of the mapping pages `ids` that are not kept: a caller that
    /// fetches pages ahead of their use needs no others. The kept ones count as
    /// used now, so that those it fetches do not push them out before their use.
    pub fn lacks_mappings(&self, mut ids: Vec<ObjectId>) -> ContentResult<Vec<ObjectId>> {
        let Kept { pages, order, .. } = &mut self.state()?.mappings;
        ids.retain(|id| {
            let kept = pages.get(id).map(|(_, place, _)| order.touch(*place));
            kept.is_none()
        });
        Ok(ids)
    }
    fn put_mapping(&self, id: ObjectId, page: &Arc<ExtentNode>) -> ContentResult<()> {
        let charge = PAGE_CHARGE + page.entry_bytes();
        let share = self.budget / MAPPING_SHARE;
        let mut state = self.state()?;
        if state.mappings.pages.contains_key(&id) {
            return Ok(());
        }
        state.work.misses += 1;
        if charge > share {
            return Ok(());
        }
        while state.mappings.charged + charge > share && state.mappings.release_oldest() {
            state.work.evictions += 1;
        }
        state.make_room(charge, self.budget);
        state.mappings.insert(id, page.clone(), charge);
        Ok(())
    }
    /// The rows' inline width plus every name's bytes, and [`PAGE_CHARGE`].
    fn charge(page: &Decoded) -> usize {
        fn rows<K, V>(wire: &Wire<K, V>, heap: impl Fn(&K) -> usize) -> usize {
            wire.entries.len() * std::mem::size_of::<WireEntry<K, V>>()
                + wire
                    .entries
                    .iter()
                    .map(|entry| heap(&entry.key))
                    .sum::<usize>()
        }
        PAGE_CHARGE
            + match page {
                Decoded::Inodes(wire) => rows(wire, CompactInodes::heap_bytes),
                Decoded::Directory(wire) => rows(wire, CompactDirectory::heap_bytes),
            }
    }
}

/// The pages `wanted` names, in order: `found` ones, and the rest read as one
/// batch, decoded with `decode`, and stored via `store`.
fn collect<W, P>(
    reader: &dyn AuthenticatedObjects,
    wanted: &[W],
    id: impl Fn(&W) -> ObjectId,
    mut found: Vec<Option<Arc<P>>>,
    decode: impl Fn(&W, &[u8]) -> ContentResult<Arc<P>>,
    store: impl FnOnce(&[(ObjectId, Arc<P>)]) -> ContentResult<()>,
) -> ContentResult<Vec<Arc<P>>> {
    let missing = (wanted.iter().zip(&mut found)).filter(|(_, slot)| slot.is_none());
    let missing: Vec<_> = missing.collect();
    if !missing.is_empty() {
        let ids: Vec<ObjectId> = missing.iter().map(|(page, _)| id(page)).collect();
        let canonical = crate::object::checked_shared_batch(reader, &ids)?;
        let mut decoded = Vec::with_capacity(missing.len());
        for ((page, slot), bytes) in missing.into_iter().zip(canonical) {
            let parsed = decode(page, &bytes)?;
            decoded.push((id(page), Arc::clone(&parsed)));
            *slot = Some(parsed);
        }
        store(&decoded)?;
    }
    Ok(found.into_iter().flatten().collect())
}

fn decode_page_uncached(role: Role, canonical: &[u8]) -> ContentResult<Arc<Decoded>> {
    if canonical.len() > MAXIMUM_PAGE_BYTES {
        return Err(ContentError::ObjectLimitExceeded {
            limit: MAXIMUM_PAGE_BYTES,
            actual: canonical.len(),
        });
    }
    Ok(Arc::new(role.decode(canonical)?))
}

fn decode_page(
    cache: Option<&DecodedPages>,
    id: ObjectId,
    role: Role,
    canonical: &[u8],
) -> ContentResult<Arc<Decoded>> {
    let page = decode_page_uncached(role, canonical)?;
    if let Some(cache) = cache {
        cache.put(id, page.clone())?;
    }
    Ok(page)
}

/// The decoded pages of `ids`, in order: kept ones from the reader's cache,
/// the rest read as one batch, size-checked, decoded with `role`'s grammar
/// and kept. Without a cache every page is read and decoded, as before.
pub(crate) fn pages(
    reader: &dyn AuthenticatedObjects,
    ids: &[ObjectId],
    role: Role,
) -> ContentResult<Vec<Arc<Decoded>>> {
    let cache = reader.decoded_pages();
    let found = match cache {
        Some(cache) => cache.get_many(ids, role)?,
        None => vec![None; ids.len()],
    };
    let decode = |_: &ObjectId, bytes: &[u8]| decode_page_uncached(role, bytes);
    let store = |decoded: &[(ObjectId, Arc<Decoded>)]| {
        cache.map_or(Ok(()), |cache| cache.put_many(decoded))
    };
    collect(reader, ids, |id| *id, found, decode, store)
}

/// One page as [`pages`] answers it.
pub(crate) fn page(
    reader: &dyn AuthenticatedObjects,
    id: ObjectId,
    role: Role,
) -> ContentResult<Arc<Decoded>> {
    if let Some(page) = cached_page(reader, id, role)? {
        return Ok(page);
    }
    let body = reader.read_canonical_shared(id)?;
    decode_page(reader.decoded_pages(), id, role, &body)
}

type PageAhead = (Arc<Decoded>, Vec<(ObjectId, crate::object::DeferredError)>);

/// Decodes `demanded` and warms missing `ahead` pages in one per-object
/// demand; returns `demanded` plus any speculative per-page errors so callers
/// avoid retrying failed pages.
pub(crate) fn page_ahead(
    reader: &dyn AuthenticatedObjects,
    demanded: ObjectId,
    ahead: &[ObjectId],
    role: Role,
) -> ContentResult<PageAhead> {
    let cache = reader.decoded_pages();
    let mut missing = Vec::new();
    if let Some(cache) = cache {
        let mut state = cache.state()?;
        let State { trees, work, .. } = &mut *state;
        if let Some((page, place, _)) = trees
            .pages
            .get(&demanded)
            .filter(|(page, ..)| Role::of(page) == role)
        {
            trees.order.touch(*place);
            work.hits += 1;
            return Ok((page.clone(), Vec::new()));
        }
        if reader.batches_read_ahead() {
            for &id in ahead {
                if id == demanded || missing.contains(&id) {
                    continue;
                }
                if let Some((_, place, _)) = trees
                    .pages
                    .get(&id)
                    .filter(|(page, ..)| Role::of(page) == role)
                {
                    trees.order.touch(*place);
                    work.hits += 1;
                } else {
                    missing.push(id);
                }
            }
        }
    }
    let (first_bytes, rest) = reader.read_canonical_shared_ahead(demanded, &missing)?;
    if rest.len() != missing.len() {
        return Err(ContentError::BatchCardinality {
            requested: missing.len(),
            returned: rest.len(),
        });
    }
    let first = decode_page_uncached(role, &first_bytes)?;
    let mut to_store = if cache.is_some() {
        let mut vec = Vec::with_capacity(1 + missing.len());
        vec.push((demanded, Arc::clone(&first)));
        vec
    } else {
        Vec::new()
    };
    let mut failed = Vec::new();
    for (id, outcome) in missing.into_iter().zip(rest) {
        let Some(outcome) = outcome else {
            continue;
        };
        match outcome
            .and_then(|bytes| decode_page_uncached(role, &bytes).map_err(crate::object::deferred))
        {
            Ok(page) => {
                if cache.is_some() {
                    to_store.push((id, page));
                }
            }
            Err(error) => failed.push((id, error)),
        }
    }
    if let Some(cache) = cache {
        cache.put_many(&to_store)?;
    }
    Ok((first, failed))
}

/// The decoded page of `id` already held in `reader`'s decoded-page cache,
/// without reading from `reader`.
pub(crate) fn cached_page(
    reader: &dyn AuthenticatedObjects,
    id: ObjectId,
    role: Role,
) -> ContentResult<Option<Arc<Decoded>>> {
    reader
        .decoded_pages()
        .map_or(Ok(None), |cache| cache.get(id, role))
}

/// Mapping page `id` from its authenticated `canonical` bytes, decoded with
/// every check where its reader found it and kept in `cache`. The reader
/// compares it with the summary that named it.
pub(crate) fn mapping_page(
    cache: Option<&DecodedPages>,
    (id, root): (ObjectId, bool),
    canonical: &[u8],
) -> ContentResult<Arc<ExtentNode>> {
    let page = Arc::new(decode_node_with_context(canonical, root)?);
    if let Some(cache) = cache {
        cache.put_mapping(id, &page)?;
    }
    Ok(page)
}

/// The mapping pages `wanted` names, in order, each an identity and whether
/// it is the root of its mapping: kept ones from the reader's cache, the rest
/// read as one batch, decoded and kept. The caller compares each with the
/// summary that named it.
pub fn mapping_pages(
    reader: &dyn AuthenticatedObjects,
    wanted: &[(ObjectId, bool)],
) -> ContentResult<Vec<Arc<ExtentNode>>> {
    let cache = reader.decoded_pages();
    let found = match cache {
        Some(cache) => cache.get_mappings_many(wanted)?,
        None => vec![None; wanted.len()],
    };
    let decode = |page: &(ObjectId, bool), canonical: &[u8]| {
        Ok(Arc::new(decode_node_with_context(canonical, page.1)?))
    };
    let store = |decoded: &[(ObjectId, Arc<ExtentNode>)]| {
        cache.map_or(Ok(()), |cache| cache.put_mappings_many(decoded))
    };
    collect(reader, wanted, |page| page.0, found, decode, store)
}

impl Decoded {
    pub(crate) fn inode_wire(&self) -> ContentResult<&Wire<u64, InodeValue>> {
        match self {
            Self::Inodes(wire) => Ok(wire),
            Self::Directory(_) => Err(ContentError::InvalidRecord("decoded page role")),
        }
    }
    pub(crate) fn directory_wire(&self) -> ContentResult<&Wire<PathName, u64>> {
        match self {
            Self::Directory(wire) => Ok(wire),
            Self::Inodes(_) => Err(ContentError::InvalidRecord("decoded page role")),
        }
    }
}
