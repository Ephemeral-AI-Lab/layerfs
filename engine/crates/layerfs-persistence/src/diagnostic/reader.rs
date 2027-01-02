//! Existing Storage reconstruction over bounded reads from one snapshot.
use super::shared::{CachedPack, ChunkFact, GenMap, SharedContext, SharedLocator, SharedPacks};
use super::{view::View, Options};
use layerfs_content::inode_leaf::INODE_VALUE_BYTES;
use layerfs_content::{
    AuthenticatedObjects, ContentError, ContentResult, ObjectId, ObjectRole, VerifiedObject,
};
use layerfs_storage::encoding::delta::read::{stored_base, BodyCaches, ChainCounters, Resolver};
use layerfs_storage::encoding::pool::{program_page::is_program_role, PoolReader};
use layerfs_storage::encoding::{DecompressionWorkspace, GroupCache, PackAcquisition, PackCache};
use layerfs_storage::location::{
    InodeValueRow, LocatedObject, ObjectLocation, PackDomain, SignatureRow, Source,
};
use layerfs_storage::port::{PersistedPack, PersistenceError};
use layerfs_storage::{StorageCapacities, StorageError, StoragePolicy, StorageResult};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashSet};

pub(crate) const OBJECTS: usize = 1024;
pub(crate) const PACK_BYTES: usize = 8 * 1024 * 1024;
const HELD_LOCATORS: usize = 8 * OBJECTS;
const MAX_DELTA_PREFETCH_DEPTH: usize = 50;

pub(crate) type PackRequest = (i64, usize);
pub(crate) type PackResults = Vec<Result<PersistedPack, PersistenceError>>;
pub(crate) type LocationRows =
    Result<Vec<(ObjectId, Result<LocatedObject, PersistenceError>)>, PersistenceError>;
pub(super) type Packs = BTreeMap<i64, Result<CachedPack, PersistenceError>>;

