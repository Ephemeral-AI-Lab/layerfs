//! Existing Storage reconstruction over bounded reads from one snapshot.
use super::{
    shared::{SharedContext, SharedLocator, SharedPacks},
    view::View,
    Options,
};
use layerfs_content::{AuthenticatedObjects, ContentError, ContentResult, ObjectId};
use layerfs_storage::{
    encoding::{
        delta::read::{stored_base, BodyCaches, ChainCounters, Resolver},
        pool::PoolReader,
        DecompressionWorkspace, GroupCache, PackCache,
    },
    location::{InodeValueRow, LocatedObject, ObjectLocation, SignatureRow, Source},
    port::{PersistedPack, PersistenceError},
    StorageCapacities, StorageError, StoragePolicy, StorageResult,
};
use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap, HashSet},
    sync::Arc,
};

pub(crate) const OBJECTS: usize = 1024;
pub(crate) const PACK_BYTES: usize = 8 * 1024 * 1024;
const HELD_LOCATORS: usize = 8 * OBJECTS;
const LOCATOR_GENERATION: usize = HELD_LOCATORS / 2;
const MAX_DELTA_PREFETCH_DEPTH: usize = 50;

pub(crate) type PackRequest = (i64, usize);
pub(crate) type PackResults = Vec<Result<PersistedPack, PersistenceError>>;
type Located = Result<LocatedObject, PersistenceError>;
pub(crate) type LocationRows = Result<Vec<(ObjectId, Located)>, PersistenceError>;

pub(crate) trait ObjectReads {
    fn locate_rows(&self, ids: &[ObjectId]) -> LocationRows;
    fn location(&self, id: &ObjectId) -> Result<Option<ObjectLocation>, PersistenceError>;
    fn packs(&self, requests: &[PackRequest], options: Options<'_>) -> PackResults;
    fn inode_values(&self, ids: &[u32]) -> Result<Vec<InodeValueRow>, PersistenceError>;
    fn inode_values_bulk(&self, ids: &[u32]) -> Result<Vec<InodeValueRow>, PersistenceError> {
        self.inode_values(ids)
    }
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

#[derive(Default)]
pub(in crate::diagnostic) struct Locations {
    young: HashMap<ObjectId, Result<LocatorMatch, PersistenceError>>,
    old: HashMap<ObjectId, Result<LocatorMatch, PersistenceError>>,
}

#[derive(Clone, Default)]
pub(in crate::diagnostic) struct LocatorMatch {
    first: Option<LocatedObject>,
    duplicate: bool,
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
            .is_some_and(|row| row.pack.domain == layerfs_storage::location::PackDomain::Metadata)
    }
}

impl Locations {
    fn contains(&self, id: &ObjectId) -> bool {
        self.young.contains_key(id) || self.old.contains_key(id)
    }

    fn get(&self, id: &ObjectId) -> Option<&Result<LocatorMatch, PersistenceError>> {
        self.young.get(id).or_else(|| self.old.get(id))
    }

    fn get_mut(&mut self, id: &ObjectId) -> Option<&mut Result<LocatorMatch, PersistenceError>> {
        if self.young.contains_key(id) {
            self.young.get_mut(id)
        } else {
            self.old.get_mut(id)
        }
    }

    fn insert(&mut self, id: ObjectId, value: Result<LocatorMatch, PersistenceError>) {
        if let Some(slot) = self.old.get_mut(&id) {
            *slot = value;
            return;
        }
        if !self.young.contains_key(&id) && self.young.len() >= LOCATOR_GENERATION {
            self.old = std::mem::take(&mut self.young);
        }
        self.young.insert(id, value);
    }

