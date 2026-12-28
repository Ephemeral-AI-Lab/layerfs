//! Existing Storage reconstruction over bounded reads from one snapshot.
use super::{view::View, Options};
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
    collections::{BTreeMap, HashMap},
};

pub(crate) const OBJECTS: usize = 1024;
pub(crate) const PACK_BYTES: usize = 8 * 1024 * 1024;
const HELD_LOCATORS: usize = 8 * OBJECTS;

pub(crate) type PackRequest = (i64, usize);
pub(crate) type PackResults = Vec<Result<PersistedPack, PersistenceError>>;
type Located = Result<LocatedObject, PersistenceError>;
pub(crate) type LocationRows = Result<Vec<(ObjectId, Located)>, PersistenceError>;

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

#[derive(Default)]
pub(in crate::diagnostic) struct Locations(
    HashMap<ObjectId, Result<LocatorMatch, PersistenceError>>,
);

#[derive(Clone, Default)]
struct LocatorMatch {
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
}

impl Locations {
    pub fn fetch(&mut self, read: &dyn ObjectReads, ids: &[ObjectId], options: Options<'_>) {
        for chunk in ids.chunks(OBJECTS) {
            if options.check().is_err() {
                break;
            }
            let mut missing: Vec<_> = chunk
                .iter()
                .copied()
                .filter(|id| !self.0.contains_key(id))
                .collect();
            missing.sort_unstable();
            missing.dedup();
            if missing.is_empty() {
                continue;
            }
            match read.locate_rows(&missing) {
                Ok(found) => {
                    for id in missing {
                        self.0.insert(id, Ok(LocatorMatch::default()));
                    }
                    for (id, row) in found {
                        if let Some(location) = self.0.get_mut(&id) {
                            match (location, row) {
                                (Ok(rows), Ok(row)) => rows.record(row),
                                (slot @ Ok(_), Err(error)) => *slot = Err(error),
                                (Err(_), _) => {}
                            }
                        }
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

    fn retain(&mut self, audited: Self) {
        if self.0.len() + audited.0.len() > HELD_LOCATORS {
            self.0.clear();
        }
        self.0.extend(
            audited
                .0
                .into_iter()
                .filter(|(_, result)| result.as_ref().is_ok_and(|rows| rows.first.is_some()))
                .take(HELD_LOCATORS),
        );
    }

    pub fn take(&mut self, ids: &[ObjectId]) -> Self {
        Self(
            ids.iter()
                .filter_map(|id| self.0.remove(id).map(|row| (*id, row)))
                .collect(),
        )
    }

    pub fn pack_id(&self, id: &ObjectId) -> Option<i64> {
        Some(self.0.get(id)?.as_ref().ok()?.first.as_ref()?.pack.pack_id)
    }

    pub fn packs(&self, ids: &[ObjectId]) -> BTreeMap<i64, usize> {
        ids.iter()
            .filter_map(|id| self.0.get(id)?.as_ref().ok()?.first.as_ref())
            .map(|row| (row.pack.pack_id, row.pack.length))
            .collect()
    }
}

pub(super) type Packs = BTreeMap<i64, Result<PersistedPack, PersistenceError>>;

pub(super) fn fetch_packs(
    read: &dyn ObjectReads,
    requests: &[PackRequest],
    options: Options<'_>,
) -> Packs {
    requests
        .iter()
        .map(|&(id, _)| id)
        .zip(read.packs(requests, options))
        .collect()
}

struct Input<'a> {
    read: &'a dyn ObjectReads,
    options: Options<'a>,
    locations: RefCell<Locations>,
    packs: RefCell<Packs>,
    child_packs: RefCell<Packs>,
}

impl Input<'_> {
    fn lookup(&self, id: ObjectId) -> StorageResult<LocatorMatch> {
        self.options
            .check()
            .map_err(|_| StorageError::Integrity("diagnostic deadline"))?;
        let mut locations = self.locations.borrow_mut();
        if !locations.0.contains_key(&id) {
            if locations.0.len() >= HELD_LOCATORS {
                locations.0.clear();
            }
            locations.fetch(self.read, &[id], self.options);
        }
        Ok(locations
            .0
            .get(&id)
            .ok_or(StorageError::Integrity("diagnostic deadline"))?
            .clone()?)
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
            None => self
                .read
                .packs(&[(pack_id, 0)], self.options)
                .pop()
                .ok_or(StorageError::Integrity("missing diagnostic pack"))?,
        };
        Ok(pack?.into_parts().1)
    }
    fn inode_values(
        &self,
        ordinals: &[u32],
    ) -> StorageResult<Vec<[u8; layerfs_content::inode_leaf::INODE_VALUE_BYTES]>> {
        self.options
            .check()
            .map_err(|_| StorageError::Integrity("diagnostic deadline"))?;
        let rows = self.read.inode_values(ordinals)?;
        ordinals
            .iter()
            .map(|ordinal| {
                rows.iter()
                    .find(|r| r.ordinal == *ordinal)
                    .map(|r| r.value)
                    .ok_or(StorageError::Integrity("missing diagnostic ordinal"))
            })
            .collect()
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
        Ok(Self {
            input: Input {
                read,
                options,
                locations: RefCell::default(),
                packs: RefCell::default(),
                child_packs: RefCell::default(),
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
        self.input.locations.replace(locations);
        self.input.packs.replace(packs);
        self.input.child_packs.borrow_mut().clear();
    }

    pub(in crate::diagnostic) fn take_locations(&self) -> Locations {
        std::mem::take(&mut *self.input.locations.borrow_mut())
    }

    pub(in crate::diagnostic) fn retain_locations(&self, locations: Locations) {
        self.input.locations.borrow_mut().retain(locations);
    }

    pub fn locations(&self, ids: &[ObjectId]) {
        if self.input.locations.borrow().0.len() > HELD_LOCATORS {
            self.input.locations.borrow_mut().0.clear();
        }
        self.input
            .locations
            .borrow_mut()
            .fetch(self.input.read, ids, self.input.options);
    }

    /// The location of each of `ids`, in their order, read in batches and kept
    /// for the reads that follow. `None` for an identity without a location, or
    /// whose location did not read or is not one a read may use: repeated, of
    /// another identity, or past the ceiling. At most [`OBJECTS`] identities,
    /// so that all of them are held at once.
    pub fn located(&self, ids: &[ObjectId]) -> Vec<Option<ObjectLocation>> {
        self.locations(ids);
        let held = self.input.locations.borrow();
        ids.iter()
            .map(|id| {
                let matched = held.0.get(id)?.as_ref().ok()?;
                let location = matched.first.as_ref()?.location;
                (!matched.duplicate
                    && location.object_id == *id
                    && location.pack_id <= self.ceiling)
                    .then_some(location)
            })
            .collect()
    }

    pub fn child_packs(&self, ids: &[ObjectId]) {
        let input = &self.input;
        let primary = input.packs.borrow();
        let state = self.state.borrow();
        let mut held = input.child_packs.borrow_mut();
        let wanted = input.locations.borrow().packs(ids);
        let mut bytes = 0usize;
        let requests: Vec<_> = wanted
            .into_iter()
            .filter(|(id, _)| !primary.contains_key(id) && !state.packs.contains_key(id))
            .take_while(|(_, len)| {
                bytes += len;
                bytes <= PACK_BYTES
            })
            .collect();
        if requests.is_empty() {
            return;
        }
        let requests: Vec<_> = requests
            .into_iter()
            .filter(|(id, _)| !held.contains_key(id))
            .collect();
        if requests.is_empty() {
            return;
        }
        let resident = held
            .values()
            .filter_map(|result| result.as_ref().ok())
            .map(|pack| pack.info().length)
            .sum::<usize>();
        if resident + requests.iter().map(|&(_, len)| len).sum::<usize>() > PACK_BYTES {
            held.clear();
        }
        held.extend(fetch_packs(input.read, &requests, input.options));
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