pub(crate) trait ObjectReads {
    fn locate_rows(&self, ids: &[ObjectId]) -> LocationRows;
    fn location(&self, id: &ObjectId) -> Result<Option<ObjectLocation>, PersistenceError>;
    fn packs(&self, requests: &[PackRequest], options: Options<'_>) -> PackResults;
    fn inode_values(&self, ids: &[u32]) -> Result<Vec<InodeValueRow>, PersistenceError>;
    fn signatures(&self) -> Result<Vec<SignatureRow>, PersistenceError>;
}

pub(crate) fn packs_one_at_a_time(
    view: &dyn crate::backend::Mechanics,
    requests: &[PackRequest],
    options: Options<'_>,
) -> PackResults {
    requests
        .iter()
        .map(|&(id, _)| {
            options.check()?;
            let mut out = Vec::new();
            view.read_packs(&[id], &mut out)?;
            match out.pop() {
                Some(pack) if out.is_empty() && pack.info().pack_id == id => Ok(pack),
                None => Err(PersistenceError::Missing),
                _ => Err(PersistenceError::Malformed),
            }
        })
        .collect()
}

#[derive(Clone, Default)]
pub(in crate::diagnostic) struct LocatorMatch {
    pub(in crate::diagnostic) first: Option<LocatedObject>,
    pub(in crate::diagnostic) duplicate: bool,
}

impl LocatorMatch {
    fn record(&mut self, row: LocatedObject) {
        if self.first.is_some() {
            self.duplicate = true;
        } else {
            self.first = Some(row);
        }
    }
    fn is_metadata(&self) -> bool {
        self.first
            .as_ref()
            .is_some_and(|r| r.pack.domain == PackDomain::Metadata)
    }
}

pub(in crate::diagnostic) struct Locations(
    GenMap<ObjectId, Result<LocatorMatch, PersistenceError>>,
);

impl Default for Locations {
    fn default() -> Self {
        Self(GenMap::new(HELD_LOCATORS / 2))
    }
}

impl Locations {
    pub(in crate::diagnostic) fn get(
        &self,
        id: &ObjectId,
    ) -> Option<&Result<LocatorMatch, PersistenceError>> {
        self.0.get(id)
    }
    pub(in crate::diagnostic) fn insert(
        &mut self,
        id: ObjectId,
        value: Result<LocatorMatch, PersistenceError>,
    ) {
        self.0.insert(id, value);
    }
    pub fn fetch_shared(
        &mut self,
        read: &dyn ObjectReads,
        ids: &[ObjectId],
        options: Options<'_>,
        shared: Option<&SharedLocator<LocatorMatch>>,
    ) {
        for chunk in ids.chunks(OBJECTS) {
            if options.check().is_err() {
                break;
            }
            let mut missing = Vec::new();
            for &id in chunk {
                if self.0.contains_key(&id) {
                    continue;
                }
                if let Some(cached) = shared.and_then(|s| s.get(&id)) {
                    self.0.insert(id, Ok(cached));
                } else {
                    missing.push(id);
                }
            }
            missing.sort_unstable();
            missing.dedup();
            if missing.is_empty() {
                continue;
            }
            match read.locate_rows(&missing) {
                Ok(found) => {
                    for &id in &missing {
                        self.0.insert(id, Ok(LocatorMatch::default()));
                    }
                    for (id, row) in found {
                        if let Some(slot) = self.0.get_mut(&id) {
                            match (slot, row) {
                                (Ok(rows), Ok(row)) => rows.record(row),
                                (slot @ Ok(_), Err(err)) => *slot = Err(err),
                                (Err(_), _) => {}
                            }
                        }
                    }
                    if let Some(shared) = shared {
                        shared.insert_batch(
                            missing.into_iter().filter_map(|id| {
                                let m = self.0.get(&id)?.as_ref().ok()?;
                                m.first.is_some().then(|| (id, m.clone()))
                            }),
                            LocatorMatch::is_metadata,
                        );
                    }
                }
                Err(error) => {
                    for id in missing {
                        self.0.insert(id, Err(error.clone()));
                    }
                }
            }
        }
    }
    pub fn take(&mut self, ids: &[ObjectId]) -> Self {
        let mut out = Self::default();
        for id in ids {
            if let Some(row) = self.0.remove(id) {
                out.0.insert(*id, row);
            }
        }
        out
    }
    pub fn pack_id(&self, id: &ObjectId) -> Option<i64> {
        Some(self.0.get(id)?.as_ref().ok()?.first.as_ref()?.pack.pack_id)
    }
    pub fn packs(&self, ids: &[ObjectId]) -> BTreeMap<i64, usize> {
        ids.iter()
            .filter_map(|id| self.0.get(id)?.as_ref().ok()?.first.as_ref())
            .map(|r| (r.pack.pack_id, r.pack.length))
            .collect()
    }
}

pub(super) fn fetch_packs_shared(
    read: &dyn ObjectReads,
    requests: &[PackRequest],
    options: Options<'_>,
    shared: Option<&SharedPacks>,
) -> Packs {
    let (mut out, mut misses) = (Packs::new(), Vec::new());
    for &req in requests {
        if let Some(pack) = shared.and_then(|s| s.get(req.0)) {
            out.insert(req.0, Ok(pack));
        } else {
            misses.push(req);
        }
    }
    if !misses.is_empty() {
        for (&(id, _), result) in misses.iter().zip(read.packs(&misses, options)) {
            let entry = result.map(|pack| {
                let cached = CachedPack::from_persisted(pack);
                if let Some(shared) = shared {
                    shared.insert(cached.clone());
                }
                cached
            });
            out.insert(id, entry);
        }
    }
    out
}

struct Input<'a> {
    read: &'a dyn ObjectReads,
    options: Options<'a>,
    locations: RefCell<Locations>,
    packs: RefCell<Packs>,
    child_packs: RefCell<Packs>,
    shared: Option<SharedContext>,
    resident_only: std::cell::Cell<bool>,
}

