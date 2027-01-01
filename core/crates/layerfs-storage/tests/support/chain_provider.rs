//! A provider that answers chain locates and group reads (#758) over the
//! memory engine, with switches that make its answers wrong on purpose.
#![allow(dead_code)]
#[path = "../../../layerfs-content/tests/support/versions.rs"]
mod versions;

use super::metadata::MemoryMetadata;
use layerfs_content::{
    ConstructionPolicy, ContentResult, FinalizedConsumer, FinalizedObject, ObjectId, ObjectRole,
    PredecessorBase,
};
use layerfs_storage::{
    location::{
        ChainMember, InodeValueRow, LocatedChain, LocatedChains, LocatedObject, PackDirectory,
        PackDomain, SignatureRow,
    },
    pack::layout,
    policy::{
        located_group_bytes, StoragePolicy, DEPENDENCY_PACK_CACHE_BYTES, GROUP_READ_BYTES,
        PACK_LIMIT,
    },
    port::*,
    Storage,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
};

use versions::construct_version;

type Edit = Box<dyn FnMut(&mut LocatedChains) + Send>;
type Step = Box<dyn FnOnce() + Send>;
type ClassifiedFault = Result<Vec<(i64, PersistenceError)>, PersistenceError>;
/// One pack's groups a joined locate lends: the pack, where they start in it
/// and their bytes.
pub type Lent = (i64, usize, Vec<u8>);
type EditLent = Box<dyn FnMut(&mut Vec<Lent>) + Send>;

