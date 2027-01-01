//! Operation-owned immutable bodies with selective byte/count-bounded eviction.
use crate::pack::layout::{GroupView, PackHeader};
use crate::{policy, StorageError, StorageResult};
use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

#[derive(Debug)]
enum Body {
    Whole(Arc<Vec<u8>>),
    Unit(Box<(PackHeader, GroupView, Vec<u8>)>),
}
impl Body {
    fn len(&self) -> usize {
        match self {
            Self::Whole(body) => body.len(),
            Self::Unit(unit) => unit.2.len(),
        }
    }
}

#[derive(Debug)]
struct Entry {
    body: Body,
    // On a whole body only admit_groups installs Some, after validating the
    // entire immutable directory. A raw insert must still check every entry.
    info: Option<crate::location::PackInfo>,
    touched: Cell<u64>,
}
impl Entry {
    /// One group of a chunk pack, retained by itself.
    fn is_chunk_group(&self) -> bool {
        matches!(&self.body, Body::Unit(unit) if unit.0.lane == crate::pack::layout::PackLane::Chunk)
    }
    fn group(
        &self,
        number: usize,
        source: Option<&dyn crate::location::Source>,
    ) -> StorageResult<crate::encoding::GroupSlice<'_>> {
        let (header, view, bytes) = match &self.body {
            Body::Unit(unit) => (unit.0, unit.1, unit.2.as_slice()),
            Body::Whole(body) => {
                let header = crate::pack::layout::parse_header(body)?;
                let view = if self.info.is_some() {
                    crate::pack::layout::directory_entry(body, header, number, None)?
                } else {
                    if let Some(source) = source {
                        source.note_pack_directory_validation(1, header.group_count);
                    }
                    crate::pack::layout::group_view(body, header, number)?
                };
                let bytes = body
                    .get(view.start..view.end)
                    .ok_or(StorageError::Integrity("group body range"))?;
                (header, view, bytes)
            }
        };
        Ok(crate::encoding::GroupSlice {
            header,
            view,
            bytes,
        })
    }
}
/// Actual body-cache work over one owning reader/save lifetime.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PackCacheWork {
    /// Entries selectively evicted for capacity.
    pub evictions: u64,
    /// Body bytes selectively evicted for capacity.
    pub evicted_bytes: u64,
    /// Highest retained body-byte count, including the isolated singleton exception.
    pub peak_bytes: usize,
}
/// One reader/save's bodies. Ordinary retention is at most 2 MiB and
/// READ_OBJECT_LIMIT entries. An oversized singleton is isolated and bounded by
/// SINGLETON_PACK_LIMIT. The cache is never shared with another operation or
/// setup; a body in it may be: a pack this handle's Save published is the body
/// that Save's own records hold (#393). The charge counts it here, and
/// releasing it here leaves the body to its other holders.
#[derive(Debug, Default)]
pub struct PackCache {
    entries: BTreeMap<(i64, Option<usize>), Entry>,
    retained: usize,
    clock: Cell<u64>,
    work: PackCacheWork,
    sparse_whole_files: bool,
}
impl PackCache {
    /// Empty operation-owned cache.
    pub fn new() -> Self {
        Self::default()
    }
    /// Captured remote Saves often ask for one group from a whole-file pack.
    /// Keep that authenticated group in this allowance once the pack is read.
    pub(crate) fn retain_requested_whole_file_groups(&mut self) {
        self.sparse_whole_files = true;
    }