struct ResidentGuard<'a>(&'a std::cell::Cell<bool>);
impl Drop for ResidentGuard<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

impl Input<'_> {
    fn enter_resident(&self) -> ResidentGuard<'_> {
        self.resident_only.set(true);
        ResidentGuard(&self.resident_only)
    }
    fn lookup(&self, id: ObjectId) -> StorageResult<LocatorMatch> {
        self.options
            .check()
            .map_err(|_| StorageError::Integrity("diagnostic deadline"))?;
        if self.resident_only.get() {
            return match self.locations.borrow().0.get(&id) {
                Some(Ok(m)) if !m.duplicate => Ok(m.clone()),
                _ => Err(StorageError::Busy),
            };
        }
        let mut locations = self.locations.borrow_mut();
        if !locations.0.contains_key(&id) {
            locations.fetch_shared(
                self.read,
                &[id],
                self.options,
                self.shared.as_ref().map(|s| &s.locations),
            );
        }
        Ok(locations
            .0
            .get(&id)
            .ok_or(StorageError::Integrity("diagnostic deadline"))?
            .clone()?)
    }
    fn resident_pack(&self, pack_id: i64) -> StorageResult<CachedPack> {
        self.options
            .check()
            .map_err(|_| StorageError::Integrity("diagnostic deadline"))?;
        let held = self
            .packs
            .borrow()
            .get(&pack_id)
            .cloned()
            .or_else(|| self.child_packs.borrow().get(&pack_id).cloned());
        match held {
            Some(Ok(pack)) => Ok(pack),
            Some(Err(_)) if self.resident_only.get() => Err(StorageError::Busy),
            Some(Err(err)) => Err(err.into()),
            None if self.resident_only.get() => Err(StorageError::Busy),
            None => {
                if let Some(shared) = self.shared.as_ref().and_then(|s| s.packs.get(pack_id)) {
                    return Ok(shared);
                }
                let pack = self
                    .read
                    .packs(&[(pack_id, 0)], self.options)
                    .pop()
                    .ok_or(StorageError::Integrity("missing diagnostic pack"))??;
                let cached = CachedPack::from_persisted(pack);
                if let Some(shared) = self.shared.as_ref() {
                    shared.packs.insert(cached.clone());
                }
                Ok(cached)
            }
        }
    }
}

impl Source for Input<'_> {
    fn ordered_dependencies(&self) -> bool {
        false
    }
    fn location(&self, id: ObjectId, ceiling: i64) -> StorageResult<Option<ObjectLocation>> {
        let matched = self.lookup(id)?;
        if matched.duplicate {
            return Err(StorageError::Integrity("duplicate object locator"));
        }
        Ok(matched
            .first
            .map(|r| r.location)
            .filter(|loc| loc.object_id == id && loc.pack_id <= ceiling))
    }
    fn pack_bytes(&self, pack_id: i64) -> StorageResult<Vec<u8>> {
        Ok(self.resident_pack(pack_id)?.body().to_vec())
    }
    fn acquire_groups(&self, pack_id: i64, _: &[usize], _: bool) -> StorageResult<PackAcquisition> {
        let pack = self.resident_pack(pack_id)?;
        Ok(PackAcquisition::Whole {
            info: Some(pack.info()),
            body: pack.body_arc(),
        })
    }
    fn inode_values(&self, ordinals: &[u32]) -> StorageResult<Vec<[u8; INODE_VALUE_BYTES]>> {
        if self.resident_only.get() {
            return Err(StorageError::Busy);
        }
        self.options
            .check()
            .map_err(|_| StorageError::Integrity("diagnostic deadline"))?;
        let Some(shared) = self.shared.as_ref() else {
            let rows = self.read.inode_values(ordinals)?;
            return ordinals
                .iter()
                .map(|o| {
                    rows.iter()
                        .find(|r| r.ordinal == *o)
                        .map(|r| r.value)
                        .ok_or(StorageError::Integrity("missing diagnostic ordinal"))
                })
                .collect();
        };
        let mut out = vec![[0u8; INODE_VALUE_BYTES]; ordinals.len()];
        let mut missing = Vec::new();
        for (i, &ord) in ordinals.iter().enumerate() {
            if let Some(val) = shared.values.get(&ord) {
                out[i] = val;
            } else {
                missing.push(ord);
            }
        }
        if !missing.is_empty() {
            missing.sort_unstable();
            missing.dedup();
            let mut rows = self.read.inode_values(&missing)?;
            if rows.windows(2).any(|p| p[0].ordinal > p[1].ordinal) {
                rows.sort_unstable_by_key(|r| r.ordinal);
            }
            shared
                .values
                .insert_all(rows.iter().map(|r| (r.ordinal, r.value)));
            for (i, &ord) in ordinals.iter().enumerate() {
                if missing.binary_search(&ord).is_ok() {
                    out[i] = rows
                        .binary_search_by_key(&ord, |r| r.ordinal)
                        .ok()
                        .map(|pos| rows[pos].value)
                        .ok_or(StorageError::Integrity("missing diagnostic ordinal"))?;
                }
            }
        }
        Ok(out)
    }
    fn signatures(&self) -> StorageResult<Vec<SignatureRow>> {
        Ok(self.read.signatures()?)
    }
    fn write_signatures(&self, _: &[SignatureRow]) -> StorageResult<usize> {
        Err(StorageError::Integrity("read-only diagnostic"))
    }
}