/// Chains follow the `base` the memory engine stored with each published row.
pub struct ChainProvider {
    pub inner: Arc<MemoryMetadata>,
    /// Members carry ids (a logical list) instead of `None` (a physical one).
    pub ids: bool,
    /// Directories of every pack the rows and members name.
    pub directories: bool,
    /// `read_groups` answers ranged requests with `Ranges`; else the default.
    pub ranged: bool,
    /// Rewrites each chain answer before it is returned.
    pub edit: Mutex<Option<Edit>>,
    /// Flips this byte, (pack, offset), wherever a returned range holds it.
    pub corrupt_range: Mutex<Option<(i64, usize)>>,
    /// Answers in reverse request order.
    pub reverse: bool,
    /// Every `read_groups` request.
    pub requests: Mutex<Vec<Vec<GroupRead>>>,
    /// Group pack failures in reply order, or a failure of the entire call.
    pub classified_fault: Mutex<Option<ClassifiedFault>>,
    /// Answers chain locates at all; else `locate` and no chains.
    pub chains: bool,
    /// The `batched_chain_reads` knob.
    pub batched: bool,
    /// The catalog generation the provider names, if it does.
    pub generation: Option<u64>,
    /// The roots of every chain locate, in call order.
    pub asked: Mutex<Vec<Vec<ObjectId>>>,
    /// Runs before the next publication, as another writer would.
    pub before_publish: Mutex<Option<Step>>,
    /// The next chain locate fails with this, once.
    pub fail_locate: Mutex<Option<PersistenceError>>,
    /// The next read of groups or of a pack fails with this, once.
    pub fail_read: Mutex<Option<PersistenceError>>,
    /// The next read of this pack fails so, once.
    pub fail_pack: Mutex<Option<(i64, PersistenceError)>>,
    /// A pack that is still located and whose body answers `Missing`.
    pub gone: Mutex<Option<i64>>,
    /// Joined locates return the whole eligible packs their rows name that
    /// are not resident, as the PostgreSQL provider does.
    pub joined: bool,
    /// A read's joined locate also lends the groups its FULL chunks lie in,
    /// as PostgreSQL does: one run of a pack all of whose rows are FULL.
    pub carries: bool,
    /// Rewrites what a read's joined locate lends before it is lent.
    pub edit_lent: Mutex<Option<EditLent>>,
    /// The resident list of every joined locate, in call order.
    pub residents: Mutex<Vec<Vec<i64>>>,
    /// Every pack whose body it sent, by any read or a joined locate.
    pub sent: Mutex<Vec<i64>>,
}
impl ChainProvider {
    pub fn new(inner: Arc<MemoryMetadata>) -> Self {
        Self {
            inner,
            ids: false,
            directories: true,
            ranged: true,
            edit: Mutex::new(None),
            corrupt_range: Mutex::new(None),
            reverse: false,
            requests: Mutex::new(Vec::new()),
            classified_fault: Mutex::new(None),
            chains: true,
            batched: false,
            generation: None,
            asked: Mutex::new(Vec::new()),
            before_publish: Mutex::new(None),
            fail_locate: Mutex::new(None),
            fail_read: Mutex::new(None),
            fail_pack: Mutex::new(None),
            gone: Mutex::new(None),
            joined: false,
            carries: false,
            edit_lent: Mutex::new(None),
            residents: Mutex::new(Vec::new()),
            sent: Mutex::new(Vec::new()),
        }
    }
    /// The scripted failure of a read of pack `id`, if there is one.
    fn fail(&self, id: i64) -> Result<(), PersistenceError> {
        if let Some(error) = self.fail_read.lock().unwrap().take() {
            return Err(error);
        }
        let failed = self.fail_pack.lock().unwrap().take_if(|fail| fail.0 == id);
        if let Some((_, error)) = failed {
            return Err(error);
        }
        match *self.gone.lock().unwrap() == Some(id) {
            true => Err(PersistenceError::Missing),
            false => Ok(()),
        }
    }
    /// Records one group read of at most `bound` requested bytes.
    fn asked_groups(&self, reads: &[GroupRead], bound: usize) {
        let mut sent = self.sent.lock().unwrap();
        sent.extend(reads.iter().map(|read| read.pack.pack_id));
        self.inner
            .calls
            .lock()
            .unwrap()
            .push(("read_groups", reads.len()));
        self.requests.lock().unwrap().push(reads.to_vec());
        let requested: usize = reads
            .iter()
            .map(|read| match read.ranges.is_empty() {
                true => read.pack.length,
                false => read.ranges.iter().map(|range| range.length).sum(),
            })
            .sum();
        assert!(requested <= bound, "byte cap per call");
    }
    /// One pack's answer to a group read.
    fn group_answer(&self, read: &GroupRead) -> Result<GroupReadAnswer, PersistenceError> {
        self.fail(read.pack.pack_id)?;
        let state = self.inner.state.lock().unwrap();
        let pack = state
            .packs
            .get(&read.pack.pack_id)
            .ok_or(PersistenceError::Missing)?;
        if read.ranges.is_empty() || !self.ranged {
            let body = pack.body.as_ref().clone();
            return PersistedPack::authenticate(pack.info, body).map(GroupReadAnswer::Whole);
        }
        // A range that reaches past its body comes back short.
        let mut bodies = Vec::new();
        for range in &read.ranges {
            let end = pack.body.len().min(range.offset + range.length);
            let bytes = pack.body.get(range.offset..end).unwrap_or_default();
            if bytes.len() < range.length && !read.short {
                return Err(PersistenceError::Malformed);
            }
            bodies.push(bytes.to_vec());
        }
        if let Some((pack, at)) = *self.corrupt_range.lock().unwrap() {
            for (range, body) in read.ranges.iter().zip(&mut bodies) {
                let inside = range.offset <= at && at < range.offset + range.length;
                if pack == read.pack.pack_id && inside {
                    if let Some(byte) = body.get_mut(at - range.offset) {
                        *byte ^= 0x5a;
                    }
                }
            }
        }
        Ok(GroupReadAnswer::Ranges(bodies))
    }
    /// A joined locate's bodies: each pack a row names (a Save demand's
    /// only for inode and directory roles; metadata unless `all`), ordinary
    /// sized or paged, not resident, while they fit [`PACK_LIMIT`] together.
    fn joined_packs(
        &self,
        rows: &[LocatedObject],
        resident: &[i64],
        all: bool,
        bodies: &mut Vec<PersistedPack>,
    ) -> Result<(), PersistenceError> {
        bodies.clear();
        self.residents.lock().unwrap().push(resident.to_vec());
        if !self.joined {
            return Ok(());
        }
        let state = self.inner.state.lock().unwrap();
        let (mut total, mut sent) = (0, BTreeSet::new());
        for row in rows {
            let info = row.pack;
            let eligible = all
                || info.domain == PackDomain::Metadata
                    && matches!(
                        row.location.role,
                        ObjectRole::InodeLeaf
                            | ObjectRole::InodeBranch
                            | ObjectRole::DirectoryLeaf
                            | ObjectRole::DirectoryBranch
                    );
            let body = &state.packs[&info.pack_id].body;
            let version = u32::from_le_bytes(body[8..12].try_into().unwrap());
            if !eligible
                || resident.contains(&info.pack_id)
                || !matches!(
                    version,
                    layout::VERSION_ORDINARY_SIZED | layout::VERSION_ORDINARY_PAGES
                )
                || total + info.length > PACK_LIMIT
                || !sent.insert(info.pack_id)
            {
                continue;
            }
            total += info.length;
            self.sent.lock().unwrap().push(info.pack_id);
            bodies.push(PersistedPack::authenticate(info, body.as_ref().clone())?);
        }
        Ok(())
    }
    /// Sends what the reply to a locate of `roots` objects carries.
    fn lend(
        &self,
        roots: usize,
        rows: &[LocatedObject],
        resident: &[i64],
        groups: GroupTaker<'_>,
    ) -> Result<(), PersistenceError> {
        if !self.carries {
            return Ok(());
        }
        let state = self.inner.state.lock().unwrap();
        let mut wanted: BTreeMap<i64, (BTreeSet<usize>, bool)> = BTreeMap::new();
        for row in rows {
            let group = (row.pack.pack_id, row.location.group_number);
            if groups.held.contains(&group) {
                continue;
            }
            let (numbers, full) = wanted
                .entry(row.pack.pack_id)
                .or_insert((BTreeSet::new(), true));
            numbers.insert(row.location.group_number);
            *full &= row.location.base.is_none();
        }
        let (mut lent, mut total) = (Vec::new(), 0);
        for (id, (numbers, full)) in wanted {
            let body = &state.packs[&id].body;
            let header = layout::parse_header(body).unwrap();
            let (low, high) = (*numbers.first().unwrap(), *numbers.last().unwrap());
            if header.lane != layout::PackLane::Chunk
                || !full
                || resident.contains(&id)
                || numbers.len() != high - low + 1
            {
                continue;
            }
            let views = layout::directory_group_views(body, header).unwrap();
            let (start, end) = (views[low].start, views[high].end);
            total += end - start;
            if total > located_group_bytes(roots) {
                break;
            }
            lent.push((id, start, body[start..end].to_vec()));
        }
        if let Some(edit) = self.edit_lent.lock().unwrap().as_mut() {
            edit(&mut lent);
        }
        for (id, offset, bytes) in &lent {
            let pack = &state.packs[id];
            let header = layout::parse_header(&pack.body).unwrap();
            self.sent.lock().unwrap().push(*id);
            groups.groups.push(LocatedGroups {
                pack: pack.info,
                directory: pack.body[..header.body_offset].to_vec(),
                offset: *offset,
                bytes: bytes.clone(),
            });
        }
        Ok(())
    }
    pub fn calls(&self, name: &str) -> usize {
        let calls = self.inner.calls.lock().unwrap();
        calls.iter().filter(|(call, _)| *call == name).count()
    }
}
impl PackPersistence for ChainProvider {
    fn policy(&self) -> Result<StoragePolicy, PersistenceError> {
        self.inner.policy()
    }
    fn locate(
        &self,
        ids: &[ObjectId],
        out: &mut Vec<LocatedObject>,
    ) -> Result<(), PersistenceError> {
        self.inner.locate(ids, out)
    }
    fn locate_chains(
        &self,
        roots: &[ObjectId],
        rows: &mut Vec<LocatedObject>,
        chains: &mut LocatedChains,
    ) -> Result<(), PersistenceError> {
        if let Some(error) = self.fail_locate.lock().unwrap().take() {
            return Err(error);
        }
        self.asked.lock().unwrap().push(roots.to_vec());
        self.inner.locate(roots, rows)?;
        chains.chains.clear();
        chains.directories.clear();
        if !self.chains {
            return Ok(());
        }
        let state = self.inner.state.lock().unwrap();
        let mut packs = BTreeSet::new();
        for row in rows.iter() {
            packs.insert(row.pack.pack_id);
            let mut members = Vec::new();
            let mut base = row.location.base;
            while let Some(id) = base {
                let location = state.objects[&id];
                members.push(ChainMember {
                    object_id: self.ids.then_some(id),
                    pack: state.packs[&location.pack_id].info,
                    group_number: location.group_number,
                    record_number: location.record_number,
                    canonical_length: location.canonical_length,
                });
                packs.insert(location.pack_id);
                base = location.base;
            }
            if !members.is_empty() {
                let root = row.location.object_id;
                chains.chains.push(LocatedChain { root, members });
            }
        }
        if self.directories {
            for id in packs {
                let pack = &state.packs[&id];
                let header = layout::parse_header(&pack.body).unwrap();
                let prefix = pack.body[..header.body_offset].to_vec();
                chains.directories.push(PackDirectory {
                    pack: pack.info,
                    prefix,
                });
            }
        }
        drop(state);
        if let Some(edit) = self.edit.lock().unwrap().as_mut() {
            edit(chains);
        }
        Ok(())
    }
    fn locate_chains_with_packs(
        &self,
        roots: &[ObjectId],
        resident: &[i64],
        rows: &mut Vec<LocatedObject>,
        chains: &mut LocatedChains,
        bodies: &mut Vec<PersistedPack>,
    ) -> Result<(), PersistenceError> {
        self.locate_chains(roots, rows, chains)?;
        self.joined_packs(rows, resident, false, bodies)
    }
    fn locate_chains_with_all_packs(
        &self,
        roots: &[ObjectId],
        resident: &[i64],
        rows: &mut Vec<LocatedObject>,
        chains: &mut LocatedChains,
        bodies: &mut Vec<PersistedPack>,
        groups: Option<GroupTaker<'_>>,
    ) -> Result<(), PersistenceError> {
        self.locate_chains(roots, rows, chains)?;
        if let Some(groups) = groups {
            self.lend(roots.len(), rows, resident, groups)?;
        }
        self.joined_packs(rows, resident, true, bodies)
    }
    fn read_groups(
        &self,
        reads: &[GroupRead],
        out: &mut Vec<GroupReadAnswer>,
    ) -> Result<(), PersistenceError> {
        self.asked_groups(reads, DEPENDENCY_PACK_CACHE_BYTES);
        out.clear();
        for read in reads {
            out.push(self.group_answer(read)?);
        }
        if self.reverse {
            out.reverse();
        }
        Ok(())
    }
    fn batched_chain_reads(&self) -> bool {
        self.batched
    }
    fn captured_locator_generation(&self) -> Option<u64> {
        self.generation
    }
    fn read_groups_classified(
        &self,
        reads: &[GroupRead],
        out: &mut Vec<Result<GroupReadAnswer, PersistenceError>>,
    ) -> Result<(), PersistenceError> {
        let fault = self.classified_fault.lock().unwrap().take();
        let Some(fault) = fault else {
            self.asked_groups(reads, GROUP_READ_BYTES);
            out.clear();
            if let Some(error) = self.fail_read.lock().unwrap().take() {
                return Err(error);
            }
            // As PostgreSQL's: a pack of another length than its descriptor's
            // fails whole, whatever its read asks for.
            let whole = |read: &GroupRead| {
                let state = self.inner.state.lock().unwrap();
                let pack = state.packs.get(&read.pack.pack_id);
                pack.is_none_or(|pack| pack.body.len() == read.pack.length)
            };
            out.extend(reads.iter().map(|read| match whole(read) {
                true => self.group_answer(read),
                false => Err(PersistenceError::Malformed),
            }));
            if self.reverse {
                out.reverse();
            }
            return Ok(());
        };
        self.requests.lock().unwrap().push(reads.to_vec());
        let mut faults = fault?.into_iter().peekable();
        let state = self.inner.state.lock().unwrap();
        for read in reads {
            assert!(read.ranges.is_empty(), "fixture requests whole packs");
            let answer = if faults
                .peek()
                .is_some_and(|(id, _)| *id == read.pack.pack_id)
            {
                Err(faults.next().unwrap().1)
            } else {
                let pack = &state.packs[&read.pack.pack_id];
                PersistedPack::authenticate(pack.info, pack.body.as_ref().clone())
                    .map(GroupReadAnswer::Whole)
            };
            out.push(answer);
        }
        assert!(
            faults.next().is_none(),
            "all injected faults were exercised"
        );
        Ok(())
    }
    fn read_packs(
        &self,
        ids: &[i64],
        out: &mut Vec<PersistedPack>,
    ) -> Result<(), PersistenceError> {
        self.sent.lock().unwrap().extend_from_slice(ids);
        self.inner.read_packs(ids, out)
    }
    fn read_pack_selection(
        &self,
        id: i64,
        plan: &mut dyn PackReadPlan,
    ) -> Result<PersistedPackRead, PersistenceError> {
        self.sent.lock().unwrap().push(id);
        self.fail(id)?;
        self.inner.read_pack_selection(id, plan)
    }
    fn read_scoped_pack(
        &self,
        id: i64,
        plan: &mut dyn PackReadPlan,
    ) -> Result<AcquiredPackRead, PersistenceError> {
        self.sent.lock().unwrap().push(id);
        self.fail(id)?;
        self.inner.read_scoped_pack(id, plan)
    }
    fn inode_values(
        &self,
        ordinals: &[u32],
        out: &mut Vec<InodeValueRow>,
    ) -> Result<(), PersistenceError> {
        self.inner.inode_values(ordinals, out)
    }
    fn signatures(&self, out: &mut Vec<SignatureRow>) -> Result<(), PersistenceError> {
        self.inner.signatures(out)
    }
    fn reserve(&self, request: Reserve) -> Result<Reserved, PersistenceError> {
        self.inner.reserve(request)
    }
    fn publish(&self, batch: &Publication) -> Result<Published, PersistenceError> {
        let step = self.before_publish.lock().unwrap().take();
        if let Some(step) = step {
            step();
        }
        self.inner.publish(batch)
    }
}