    /// Presence only; a body consult through `get` updates recency.
    pub fn contains_key(&self, id: &i64) -> bool {
        self.entries.contains_key(&(*id, None))
    }
    /// Pack IDs with any retained body or group, except those of which only
    /// chunk groups are retained ([`Self::chunk_groups`]).
    pub(crate) fn resident_ids(&self) -> impl Iterator<Item = i64> + '_ {
        let other = self.entries.iter().filter(|(_, e)| !e.is_chunk_group());
        other.map(|((pack, _), _)| *pack)
    }
    /// The chunk groups retained by themselves, as (pack, group) in order.
    pub(crate) fn chunk_groups(&self) -> impl Iterator<Item = (i64, usize)> + '_ {
        let chunks = self.entries.iter().filter(|(_, e)| e.is_chunk_group());
        chunks.filter_map(|((pack, group), _)| Some((*pack, (*group)?)))
    }
    /// Keeps a chunk group a locate carried, as [`Self::admit_groups`] keeps one
    /// that a group read returned.
    pub(crate) fn keep_carried(
        &mut self,
        source: &dyn crate::location::Source,
        info: crate::location::PackInfo,
        number: usize,
        group: crate::encoding::GroupSlice<'_>,
    ) -> StorageResult<()> {
        self.check_descriptor(info)?;
        let before = self.work;
        let body = group.bytes.to_vec();
        self.admit_unit(info, number, group.header, group.view, body)?;
        source.note_pack_evictions(
            self.work.evictions - before.evictions,
            self.work.evicted_bytes - before.evicted_bytes,
        );
        Ok(())
    }

    /// Borrows an immutable retained body and records its recency.
    pub fn get(&self, id: &i64) -> Option<&Arc<Vec<u8>>> {
        let entry = self.entries.get(&(*id, None))?;
        let next = self.clock.get().saturating_add(1);
        self.clock.set(next);
        entry.touched.set(next);
        match &entry.body {
            Body::Whole(body) => Some(body),
            Body::Unit(_) => None,
        }
    }
    /// Current owned body bytes, separately from metadata and decode buffers.
    pub fn retained_bytes(&self) -> usize {
        self.retained
    }
    /// Lifetime work counts; never a phase-local memory claim.
    pub fn work(&self) -> PackCacheWork {
        self.work
    }
    /// These bodies for the next owner, at most `limit` bytes of them, the
    /// most recently used. A pack never changes while its Store is open. A
    /// compaction stores a changed pack under the same id, and what is kept
    /// here does not outlive one: it closes the held Store or changes its
    /// generation. Each use still checks the pack's descriptor. The counts and
    /// options of this owner end with it.
    pub(crate) fn handed_on(mut self, limit: usize) -> StorageResult<Self> {
        while self.retained > limit {
            self.evict(&BTreeSet::new())?;
        }
        Ok(Self {
            entries: self.entries,
            retained: self.retained,
            clock: self.clock,
            ..Self::default()
        })
    }
    /// Releases bodies at an explicit private-write or owner boundary.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.retained = 0;
    }
    /// Transfers one body out, preserving exact retained-byte accounting.
    pub fn remove(&mut self, id: &i64) -> Option<Arc<Vec<u8>>> {
        match self.remove_entry((*id, None))? {
            Body::Whole(body) => Some(body),
            Body::Unit(_) => None,
        }
    }
    /// Evicts unrelated bodies before acquiring a bounded physical cohort.
    /// Requested hits cannot be displaced by that cohort's misses. Duplicate
    /// identities or invalid declared widths are refused before acquisition.
    pub fn reserve(&mut self, wanted: &[(i64, usize)]) -> StorageResult<()> {
        let mut ids = BTreeSet::new();
        let mut missing = 0usize;
        let mut misses = 0;
        for &(id, length) in wanted {
            if id <= 0 || length == 0 || length > policy::SINGLETON_PACK_LIMIT || !ids.insert(id) {
                return Err(StorageError::Integrity("pack cache demand"));
            }
            if let Some(body) = self.get(&id) {
                if body.len() != length {
                    return Err(StorageError::Integrity("cached pack length"));
                }
            } else {
                misses += 1;
                missing = missing
                    .checked_add(length)
                    .ok_or(StorageError::Integrity("pack cache bytes"))?;
            }
        }
        let total = wanted
            .iter()
            .try_fold(0usize, |sum, (_, length)| sum.checked_add(*length))
            .ok_or(StorageError::Integrity("pack cache bytes"))?;
        let limit = if wanted.len() == 1 && total > policy::DEPENDENCY_PACK_CACHE_BYTES {
            policy::SINGLETON_PACK_LIMIT
        } else {
            policy::DEPENDENCY_PACK_CACHE_BYTES
        };
        if total > limit || wanted.len() > policy::READ_OBJECT_LIMIT {
            return Err(StorageError::Integrity("pack cache cohort bound"));
        }
        // Oversized bodies never coexist with unrelated ordinary bodies.
        if total > policy::DEPENDENCY_PACK_CACHE_BYTES {
            while self.entries.keys().any(|(id, _)| !ids.contains(id)) {
                self.evict(&ids)?;
            }
        }
        while self.retained.saturating_add(missing) > limit
            || self.entries.len() + misses > policy::READ_OBJECT_LIMIT
        {
            self.evict(&ids)?;
        }
        Ok(())
    }
    /// Admits a real acquired immutable body, releasing only needed victims.
    /// A body its caller shares is kept as that same body (#393).
    pub fn insert(&mut self, id: i64, body: impl Into<Arc<Vec<u8>>>) -> StorageResult<()> {
        let body = body.into();
        if id <= 0 || body.is_empty() || body.len() > policy::SINGLETON_PACK_LIMIT {
            return Err(StorageError::Integrity("pack cache body"));
        }
        if let Some(prior) = self.get(&id) {
            if !Arc::ptr_eq(prior, &body) && prior.as_ref() != body.as_ref() {
                return Err(StorageError::Integrity("immutable cached pack changed"));
            }
            return Ok(());
        }
        self.keep((id, None), Body::Whole(body), None)
    }
    fn keep(
        &mut self,
        key: (i64, Option<usize>),
        body: Body,
        info: Option<crate::location::PackInfo>,
    ) -> StorageResult<()> {
        let oversized = body.len() > policy::DEPENDENCY_PACK_CACHE_BYTES;
        while !self.entries.is_empty()
            && (oversized
                || self.retained.saturating_add(body.len()) > policy::DEPENDENCY_PACK_CACHE_BYTES
                || self.entries.len() >= policy::READ_OBJECT_LIMIT)
        {
            self.evict(&BTreeSet::new())?;
        }
        let next = self.clock.get().saturating_add(1);
        self.clock.set(next);
        self.retained += body.len();
        self.work.peak_bytes = self.work.peak_bytes.max(self.retained);
        self.entries.insert(
            key,
            Entry {
                body,
                info,
                touched: Cell::new(next),
            },
        );
        Ok(())
    }
    /// Removes isolated singleton entries exceeding `DEPENDENCY_PACK_CACHE_BYTES`
    /// while preserving ordinary pack entries.
    pub fn trim_oversized(&mut self) {
        let keys: Vec<(i64, Option<usize>)> = self
            .entries
            .iter()
            .filter(|(_, entry)| entry.body.len() > policy::DEPENDENCY_PACK_CACHE_BYTES)
            .map(|(key, _)| *key)
            .collect();
        for key in keys {
            let _ = self.remove_entry(key);
        }
    }
    /// Removes one cached whole pack body if present.
    pub fn evict_whole(&mut self, id: i64) {
        let _ = self.remove_entry((id, None));
    }
    fn remove_entry(&mut self, key: (i64, Option<usize>)) -> Option<Body> {
        let entry = self.entries.remove(&key)?;
        self.retained -= entry.body.len();
        Some(entry.body)
    }
    /// Borrows a complete encoded group from a whole body or an authenticated
    /// selected unit. Descriptor/eligibility checks precede every unit hit.
    pub fn group<'a>(
        &'a self,
        source: &dyn crate::location::Source,
        id: i64,
        number: usize,
    ) -> StorageResult<Option<crate::encoding::GroupSlice<'a>>> {
        let entry = self
            .entries
            .get(&(id, None))
            .or_else(|| self.entries.get(&(id, Some(number))));
        let Some(entry) = entry else {
            return Ok(None);
        };
        if let Some(info) = entry.info {
            source.validate_cached_pack(info)?;
        }
        let next = self.clock.get().saturating_add(1);
        self.clock.set(next);
        entry.touched.set(next);
        entry.group(number, Some(source)).map(Some)
    }
    /// A held group's bytes for a guess only (#758, `read/hints.rs`
    /// `chain_ahead`): no descriptor check, no recency, no counter, so the
    /// cache and the handle are left as they were. Never a source of bytes a
    /// read returns: [`Self::group`] serves those.
    pub(crate) fn peek_group(
        &self,
        id: i64,
        number: usize,
    ) -> Option<crate::encoding::GroupSlice<'_>> {
        let entry = self
            .entries
            .get(&(id, None))
            .or_else(|| self.entries.get(&(id, Some(number))))?;
        entry.group(number, None).ok()
    }
    /// The entry that holds `id`'s group `number` (its whole body or that
    /// group's unit) and its retained bytes, without touching recency.
    pub(crate) fn held(&self, id: i64, number: usize) -> Option<((i64, Option<usize>), usize)> {
        [(id, None), (id, Some(number))]
            .into_iter()
            .find_map(|key| self.entries.get(&key).map(|entry| (key, entry.body.len())))
    }
    /// Select a single group, checking the descriptor and directory once on a hit.
    pub(crate) fn select_group(
        &mut self,
        source: &dyn crate::location::Source,
        id: i64,
        number: usize,
    ) -> StorageResult<(crate::encoding::GroupSlice<'_>, bool, usize)> {
        let hit = id > 0 && self.held(id, number).is_some();
        let (fetched, bytes) = if hit {
            (false, 0)
        } else {
            self.acquire_groups(source, id, &[number])?
        };
        let selected = self
            .group(source, id, number)?
            .ok_or(StorageError::Integrity("encoded group cache"))?;
        if hit {
            source.note_pack_cache_hit();
        }
        Ok((selected, fetched, bytes))
    }
    // Only raw whole bodies still need a directory walk on a hit.
    // Descriptor eligibility and recency still apply separately to every hit.
    fn whole_cohort(
        &self,
        source: &dyn crate::location::Source,
        id: i64,
        wanted: &BTreeSet<usize>,
    ) -> StorageResult<bool> {
        let Some(entry) = self.entries.get(&(id, None)) else {
            return Ok(false);
        };
        let Body::Whole(body) = &entry.body else {
            return Err(StorageError::Integrity("whole pack admission"));
        };
        let header = crate::pack::layout::parse_header(body)?;
        for &group in wanted {
            if let Some(info) = entry.info {
                source.validate_cached_pack(info)?;
            }
            let next = self.clock.get().saturating_add(1);
            self.clock.set(next);
            entry.touched.set(next);
            if group >= header.group_count {
                return Err(StorageError::Integrity("group ordinal"));
            }
        }
        if entry.info.is_none() {
            source.note_pack_directory_validation(wanted.len(), header.group_count);
            crate::pack::layout::validate_group_demand(body, header, wanted)?;
        }
        Ok(true)
    }
    /// Acquires one deduplicated physical pack's missing groups into the same
    /// byte/count allowance as whole bodies. Reports real acquired source bytes,
    /// including the complete authentication scan for selected results.
    pub fn acquire_groups(
        &mut self,
        source: &dyn crate::location::Source,
        id: i64,
        groups: &[usize],
    ) -> StorageResult<(bool, usize)> {
        if id <= 0 || groups.is_empty() || groups.len() > policy::READ_OBJECT_LIMIT {
            return Err(StorageError::Integrity("encoded group demand"));
        }
        if groups.len() == 1 && self.group(source, id, groups[0])?.is_some() {
            source.note_pack_cache_hit();
            return Ok((false, 0));
        }
        let wanted: BTreeSet<_> = groups.iter().copied().collect();
        if self.whole_cohort(source, id, &wanted)? {
            for _ in &wanted {
                source.note_pack_cache_hit();
            }
            return Ok((false, 0));
        }
        let mut missing = Vec::new();
        for &group in &wanted {
            if self.group(source, id, group)?.is_some() {
                source.note_pack_cache_hit();
            } else {
                missing.push(group);
            }
        }
        if missing.is_empty() {
            return Ok((false, 0));
        }
        // Sparse payload units preserve capacity for unrelated dependency packs.
        // Promote only after retained payload coverage is dense; metadata keeps
        // its second-demand policy. No extra cache/history or error-driven retry.
        let retained_units = self.entries.range((id, Some(0))..=(id, Some(usize::MAX)));
        let mut retained_info = None;
        let mut retained_bytes = 0usize;
        for (_, entry) in retained_units {
            retained_info = retained_info.or(entry.info);
            retained_bytes += entry.body.len();
        }
        let whole_for_reuse = retained_info.is_some_and(|info| {
            info.length <= policy::DEPENDENCY_PACK_CACHE_BYTES
                && (info.domain == crate::location::PackDomain::Metadata
                    || retained_bytes >= info.length.div_ceil(2))
        });
        let before = self.work;
        let mut lend = |length: usize| self.vacate(id, length);
        let acquired = source.acquire_groups_lending(id, &missing, whole_for_reuse, &mut lend);
        source.note_pack_evictions(
            self.work.evictions - before.evictions,
            self.work.evicted_bytes - before.evicted_bytes,
        );
        let acquired = acquired?;
        if whole_for_reuse && !matches!(&acquired, crate::encoding::PackAcquisition::Whole { .. }) {
            return Err(StorageError::Integrity("whole reuse selection reply"));
        }
        self.admit_groups(source, id, &wanted, &missing, acquired)
    }
    /// Admits one acquisition of pack `id`'s `missing` groups, which leaves
    /// every `wanted` group cached: from [`Self::acquire_groups`], or from a
    /// group read that already holds the bytes (#758).
    pub(crate) fn admit_groups(
        &mut self,
        source: &dyn crate::location::Source,
        id: i64,
        wanted: &BTreeSet<usize>,
        missing: &[usize],
        acquired: crate::encoding::PackAcquisition,
    ) -> StorageResult<(bool, usize)> {
        let before = self.work;
        let bytes = match acquired {
            crate::encoding::PackAcquisition::Whole { info, body } => {
                if let Some(info) = info {
                    if info.pack_id != id || info.length != body.len() {
                        return Err(StorageError::Integrity("acquired pack binding"));
                    }
                    self.check_descriptor(info)?;
                }
                let header = crate::pack::layout::parse_header(&body)?;
                if info.is_some_and(|info| {
                    crate::location::PackDomain::for_lane(header.lane) != info.domain
                }) {
                    return Err(StorageError::Integrity("cached whole domain"));
                }
                source.note_pack_directory_validation(wanted.len(), header.group_count);
                let bytes = body.len();
                // Retained units of this pack covering half its bytes make
                // it dense: the whole body is kept (the rule `acquire_groups`
                // applies when it asks for one) and serves its other groups.
                let dense = self
                    .entries
                    .range((id, Some(0))..=(id, Some(usize::MAX)))
                    .map(|(_, entry)| entry.body.len())
                    .sum::<usize>()
                    >= bytes.div_ceil(2);
                let sparse = info.filter(|_| {
                    self.sparse_whole_files
                        && !dense
                        && header.lane == crate::pack::layout::PackLane::WholeFile
                        && header.group_count > 1
                        && wanted.len() == 1
                });
                // For sparse retention, check the directory and retained units
                // before the requested ordinal, as with a materialized directory.
                let empty = BTreeSet::new();
                let check = if sparse.is_some() { &empty } else { wanted };
                crate::pack::layout::validate_group_demand(&body, header, check)?;
                let view_at = |n| crate::pack::layout::directory_entry(&body, header, n, None);
                let retained = self.entries.range((id, Some(0))..=(id, Some(usize::MAX)));
                let mut keys = Vec::new();
                for (key, entry) in retained {
                    let Body::Unit(unit) = &entry.body else {
                        return Err(StorageError::Integrity("cached group view"));
                    };
                    let (cached_header, view, retained_body) = unit.as_ref();
                    if body.get(view.start..view.end) != Some(retained_body.as_slice()) {
                        return Err(StorageError::Integrity("immutable cached group changed"));
                    }
                    let matches = match (sparse, key.1) {
                        (Some(_), Some(n)) if *cached_header == header => view_at(n)? == *view,
                        _ => false,
                    };
                    if !matches {
                        keys.push(*key);
                    }
                }
                for key in keys {
                    self.remove_entry(key);
                }
                if let (Some(info), Some(&number)) = (sparse, wanted.first()) {
                    if !self.entries.contains_key(&(id, Some(number))) {
                        let view = view_at(number)?;
                        let group = body
                            .get(view.start..view.end)
                            .ok_or(StorageError::Integrity("retained whole-file group"))?;
                        self.admit_unit(info, number, header, view, group.to_vec())?;
                    }
                    source.note_pack_evictions(
                        self.work.evictions - before.evictions,
                        self.work.evicted_bytes - before.evicted_bytes,
                    );
                    return Ok((true, bytes));
                }
                // Preserve the existing-body length check. On a miss there are
                // no same-pack units left and insertion enforces both limits.
                if self.contains_key(&id) {
                    self.reserve(&[(id, bytes)])?;
                }
                self.insert(id, body)?;
                self.entries
                    .get_mut(&(id, None))
                    .ok_or(StorageError::Integrity("whole pack admission"))?
                    .info = info;
                bytes
            }
            crate::encoding::PackAcquisition::Units(units) => {
                let info = units
                    .first()
                    .ok_or(StorageError::Integrity("empty selected reply"))?
                    .info;
                self.check_descriptor(info)?;
                let mut expected: BTreeSet<_> = missing.iter().copied().collect();
                if info.pack_id != id
                    || expected.len() != units.len()
                    || units
                        .iter()
                        .any(|unit| unit.info != info || !expected.remove(&unit.number))
                {
                    return Err(StorageError::Integrity("selected group reply"));
                }
                for unit in units {
                    self.admit_unit(info, unit.number, unit.header, unit.view, unit.body)?;
                }
                info.length
            }
        };
        source.note_pack_evictions(
            self.work.evictions - before.evictions,
            self.work.evicted_bytes - before.evicted_bytes,
        );
        if self.whole_cohort(source, id, wanted)? {
            return Ok((true, bytes));
        }
        for &group in wanted {
            if self.group(source, id, group)?.is_none() {
                return Err(StorageError::Integrity("cohort evicted required group"));
            }
        }
        Ok((true, bytes))
    }
    fn admit_unit(
        &mut self,
        info: crate::location::PackInfo,
        number: usize,
        header: crate::pack::layout::PackHeader,
        view: crate::pack::layout::GroupView,
        body: Vec<u8>,
    ) -> StorageResult<()> {
        if body.len() > policy::DEPENDENCY_PACK_CACHE_BYTES {
            return Err(StorageError::Integrity("selected cache bound"));
        }
        self.keep(
            (info.pack_id, Some(number)),
            Body::Unit(Box::new((header, view, body))),
            Some(info),
        )
    }
    /// Makes room for pack `id`'s whole body of `length` bytes before it is
    /// read, as [`Self::reserve`] else does when it is kept, and returns the
    /// memory of another pack's body that left for it.
    fn vacate(&mut self, id: i64, length: usize) -> Option<Vec<u8>> {
        // One group of the pack may be all that is kept, or an oversized pack
        // alone: their admission decides who leaves.
        if self.sparse_whole_files
            || length > policy::PACK_LIMIT
            || self.retained + length <= policy::DEPENDENCY_PACK_CACHE_BYTES
        {
            return None;
        }
        // The whole body replaces the pack's own units.
        let units = self.entries.range((id, Some(0))..=(id, Some(usize::MAX)));
        let units: usize = units.map(|(_, entry)| entry.body.len()).sum();
        let own = BTreeSet::from([id]);
        let mut memory = None;
        while self.retained - units + length > policy::DEPENDENCY_PACK_CACHE_BYTES {
            // Only a body's last owner gets its memory: one that somebody still
            // holds (#393) stays theirs, and no slice out of this cache lives
            // while it is borrowed mutably. Memory much longer than `length`
            // would be kept without being counted.
            let left = match self.evict(&own).ok()? {
                Body::Whole(body) => Arc::into_inner(body),
                Body::Unit(unit) => Some(unit.2),
            };
            memory = left
                .filter(|left| (length..=length + length / 4).contains(&left.capacity()))
                .or(memory);
        }
        memory
    }
    fn check_descriptor(&self, info: crate::location::PackInfo) -> StorageResult<()> {
        if self
            .entries
            .range((info.pack_id, None)..=(info.pack_id, Some(usize::MAX)))
            .any(|(_, entry)| entry.info.is_some_and(|old| old != info))
        {
            return Err(StorageError::Integrity(
                "immutable cached descriptor changed",
            ));
        }
        Ok(())
    }
    /// Removes the body read longest ago, outside `protected`, and returns it.
    fn evict(&mut self, protected: &BTreeSet<i64>) -> StorageResult<Body> {
        let id = self
            .entries
            .iter()
            .filter(|(id, _)| !protected.contains(&id.0))
            .min_by_key(|(id, entry)| (entry.touched.get(), **id))
            .map(|(id, _)| *id)
            .ok_or(StorageError::Integrity("pack cache protected capacity"))?;
        let body = self
            .remove_entry(id)
            .ok_or(StorageError::Integrity("pack cache victim"))?;
        self.work.evictions += 1;
        self.work.evicted_bytes += body.len() as u64;
        Ok(body)
    }
}