pub(crate) struct Reader<'a> {
    input: Input<'a>,
    ceiling: i64,
    capacities: StorageCapacities,
    state: RefCell<State>,
}

struct State {
    packs: PackCache,
    pool: PoolReader,
    groups: GroupCache,
    workspace: DecompressionWorkspace,
}

impl<'a> Reader<'a> {
    pub fn new(view: &'a dyn View, ceiling: i64, options: Options<'a>) -> StorageResult<Self> {
        Self::with_policy(view.content(), view.policy()?, ceiling, options)
    }
    pub fn with_policy(
        read: &'a dyn ObjectReads,
        policy: StoragePolicy,
        ceiling: i64,
        options: Options<'a>,
    ) -> StorageResult<Self> {
        Self::with_shared(read, policy, ceiling, options, None)
    }
    pub fn with_shared(
        read: &'a dyn ObjectReads,
        policy: StoragePolicy,
        ceiling: i64,
        options: Options<'a>,
        shared: Option<SharedContext>,
    ) -> StorageResult<Self> {
        Ok(Self {
            input: Input {
                read,
                options,
                locations: RefCell::default(),
                packs: RefCell::default(),
                child_packs: RefCell::default(),
                shared,
                resident_only: std::cell::Cell::new(false),
            },
            ceiling,
            capacities: StorageCapacities::from_policy(policy)?,
            state: RefCell::new(State {
                packs: PackCache::new(),
                pool: PoolReader::new(),
                groups: GroupCache::new(),
                workspace: DecompressionWorkspace::new()?,
            }),
        })
    }
    pub(in crate::diagnostic) fn ceiling(&self) -> i64 {
        self.ceiling
    }
    pub(in crate::diagnostic) fn reads(&self) -> &dyn ObjectReads {
        self.input.read
    }
    pub(in crate::diagnostic) fn set_locations(&self, locations: Locations) {
        self.input.locations.replace(locations);
    }
    pub(super) fn stage(&self, locations: Locations, packs: Packs) {
        self.input.locations.replace(locations);
        self.input.packs.replace(packs);
        self.input.child_packs.borrow_mut().clear();
    }
    pub(in crate::diagnostic) fn audit_pack_into_cache(
        &self,
        pack: &CachedPack,
        needed: &HashSet<usize>,
        options: Options<'_>,
    ) -> StorageResult<()> {
        let info = pack.info();
        let mut state = self.state.borrow_mut();
        let State {
            groups, workspace, ..
        } = &mut *state;
        layerfs_storage::pack::audit::validate_pack_records(
            info.domain,
            pack.body(),
            workspace,
            &mut |num, decoded| {
                if needed.contains(&num)
                    && decoded.len() <= layerfs_storage::policy::DECODED_GROUP_CACHE_BYTES
                {
                    let _ = groups.insert(info.pack_id, num, decoded);
                }
                Ok(())
            },
            &mut || options.check().is_ok(),
        )
        .map(drop)
    }
    pub(in crate::diagnostic) fn cached_location(&self, id: &ObjectId) -> Option<ObjectLocation> {
        let locations = self.input.locations.borrow();
        let m = locations.0.get(id)?.as_ref().ok()?;
        (!m.duplicate).then_some(m.first.as_ref()?.location)
    }
    pub(in crate::diagnostic) fn cached_pack_id(&self, id: &ObjectId) -> Option<i64> {
        self.input.locations.borrow().pack_id(id)
    }
    pub(in crate::diagnostic) fn child_pack_map(&self, ids: &[ObjectId]) -> BTreeMap<i64, usize> {
        self.input.locations.borrow().packs(ids)
    }
    /// Worker-local residency only so `sub_bytes` never undercounts packs peers can evict.
    pub(in crate::diagnostic) fn is_local_pack_resident(&self, pack_id: i64) -> bool {
        self.input.packs.borrow().contains_key(&pack_id)
            || self.input.child_packs.borrow().contains_key(&pack_id)
            || self.state.borrow().packs.contains_key(&pack_id)
    }
    pub(in crate::diagnostic) fn shared_locations(&self) -> Option<SharedLocator<LocatorMatch>> {
        self.input.shared.as_ref().map(|s| s.locations.clone())
    }
    pub(in crate::diagnostic) fn shared_packs(&self) -> Option<SharedPacks> {
        self.input.shared.as_ref().map(|s| s.packs.clone())
    }
    pub(in crate::diagnostic) fn chunk_fact(&self, id: &ObjectId) -> Option<ChunkFact> {
        self.input.shared.as_ref()?.chunks.get(id)
    }
    pub(in crate::diagnostic) fn record_chunk_fact(&self, id: ObjectId, fact: ChunkFact) {
        if let Some(shared) = &self.input.shared {
            shared.chunks.insert(id, fact);
        }
    }
    pub(in crate::diagnostic) fn shared_canonical(
        &self,
        id: &ObjectId,
    ) -> Option<std::sync::Arc<[u8]>> {
        self.input.shared.as_ref()?.canonical.get(id)
    }
    pub(in crate::diagnostic) fn record_canonical_meta(
        &self,
        id: ObjectId,
        role: ObjectRole,
        pack_id: i64,
        bytes: &[u8],
    ) {
        if role != ObjectRole::Chunk
            && pack_id <= self.ceiling
            && bytes.len() <= super::shared::MAX_SHARED_CANONICAL_OBJECT
            && self.has_one_location(id).is_ok_and(|ok| ok)
        {
            if let Some(shared) = &self.input.shared {
                shared.canonical.insert(id, std::sync::Arc::from(bytes));
            }
        }
    }
    pub fn locations(&self, ids: &[ObjectId]) {
        self.input.locations.borrow_mut().fetch_shared(
            self.input.read,
            ids,
            self.input.options,
            self.input.shared.as_ref().map(|s| &s.locations),
        );
    }
    pub fn child_packs(&self, ids: &[ObjectId]) {
        self.fetch_child_packs_keeping(ids, &[]);
    }
    pub(in crate::diagnostic) fn fetch_child_packs_keeping(
        &self,
        ids: &[ObjectId],
        keep_ids: &[ObjectId],
    ) {
        let input = &self.input;
        let (primary, state, mut held) = (
            input.packs.borrow(),
            self.state.borrow(),
            input.child_packs.borrow_mut(),
        );
        let (wanted, keep) = {
            let locations = input.locations.borrow();
            (
                locations.packs(ids),
                if keep_ids.is_empty() {
                    BTreeMap::new()
                } else {
                    locations.packs(keep_ids)
                },
            )
        };
        let mut resident: usize = held
            .values()
            .filter_map(|r| r.as_ref().ok())
            .map(|p| p.info().length)
            .sum();
        let evict_for = |held: &mut Packs, resident: &mut usize, need: usize| {
            if resident.saturating_add(need) <= PACK_BYTES {
                return;
            }
            let drop_ids: Vec<i64> = held
                .keys()
                .copied()
                .filter(|id| !keep.contains_key(id))
                .collect();
            for id in drop_ids {
                if let Some(Ok(p)) = held.remove(&id) {
                    *resident = resident.saturating_sub(p.info().length);
                }
                if resident.saturating_add(need) <= PACK_BYTES {
                    break;
                }
            }
        };
        let mut missing = Vec::new();
        for (id, len) in wanted {
            if primary.contains_key(&id) || state.packs.contains_key(&id) || held.contains_key(&id)
            {
                continue;
            }
            if let Some(shared_pack) = input.shared.as_ref().and_then(|s| s.packs.get(id)) {
                let pack_len = shared_pack.info().length;
                if pack_len <= PACK_BYTES {
                    evict_for(&mut held, &mut resident, pack_len);
                    if resident.saturating_add(pack_len) <= PACK_BYTES {
                        resident = resident.saturating_add(pack_len);
                        held.insert(id, Ok(shared_pack));
                    }
                }
            } else {
                missing.push((id, len));
            }
        }
        let mut cursor = 0usize;
        while cursor < missing.len() && input.options.check().is_ok() {
            let (mut bytes, mut end) = (0usize, cursor);
            while end < missing.len()
                && (end == cursor || bytes.saturating_add(missing[end].1) <= PACK_BYTES)
            {
                bytes = bytes.saturating_add(missing[end].1);
                end += 1;
            }
            evict_for(&mut held, &mut resident, bytes);
            if resident.saturating_add(bytes) > PACK_BYTES {
                if !keep.is_empty() {
                    break;
                }
                held.clear();
                resident = 0;
            }
            let fetched = fetch_packs_shared(
                input.read,
                &missing[cursor..end],
                input.options,
                input.shared.as_ref().map(|s| &s.packs),
            );
            resident = resident.saturating_add(
                fetched
                    .values()
                    .flatten()
                    .map(|p| p.info().length)
                    .sum::<usize>(),
            );
            held.extend(fetched);
            cursor = end;
        }
    }
    pub(in crate::diagnostic) fn peek_delta_base(&self, id: ObjectId) -> Option<ObjectId> {
        let loc = self
            .cached_location(&id)
            .filter(|l| l.object_id == id && l.pack_id <= self.ceiling)?;
        let _guard = self.input.enter_resident();
        let State {
            packs,
            pool,
            groups,
            workspace,
        } = &mut *self.state.borrow_mut();
        if loc.role == ObjectRole::InodeLeaf || is_program_role(loc.role) {
            pool.stored_base(&self.input, workspace, &loc)
                .ok()
                .flatten()
        } else {
            stored_base(&self.input, packs, groups, workspace, &mut 0, &loc)
                .ok()
                .flatten()
        }
    }
    pub(in crate::diagnostic) fn prefetch_file_state_roots(&self, ids: &[ObjectId]) {
        let state_ids: Vec<_> = ids
            .iter()
            .copied()
            .filter(|id| {
                self.cached_location(id).is_some_and(|l| {
                    l.object_id == *id
                        && l.pack_id <= self.ceiling
                        && l.role == ObjectRole::FileState
                })
            })
            .collect();
        let mut roots = Vec::new();
        {
            let _guard = self.input.enter_resident();
            for id in state_ids {
                if self.input.options.check().is_err() {
                    return;
                }
                if let Ok(bytes) = self.read(id) {
                    if let Ok(state) = layerfs_content::file::mapping::decode_file_state(&bytes) {
                        roots.push(state.mapping_root);
                    }
                }
            }
        }
        if !roots.is_empty() {
            roots.sort_unstable();
            roots.dedup();
            self.locations(&roots);
            self.fetch_child_packs_keeping(&roots, ids);
            self.prefetch_delta_bases(&roots);
        }
    }
    pub(in crate::diagnostic) fn prefetch_delta_bases(&self, seeds: &[ObjectId]) {
        let (mut seen, mut frontier) = (
            seeds.iter().copied().collect::<HashSet<_>>(),
            seeds.to_vec(),
        );
        for _ in 0..MAX_DELTA_PREFETCH_DEPTH {
            if self.input.options.check().is_err() || frontier.is_empty() {
                break;
            }
            let mut bases: Vec<_> = frontier
                .iter()
                .filter_map(|&id| self.peek_delta_base(id))
                .filter(|&b| seen.insert(b))
                .collect();
            if bases.is_empty() || seen.len() > HELD_LOCATORS {
                break;
            }
            bases.sort_unstable();
            bases.dedup();
            self.locations(&bases);
            self.fetch_child_packs_keeping(&bases, seeds);
            frontier = bases;
        }
    }
    pub fn location(&self, id: ObjectId) -> StorageResult<Option<ObjectLocation>> {
        if let Some(first) = self.input.lookup(id)?.first {
            return Ok(Some(first.location));
        }
        Ok(self.input.read.location(&id)?)
    }
    pub fn has_one_location(&self, id: ObjectId) -> StorageResult<bool> {
        let m = self.input.lookup(id)?;
        Ok(!m.duplicate && m.first.is_some_and(|r| r.location.object_id == id))
    }
    pub fn delta_base(&self, location: &ObjectLocation) -> StorageResult<Option<ObjectId>> {
        let State {
            packs,
            groups,
            workspace,
            ..
        } = &mut *self.state.borrow_mut();
        stored_base(&self.input, packs, groups, workspace, &mut 0, location)
    }
    pub fn resolve_verified(&self, location: ObjectLocation) -> StorageResult<VerifiedObject> {
        let State {
            packs,
            pool,
            groups,
            workspace,
        } = &mut *self.state.borrow_mut();
        let mut counters = ChainCounters::default();
        Resolver::new(
            &self.input,
            self.ceiling,
            &self.capacities,
            BodyCaches { packs, pool },
            groups,
            workspace,
            &mut counters,
        )
        .resolve_at(location)
    }
    pub fn read(&self, id: ObjectId) -> StorageResult<Vec<u8>> {
        self.input
            .options
            .check()
            .map_err(|_| StorageError::Integrity("diagnostic deadline"))?;
        if let Some(bytes) = self.shared_canonical(&id) {
            return Ok(bytes.to_vec());
        }
        let bytes = {
            let State {
                packs,
                pool,
                groups,
                workspace,
            } = &mut *self.state.borrow_mut();
            let mut counters = ChainCounters::default();
            Resolver::new(
                &self.input,
                self.ceiling,
                &self.capacities,
                BodyCaches { packs, pool },
                groups,
                workspace,
                &mut counters,
            )
            .resolve(id)
            .map(|(b, _)| b)?
        };
        if let Some(loc) = self.cached_location(&id) {
            self.record_canonical_meta(id, loc.role, loc.pack_id, &bytes);
        }
        Ok(bytes)
    }
}

impl AuthenticatedObjects for Reader<'_> {
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        if ids.len() > 1 {
            let misses: Vec<_> = ids
                .iter()
                .copied()
                .filter(|id| self.shared_canonical(id).is_none())
                .collect();
            if misses.len() > 1 {
                self.locations(&misses);
                self.child_packs(&misses);
            }
        }
        ids.iter()
            .map(|id| {
                self.read(*id).map_err(|_| ContentError::ProviderFailure {
                    what: "diagnostic authenticated read",
                })
            })
            .collect()
    }
}