#[derive(Default)]
struct Emitted(Vec<FinalizedObject>);
impl FinalizedConsumer for Emitted {
    fn accept(&mut self, object: FinalizedObject) -> ContentResult<()> {
        self.0.push(object);
        Ok(())
    }
}

fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    (0..len)
        .map(|_| {
            state ^= state << 7;
            state ^= state >> 9;
            state ^= state << 8;
            state as u8
        })
        .collect()
}

/// The shape of a [`history`].
#[derive(Clone, Copy)]
pub struct Shape {
    pub files: usize,
    pub versions: usize,
    pub size: usize,
    /// Each version rewritten whole instead of edited in a few bytes.
    pub rewrite: bool,
    /// The version whose Save opens a fresh handle, with cold caches.
    pub reopen: Option<usize>,
}

/// `files` small files saved over `versions` Saves through `wrap`'s port,
/// strict about hints, each version offered the last as its base. Returns
/// the Store, the newest version of each file and the writer's counts.
pub fn history(
    shape: Shape,
    wrap: impl Fn(Arc<MemoryMetadata>) -> Arc<dyn PackPersistence>,
) -> (
    Arc<MemoryMetadata>,
    Vec<ObjectId>,
    layerfs_storage::Diagnostics,
) {
    history_with(shape, wrap, |storage, objects| {
        let save = storage.begin_save().unwrap();
        for object in objects {
            save.accept(object).unwrap();
        }
        save.finish().unwrap();
    })
}