    fn remove(&mut self, id: &ObjectId) -> Option<Result<LocatorMatch, PersistenceError>> {
        self.young.remove(id).or_else(|| self.old.remove(id))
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
                if self.contains(&id) {
                    continue;
                }
                if let Some(cached) = shared.and_then(|s| s.get(&id)) {
                    self.insert(id, Ok(cached));
                    continue;
                }
                missing.push(id);
            }
            missing.sort_unstable();
            missing.dedup();
            if missing.is_empty() {
                continue;
            }
            match read.locate_rows(&missing) {
                Ok(found) => {
                    for &id in &missing {
                        self.insert(id, Ok(LocatorMatch::default()));
                    }
                    for (id, row) in found {
                        if let Some(location) = self.get_mut(&id) {
                            match (location, row) {
                                (Ok(rows), Ok(row)) => rows.record(row),
                                (slot @ Ok(_), Err(error)) => *slot = Err(error),
                                (Err(_), _) => {}
                            }
                        }
                    }
                    if let Some(shared) = shared {
                        shared.insert_batch(
                            missing.into_iter().filter_map(|id| {
                                let matched = self.get(&id)?.as_ref().ok()?;
                                matched.first.is_some().then(|| (id, matched.clone()))
                            }),
                            LocatorMatch::is_metadata,
                        );
                    }
                }
                Err(error) => {
                    for id in missing {
                        self.insert(id, Err(error.clone()));
                    }
                }
            }
        }
    }

    // Two-generation merge keeps hot snapshot locators across windows without
    // cliff-clearing and preserves duplicate-locator evidence. Transient errors
    // and missing rows are not promoted across windows.
    fn retain(&mut self, audited: Self) {
        self.young
            .retain(|_, res| res.as_ref().is_ok_and(|rows| rows.first.is_some()));
        self.old
            .retain(|_, res| res.as_ref().is_ok_and(|rows| rows.first.is_some()));
        for (id, result) in audited.young.into_iter().chain(audited.old) {
            if result.as_ref().is_ok_and(|rows| rows.first.is_some()) {
                self.insert(id, result);
            }
        }
    }

    fn snapshot_ids(&self, ids: &[ObjectId]) -> Self {
        let mut out = Self::default();
        for id in ids {
            if let Some(result) = self.get(id) {
                if result.as_ref().is_ok_and(|rows| rows.first.is_some()) {
                    out.insert(*id, result.clone());
                }
            }
        }
        out
    }

    pub fn take(&mut self, ids: &[ObjectId]) -> Self {
        let mut out = Self::default();
        for id in ids {
            if let Some(row) = self.remove(id) {
                out.insert(*id, row);
            }
        }
        out
    }

    pub fn pack_id(&self, id: &ObjectId) -> Option<i64> {
        Some(self.get(id)?.as_ref().ok()?.first.as_ref()?.pack.pack_id)
    }

    pub fn packs(&self, ids: &[ObjectId]) -> BTreeMap<i64, usize> {
        ids.iter()
            .filter_map(|id| self.get(id)?.as_ref().ok()?.first.as_ref())
            .map(|row| (row.pack.pack_id, row.pack.length))
            .collect()
    }
}

pub(super) type Packs = BTreeMap<i64, Result<Arc<PersistedPack>, PersistenceError>>;

pub(super) fn fetch_packs_shared(
    read: &dyn ObjectReads,
    requests: &[PackRequest],
    options: Options<'_>,
    shared: Option<&SharedPacks>,
) -> Packs {
    let mut out = Packs::new();
    let mut misses = Vec::new();
    for &req in requests {
        if let Some(pack) = shared.and_then(|s| s.get(req.0)) {
            out.insert(req.0, Ok(pack));
        } else {
            misses.push(req);
        }
    }
    if !misses.is_empty() {
        for (&(id, _), result) in misses.iter().zip(read.packs(&misses, options)) {
            let entry = match result {
                Ok(pack) => {
                    let pack = Arc::new(pack);
                    if let Some(shared) = shared {
                        shared.insert(Arc::clone(&pack));
                    }
                    Ok(pack)
                }
                Err(error) => Err(error),
            };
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
}

impl Input<'_> {
    fn lookup(&self, id: ObjectId) -> StorageResult<LocatorMatch> {
        self.options
            .check()
            .map_err(|_| StorageError::Integrity("diagnostic deadline"))?;
        let mut locations = self.locations.borrow_mut();
        if !locations.contains(&id) {
            locations.fetch_shared(
                self.read,
                &[id],
                self.options,
                self.shared.as_ref().map(|s| &s.locations),
            );
        }
        Ok(locations
            .get(&id)
            .ok_or(StorageError::Integrity("diagnostic deadline"))?
            .clone()?)
    }
}

// Reads only already-resident pack bytes so delta-base discovery never falls
// back to single-pack database queries.
struct ResidentPacks<'a> {
    primary: &'a Packs,
    children: &'a Packs,
}