/// [`history`] whose last version's objects go to `last` instead of a Save.
pub fn history_with(
    shape: Shape,
    wrap: impl Fn(Arc<MemoryMetadata>) -> Arc<dyn PackPersistence>,
    last: impl FnOnce(&Storage, Vec<FinalizedObject>),
) -> (
    Arc<MemoryMetadata>,
    Vec<ObjectId>,
    layerfs_storage::Diagnostics,
) {
    let mut last = Some(last);
    let memory = Arc::new(MemoryMetadata::default());
    let open = || {
        let storage = Storage::new(wrap(memory.clone())).unwrap();
        storage.set_strict_hints(true);
        storage
    };
    let mut storage = open();
    let mut contents: Vec<Vec<u8>> = (0..shape.files)
        .map(|file| noise(file as u64 + 1, shape.size + file * 977))
        .collect();
    let mut roots: Vec<Option<ObjectId>> = vec![None; shape.files];
    let policy = ConstructionPolicy::frozen_default();
    for version in 0..shape.versions {
        if shape.reopen == Some(version) {
            storage = open();
        }
        // Each Save reads its chains itself, not from the packs the last one
        // left (`save/kept_reads.rs`).
        storage.forget_reads();
        for (file, bytes) in contents.iter_mut().enumerate() {
            if shape.rewrite {
                *bytes = noise((version * 1000 + file) as u64 + 7, bytes.len());
            } else {
                let at = (version * 7919 + file * 104_729) % (bytes.len() - 64);
                bytes[at..at + 64].copy_from_slice(&noise((version * 97 + file) as u64, 64));
            }
        }
        let reader = storage.reader().unwrap();
        let mut emitted = Emitted::default();
        let next: Vec<ObjectId> = contents
            .iter()
            .zip(&roots)
            .map(|(bytes, base)| {
                layerfs_telemetry::timer::Timing::disabled("test.construct", |scope| {
                    construct_version(
                        policy,
                        &policy.capacities(),
                        bytes,
                        base.map(|root| PredecessorBase::new(&reader, root)),
                        &mut emitted,
                        scope.child("content"),
                    )
                })
                .0
                .unwrap()
                .root
            })
            .collect();
        drop(reader);
        // Marks where this version's Save starts in the call log.
        memory.calls.lock().unwrap().push(("save", version));
        if version + 1 == shape.versions {
            (last.take().unwrap())(&storage, emitted.0);
        } else {
            let save = storage.begin_save().unwrap();
            for object in emitted.0 {
                save.accept(object).unwrap();
            }
            save.finish().unwrap();
        }
        roots = next.into_iter().map(Some).collect();
    }
    let roots = roots.into_iter().map(Option::unwrap).collect();
    (memory, roots, storage.diagnostics())
}

/// Reads `ids` through a fresh handle over `port`.
pub fn read(
    port: Arc<dyn PackPersistence>,
    ids: &[ObjectId],
    strict: bool,
) -> (
    layerfs_storage::StorageResult<Vec<Vec<u8>>>,
    layerfs_storage::Diagnostics,
) {
    let storage = Storage::new(port).unwrap();
    storage.set_strict_hints(strict);
    let read = storage.reader().unwrap().read_objects(ids);
    (read, storage.diagnostics())
}

/// The depth of `id`'s stored chain.
pub fn depth(memory: &MemoryMetadata, id: ObjectId) -> usize {
    let state = memory.state.lock().unwrap();
    let mut depth = 0;
    let mut base = state.objects[&id].base;
    while let Some(next) = base {
        depth += 1;
        base = state.objects[&next].base;
    }
    depth
}

/// A fresh copy of the Store with an empty call log.
pub fn copy(memory: &MemoryMetadata) -> Arc<MemoryMetadata> {
    let state = memory.state.lock().unwrap().clone();
    let copy = MemoryMetadata::default();
    *copy.state.lock().unwrap() = state;
    Arc::new(copy)
}