impl Source for ResidentPacks<'_> {
    fn ordered_dependencies(&self) -> bool {
        false
    }
    fn location(&self, _: ObjectId, _: i64) -> StorageResult<Option<ObjectLocation>> {
        Err(StorageError::Busy)
    }
    fn pack_bytes(&self, pack_id: i64) -> StorageResult<Vec<u8>> {
        match self
            .primary
            .get(&pack_id)
            .or_else(|| self.children.get(&pack_id))
        {
            Some(Ok(pack)) => Ok(pack.body().to_vec()),
            _ => Err(StorageError::Busy),
        }
    }
    fn inode_values(
        &self,
        _: &[u32],
    ) -> StorageResult<Vec<[u8; layerfs_content::inode_leaf::INODE_VALUE_BYTES]>> {
        Err(StorageError::Busy)
    }
    fn signatures(&self) -> StorageResult<Vec<SignatureRow>> {
        Err(StorageError::Busy)
    }
    fn write_signatures(&self, _: &[SignatureRow]) -> StorageResult<usize> {
        Err(StorageError::Busy)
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
            .map(|row| row.location)
            .filter(|location| location.object_id == id && location.pack_id <= ceiling))
    }
    fn pack_bytes(&self, pack_id: i64) -> StorageResult<Vec<u8>> {
        self.options
            .check()
            .map_err(|_| StorageError::Integrity("diagnostic deadline"))?;
        let primary = self.packs.borrow();
        let children = self.child_packs.borrow();
        let held = primary.get(&pack_id).or_else(|| children.get(&pack_id));
        let pack = match held {
            Some(Ok(pack)) => return Ok(pack.body().to_vec()),
            Some(Err(error)) => Err(error.clone()),
            None => {
                if let Some(shared) = self.shared.as_ref().and_then(|s| s.packs.get(pack_id)) {
                    return Ok(shared.body().to_vec());
                }
                self.read
                    .packs(&[(pack_id, 0)], self.options)
                    .pop()
                    .ok_or(StorageError::Integrity("missing diagnostic pack"))?
            }
        };
        let pack = pack?;
        if let Some(shared) = self.shared.as_ref() {
            let shared_pack = Arc::new(pack);
            shared.packs.insert(Arc::clone(&shared_pack));
            return Ok(shared_pack.body().to_vec());
        }
        Ok(pack.into_parts().1)
    }
    fn inode_values(
        &self,
        ordinals: &[u32],
    ) -> StorageResult<Vec<[u8; layerfs_content::inode_leaf::INODE_VALUE_BYTES]>> {
        self.options
            .check()
            .map_err(|_| StorageError::Integrity("diagnostic deadline"))?;
        let Some(shared) = self.shared.as_ref() else {
            let rows = self.read.inode_values(ordinals)?;
            return ordinals
                .iter()
                .map(|ordinal| {
                    rows.iter()
                        .find(|r| r.ordinal == *ordinal)
                        .map(|r| r.value)
                        .ok_or(StorageError::Integrity("missing diagnostic ordinal"))
                })
                .collect();
        };
        let mut out = vec![[0u8; layerfs_content::inode_leaf::INODE_VALUE_BYTES]; ordinals.len()];
        let mut missing = Vec::new();
        for (idx, &ordinal) in ordinals.iter().enumerate() {
            if let Some(value) = shared.values.get(ordinal) {
                out[idx] = value;
            } else {
                missing.push(ordinal);
            }
        }
        if !missing.is_empty() {
            missing.sort_unstable();
            missing.dedup();
            let mut rows = if shared.bulk_values {
                self.read.inode_values_bulk(&missing)?
            } else {
                self.read.inode_values(&missing)?
            };
            if rows
                .windows(2)
                .any(|pair| pair[0].ordinal > pair[1].ordinal)
            {
                rows.sort_unstable_by_key(|r| r.ordinal);
            }
            shared
                .values
                .insert_rows(rows.iter().map(|r| (r.ordinal, r.value)));
            for (idx, &ordinal) in ordinals.iter().enumerate() {
                if missing.binary_search(&ordinal).is_ok() {
                    out[idx] = rows
                        .binary_search_by_key(&ordinal, |r| r.ordinal)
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

    pub(super) fn stage(&self, locations: Locations, packs: Packs) {
        // Keep previously cached snapshot locators across windows instead of
        // discarding them; drop only per-window packs.
        self.input.locations.borrow_mut().retain(locations);
        self.input.packs.replace(packs);
        self.input.child_packs.borrow_mut().clear();
    }

    pub(in crate::diagnostic) fn snapshot_locations(&self, ids: &[ObjectId]) -> Locations {
        self.input.locations.borrow().snapshot_ids(ids)
    }

    pub(in crate::diagnostic) fn cached_pack_id(&self, id: &ObjectId) -> Option<i64> {
        self.input.locations.borrow().pack_id(id)
    }

    pub(in crate::diagnostic) fn child_pack_map(&self, ids: &[ObjectId]) -> BTreeMap<i64, usize> {
        self.input.locations.borrow().packs(ids)
    }

    pub(in crate::diagnostic) fn is_pack_resident(&self, pack_id: i64) -> bool {
        self.input.packs.borrow().contains_key(&pack_id)
            || self.input.child_packs.borrow().contains_key(&pack_id)
            || self.state.borrow().packs.contains_key(&pack_id)
            || self
                .input
                .shared
                .as_ref()
                .and_then(|s| s.packs.get(pack_id))
                .is_some()
    }

    pub(in crate::diagnostic) fn shared_locations(&self) -> Option<SharedLocator<LocatorMatch>> {
        self.input.shared.as_ref().map(|s| s.locations.clone())
    }

    pub(in crate::diagnostic) fn retain_locations(&self, locations: Locations) {
        self.input.locations.borrow_mut().retain(locations);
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
        let primary = input.packs.borrow();
        let state = self.state.borrow();
        let mut held = input.child_packs.borrow_mut();
        let locations = input.locations.borrow();
        let wanted = locations.packs(ids);
        let keep = if keep_ids.is_empty() {
            BTreeMap::new()
        } else {
            locations.packs(keep_ids)
        };
        drop(locations);
        let mut resident = held
            .values()
            .filter_map(|result| result.as_ref().ok())
            .map(|pack| pack.info().length)
            .sum::<usize>();
        let evict_for = |held: &mut Packs, resident: &mut usize, need: usize| {
            if resident.saturating_add(need) <= PACK_BYTES {
                return;
            }
            // Evict packs outside keep_ids first so delta-base / grandchild prefetch
            // never discards the active child wave's packs before validation reads them.
            let drop_ids: Vec<i64> = held
                .keys()
                .copied()
                .filter(|id| !keep.contains_key(id))
                .collect();
            for id in drop_ids {
                if let Some(Ok(pack)) = held.remove(&id) {
                    *resident = resident.saturating_sub(pack.info().length);
                }
                if resident.saturating_add(need) <= PACK_BYTES {
                    break;
                }
            }
        };
        // Pin SharedPacks hits directly into `held` within PACK_BYTES so concurrent
        // workers evicting SharedPacks cannot force single-pack fallbacks mid-wave.
        let mut missing = Vec::new();
        for (id, len) in wanted {
            if primary.contains_key(&id) || state.packs.contains_key(&id) || held.contains_key(&id)
            {
                continue;
            }
            if let Some(shared_pack) = input.shared.as_ref().and_then(|s| s.packs.get(id)) {
                let pack_len = shared_pack.info().length;
                evict_for(&mut held, &mut resident, pack_len);
                if resident.saturating_add(pack_len) <= PACK_BYTES {
                    resident = resident.saturating_add(pack_len);
                    held.insert(id, Ok(shared_pack));
                }
            } else {
                missing.push((id, len));
            }
        }
        if missing.is_empty() {
            return;
        }
        // Fetch all missing packs in PACK_BYTES-bounded batches rather than
        // dropping tail requests to single-pack reads in `Input::pack_bytes`.
        let mut cursor = 0usize;
        while cursor < missing.len() && input.options.check().is_ok() {
            let mut bytes = 0usize;
            let mut end = cursor;
            while end < missing.len() {
                let len = missing[end].1;
                if end > cursor && bytes.saturating_add(len) > PACK_BYTES {
                    break;
                }
                bytes = bytes.saturating_add(len);
                end += 1;
            }
            evict_for(&mut held, &mut resident, bytes);
            if resident.saturating_add(bytes) > PACK_BYTES {
                if !keep.is_empty() {
                    // Never clear active keep_ids for optional prefetch.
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
            for pack in fetched.values().flatten() {
                resident = resident.saturating_add(pack.info().length);
            }
            held.extend(fetched);
            cursor = end;
        }
    }

    pub(in crate::diagnostic) fn peek_delta_base(&self, id: ObjectId) -> Option<ObjectId> {
        let location = {
            let locations = self.input.locations.borrow();
            let matched = locations.get(&id)?.as_ref().ok()?;
            if matched.duplicate {
                return None;
            }
            let loc = matched.first.as_ref()?.location;
            if loc.object_id != id || loc.pack_id > self.ceiling {
                return None;
            }
            loc
        };
        let primary = self.input.packs.borrow();
        let children = self.input.child_packs.borrow();
        let resident = ResidentPacks {
            primary: &primary,
            children: &children,
        };
        let State {
            packs,
            pool,
            groups,
            workspace,
        } = &mut *self.state.borrow_mut();
        if location.role == layerfs_content::ObjectRole::InodeLeaf
            || layerfs_storage::encoding::pool::program_page::is_program_role(location.role)
        {
            pool.stored_base(&resident, workspace, &location)
                .ok()
                .flatten()
        } else {
            stored_base(&resident, packs, groups, workspace, &mut 0, &location)
                .ok()
                .flatten()
        }
    }

    // Level-by-level batching of delta-base locators and base packs across a
    // bounded object window; terminates on cycles, misses, or max delta depth.
    /// Decodes resident `FileState` objects to batch-prefetch their `mapping_root`
    /// (`ExtentLeaf`/`ExtentBranch`) locators and packs before `validate_stored_children`
    /// reads them one by one inside `verify::inode::content`.
    pub(in crate::diagnostic) fn prefetch_file_state_roots(&self, ids: &[ObjectId]) {
        struct ResidentSource<'r> {
            locations: &'r Locations,
            primary: &'r Packs,
            children: &'r Packs,
        }
        impl Source for ResidentSource<'_> {
            fn ordered_dependencies(&self) -> bool {
                false
            }
            fn location(
                &self,
                id: ObjectId,
                ceiling: i64,
            ) -> StorageResult<Option<ObjectLocation>> {
                let Some(Ok(matched)) = self.locations.get(&id) else {
                    return Err(StorageError::Busy);
                };
                if matched.duplicate {
                    return Err(StorageError::Busy);
                }
                Ok(matched
                    .first
                    .as_ref()
                    .map(|row| row.location)
                    .filter(|loc| loc.object_id == id && loc.pack_id <= ceiling))
            }
            fn pack_bytes(&self, pack_id: i64) -> StorageResult<Vec<u8>> {
                match self
                    .primary
                    .get(&pack_id)
                    .or_else(|| self.children.get(&pack_id))
                {
                    Some(Ok(pack)) => Ok(pack.body().to_vec()),
                    _ => Err(StorageError::Busy),
                }
            }
            fn inode_values(
                &self,
                _: &[u32],
            ) -> StorageResult<Vec<[u8; layerfs_content::inode_leaf::INODE_VALUE_BYTES]>>
            {
                Err(StorageError::Busy)
            }
            fn signatures(&self) -> StorageResult<Vec<SignatureRow>> {
                Err(StorageError::Busy)
            }
            fn write_signatures(&self, _: &[SignatureRow]) -> StorageResult<usize> {
                Err(StorageError::Busy)
            }
        }
        let mut roots = Vec::new();
        {
            let locations = self.input.locations.borrow();
            let primary = self.input.packs.borrow();
            let children = self.input.child_packs.borrow();
            let source = ResidentSource {
                locations: &locations,
                primary: &primary,
                children: &children,
            };
            let State {
                packs,
                pool,
                groups,
                workspace,
            } = &mut *self.state.borrow_mut();
            let mut counters = ChainCounters::default();
            let mut resolver = Resolver::new(
                &source,
                self.ceiling,
                &self.capacities,
                BodyCaches { packs, pool },
                groups,
                workspace,
                &mut counters,
            );
            for &id in ids {
                if self.input.options.check().is_err() {
                    return;
                }
                let is_file_state = locations
                    .get(&id)
                    .and_then(|res| res.as_ref().ok())
                    .and_then(|m| (!m.duplicate).then_some(m.first.as_ref()?))
                    .is_some_and(|row| {
                        row.location.object_id == id
                            && row.location.pack_id <= self.ceiling
                            && row.location.role == layerfs_content::ObjectRole::FileState
                    });
                if !is_file_state {
                    continue;
                }
                if let Ok((canonical, _)) = resolver.resolve(id) {
                    if let Ok(state) = layerfs_content::file::mapping::decode_file_state(&canonical)
                    {
                        roots.push(state.mapping_root);
                    }
                }
            }
        }
        if roots.is_empty() {
            return;
        }
        roots.sort_unstable();
        roots.dedup();
        self.locations(&roots);
        self.fetch_child_packs_keeping(&roots, ids);
        self.prefetch_delta_bases(&roots);
    }

    pub(in crate::diagnostic) fn prefetch_delta_bases(&self, seeds: &[ObjectId]) {
        let mut seen: HashSet<ObjectId> = seeds.iter().copied().collect();
        let mut frontier: Vec<ObjectId> = seeds.to_vec();
        for _ in 0..MAX_DELTA_PREFETCH_DEPTH {
            if self.input.options.check().is_err() || frontier.is_empty() {
                break;
            }
            let mut bases = Vec::new();
            for id in &frontier {
                if let Some(base) = self.peek_delta_base(*id) {
                    if seen.insert(base) {
                        bases.push(base);
                    }
                }
            }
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
        // SQLite can hold a locator whose pack is missing. Read it directly
        // before reporting that this identity has no locator at all.
        Ok(self.input.read.location(&id)?)
    }

    pub fn has_one_location(&self, id: ObjectId) -> StorageResult<bool> {
        let matched = self.input.lookup(id)?;
        Ok(!matched.duplicate
            && matched
                .first
                .is_some_and(|row| row.location.object_id == id))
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

    pub fn read(&self, id: ObjectId) -> StorageResult<Vec<u8>> {
        let State {
            packs,
            pool,
            groups,
            workspace,
        } = &mut *self.state.borrow_mut();
        let mut counters = ChainCounters::default();
        let mut resolver = Resolver::new(
            &self.input,
            self.ceiling,
            &self.capacities,
            BodyCaches { packs, pool },
            groups,
            workspace,
            &mut counters,
        );
        resolver.resolve(id).map(|(bytes, _)| bytes)
    }
}

impl AuthenticatedObjects for Reader<'_> {
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        if ids.len() > 1 {
            self.locations(ids);
            self.child_packs(ids);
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
