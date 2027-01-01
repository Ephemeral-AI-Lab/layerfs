//! Delta-chain hints (#758): validation, binding, group prefetch and fallback.
//!
//! A chain member says where a base might be stored. The walk binds it to the
//! base the child record names and checks it there; reconstruction then hashes
//! every object. A hint that disagrees is dropped and counted, and the read
//! goes on level by level from authoritative locates.

use super::{
    super::Fetch,
    fetch::{bad_position, check_info},
    units::GroupPlan,
};
use crate::save::select::counters::PortWait;
use crate::{
    encoding::{delta::read::cached_base, PackAcquisition, PackCache, PackUnit},
    error::{StorageError, StorageResult},
    location::{ChainMember, LocatedChains, LocatedObject, ObjectLocation, PackInfo},
    pack::layout,
    policy::{DEPENDENCY_PACK_CACHE_BYTES, READ_OBJECT_LIMIT},
    port::PersistenceError,
    port::{AcquiredPackRead, GroupRead, GroupReadAnswer, PackReadChoice, PackReadPlan},
};
use layerfs_content::{ObjectId, ObjectRole};
use std::collections::{BTreeMap, BTreeSet};

/// Positions one chain contributes at most: its root and every member.
const CHAIN_ENTRIES: usize = layerfs_content::MAXIMUM_DELTA_MAX_DEPTH as usize + 1;

/// Chains of located roots, the walk's position in each, and pack directories,
/// each bounded.
#[derive(Default)]
pub(super) struct Hints {
    pub(super) chains: BTreeMap<ObjectId, (u64, Vec<ChainMember>)>,
    /// A child the demand bound: its base is member `depth` of `root`'s chain
    /// of that generation. A root's own is member 0.
    next: BTreeMap<ObjectId, (ObjectId, u64, usize)>,
    directories: BTreeMap<i64, (PackInfo, Vec<u8>)>,
    /// Packs whose kept directory prefix was read and parsed from `pack.body`.
    body_directories: BTreeSet<i64>,
    directory_bytes: usize,
    generation: u64,
    /// Packs whose descriptor only a bound member gave: forgotten with the
    /// hints and at the next demand, unless confirmed first.
    packs: BTreeSet<i64>,
    /// The page of a Save's group reads fetched with the one before it
    /// (`pages.rs` `page_ahead`): at most one page's bytes.
    pub(super) page_ahead: Vec<(GroupRead, super::pages::Answer)>,
}
impl Hints {
    /// Whether no located root's chain is known.
    pub(super) fn is_empty(&self) -> bool {
        self.chains.is_empty()
    }
    /// Keeps one checked pack directory within the bound.
    fn directory(&mut self, pack: PackInfo, prefix: Vec<u8>) {
        self.insert_directory(pack, prefix, false);
    }
    /// Keeps a pack directory read and validated from `pack.body` within the bound.
    fn insert_directory(&mut self, pack: PackInfo, prefix: Vec<u8>, from_body: bool) {
        if let Some((old, old_prefix)) = self.directories.get(&pack.pack_id) {
            if *old == pack {
                if !from_body || self.body_directories.contains(&pack.pack_id) {
                    return;
                }
                let next_bytes = self
                    .directory_bytes
                    .saturating_sub(old_prefix.len())
                    .saturating_add(prefix.len());
                if next_bytes > DEPENDENCY_PACK_CACHE_BYTES {
                    (self.directories, self.directory_bytes) = Default::default();
                    self.body_directories.clear();
                }
                self.directory_bytes += prefix.len();
                if let Some((_, prev)) = self.directories.insert(pack.pack_id, (pack, prefix)) {
                    self.directory_bytes = self.directory_bytes.saturating_sub(prev.len());
                }
                self.body_directories.insert(pack.pack_id);
                return;
            }
        }
        if self.directory_bytes + prefix.len() > DEPENDENCY_PACK_CACHE_BYTES {
            (self.directories, self.directory_bytes) = Default::default();
            self.body_directories.clear();
        }
        self.directory_bytes += prefix.len();
        if let Some((_, old)) = self.directories.insert(pack.pack_id, (pack, prefix)) {
            self.directory_bytes = self.directory_bytes.saturating_sub(old.len());
            self.body_directories.remove(&pack.pack_id);
        }
        if from_body {
            self.body_directories.insert(pack.pack_id);
        }
    }
    /// The kept body-verified directory bytes of payload pack `pack_id`.
    pub(super) fn payload_prefix(&self, pack_id: i64, length: usize) -> Option<&[u8]> {
        if !self.body_directories.contains(&pack_id) {
            return None;
        }
        let (info, prefix) = self.directories.get(&pack_id)?;
        (info.length == length && info.domain == crate::location::PackDomain::Payload)
            .then_some(&prefix[..])
    }
    /// Keeps one checked payload pack directory read from `pack.body`.
    pub(super) fn keep_payload_directory(&mut self, info: PackInfo, prefix: Vec<u8>) {
        if info.domain == crate::location::PackDomain::Payload {
            self.insert_directory(info, prefix, true);
        }
    }
    /// Drops any kept directory entry for `pack_id` after a read failure.
    pub(super) fn forget_directory(&mut self, pack_id: i64) {
        if let Some((_, old)) = self.directories.remove(&pack_id) {
            self.directory_bytes = self.directory_bytes.saturating_sub(old.len());
        }
        self.body_directories.remove(&pack_id);
    }
    /// The pack `id`, when its directory is kept.
    pub(super) fn pack_of_directory(&self, id: i64) -> Option<PackInfo> {
        self.directories.get(&id).map(|(pack, _)| *pack)
    }
    /// The directory kept of `pack`.
    pub(super) fn prefix(&self, pack: PackInfo) -> Option<&[u8]> {
        let kept = self.directories.get(&pack.pack_id);
        kept.filter(|kept| kept.0 == pack).map(|kept| &kept.1[..])
    }
    /// `child`'s chain position: root, generation, depth and the remaining members.
    fn rest(&self, child: ObjectId) -> Option<(ObjectId, u64, usize, &[ChainMember])> {
        let own = || Some((child, self.chains.get(&child)?.0, 0));
        let bound = self.next.get(&child).copied();
        let kept = bound.filter(|at| self.chains.get(&at.0).is_some_and(|c| c.0 == at.1));
        let (root, generation, depth) = kept.or_else(own)?;
        Some((root, generation, depth, &self.chains[&root].1[depth..]))
    }
}

/// Reasons that a provider's answer is itself malformed: a defect, which
/// fails hard and is never taken for a stale hint and replayed.
const PROVIDER_DEFECTS: &[&str] = &[
    "delta chain hint",
    "port locator",
    "port chain locator",
    "port pack descriptor",
    "locator cardinality",
    "inconsistent pack descriptor",
    "group read reply",
    "metadata pack bound",
    "metadata pack cardinality/bytes",
    "metadata pack descriptor",
    "payload descriptor",
    "selected descriptor binding",
    "selected strategy/extent reply",
    "selected whole binding",
    "selected pack binding",
    "unrequested inode value",
    "metadata ordinal missing",
    "content index over slot bound",
    "chain memo element",
];

/// Whether `error` may come from a stale hint: an object, pack or record that
/// is not where the hint said, or bytes that are not what it named. Never an
/// I/O outcome or a provider defect, which are not replayed.
pub(crate) fn hint_failure(error: &StorageError) -> bool {
    match error {
        StorageError::ObjectMissing(_) => true,
        StorageError::Integrity(reason) => !PROVIDER_DEFECTS.contains(reason),
        other => missing_pack(other),
    }
}

/// A provider's `Missing`: the pack a position names is not stored.
fn missing_pack(error: &StorageError) -> bool {
    let StorageError::Io(io) = error else {
        return false;
    };
    io.get_ref()
        .and_then(|inner| inner.downcast_ref::<PersistenceError>())
        .is_some_and(|inner| *inner == PersistenceError::Missing)
}

impl Fetch {
    /// Validates one chain locate's answer. A malformed one is a provider
    /// defect and fails hard.
    pub(super) fn check_chains(
        &self,
        located: &BTreeMap<ObjectId, ObjectRole>,
        answer: &LocatedChains,
    ) -> StorageResult<()> {
        const BAD: StorageError = StorageError::Integrity("port chain locator");
        let mut roots = std::collections::BTreeSet::new();
        for chain in &answer.chains {
            let depth = located.get(&chain.root).map(|role| self.depth_for(*role));
            if !roots.insert(chain.root)
                || !depth.is_some_and(|depth| (1..=depth).contains(&chain.members.len()))
                || chain.members.iter().any(|m| {
                    check_info(m.pack).is_err()
                        || bad_position(m.group_number, m.record_number, m.canonical_length)
                        || m.canonical_length == 0
                })
            {
                return Err(BAD);
            }
        }
        for directory in &answer.directories {
            check_directory(directory.pack, &directory.prefix).map_err(|_| BAD)?;
        }
        Ok(())
    }
    /// Keeps the chains of a checked answer ([`Self::check_chains`]).
    pub(super) fn install_chains(&self, rows: &[LocatedObject], answer: LocatedChains) {
        self.remember_captured_locators(rows, &answer);
        let members: usize = answer.chains.iter().map(|chain| chain.members.len()).sum();
        self.note(|c| {
            c.chain_rows += answer.chains.len() as u64;
            c.chain_members += members as u64;
        });
        if !self.trust_hints.get() {
            return;
        }
        let mut hints = self.hints.borrow_mut();
        hints.make_room(answer.chains.len(), &self.locators.borrow());
        for chain in answer.chains {
            hints.generation += 1;
            let generation = hints.generation;
            hints.chains.insert(chain.root, (generation, chain.members));
        }
        for directory in answer.directories {
            hints.directory(directory.pack, directory.prefix);
        }
    }
    /// Keeps the directories of the packs this handle published, so a group
    /// read plans their ranges (#758), when the provider batches chains.
    pub(super) fn published_directories(&self, packs: &[crate::port::PublishedPack]) {
        if !self.metadata.batched_chain_reads() {
            return;
        }
        let mut hints = self.hints.borrow_mut();
        for pack in packs {
            let body = pack.body();
            if let Ok(header) = layout::parse_header(body) {
                hints.insert_directory(pack.info(), body[..header.body_offset].to_vec(), true);
            }
        }
    }
    fn depth_for(&self, role: ObjectRole) -> usize {
        usize::from(
            self.capacities
                .get()
                .map_or(layerfs_content::MAXIMUM_DELTA_MAX_DEPTH, |capacities| {
                    capacities.delta_depth_for_role(role)
                }),
        )
    }
    /// Whether `id`'s base has a chain member to bind.
    pub(crate) fn has_hint(&self, id: ObjectId) -> bool {
        self.hints.borrow().rest(id).is_some()
    }
    /// Binds the base `child`'s record names to its member and keeps it as a
    /// hinted locator, so the walk's own locate sends nothing. A member whose
    /// id or end disagrees with the record is stale: its chain is dropped.
    /// Pooled leaves and program pages are rebuilt by the pool reader, which
    /// has no rebuild of its own, so a read locates their bases as before.
    /// A Save binds none: the place a list names can be that of a record that
    /// lost to another writer's, whose chain is not the stored one (#1439).
    pub(super) fn bind(&self, child: &ObjectLocation, base: Option<ObjectId>) -> StorageResult<()> {
        if !self.binds(child.role) {
            return Ok(());
        }
        let mut hints = self.hints.borrow_mut();
        let Some((root, generation, depth, rest)) = hints.rest(child.object_id) else {
            return Ok(());
        };
        let (member, base) = match (rest.first().copied(), base) {
            (None, None) => return Ok(()),
            (Some(m), Some(x)) if m.object_id.is_none_or(|id| id == x) && self.known(&m) => (m, x),
            _ => {
                hints.chains.remove(&root);
                drop(hints);
                self.untell([&root]);
                return self.stale();
            }
        };
        hints.next.insert(base, (root, generation, depth + 1));
        drop(hints);
        if self.locators.borrow().contains_key(&base) {
            return Ok(());
        }
        self.remember_member_pack(member.pack);
        let location = ObjectLocation {
            object_id: base,
            role: child.role,
            canonical_length: member.canonical_length,
            pack_id: member.pack.pack_id,
            group_number: member.group_number,
            record_number: member.record_number,
            base: None,
        };
        let row = LocatedObject {
            location,
            pack: member.pack,
        };
        self.keep_locator(row, true);
        self.absent.borrow_mut().remove(&base);
        self.note(|c| c.chain_hinted_bases += 1);
        Ok(())
    }
    /// Whether [`Self::bind`] binds a member under a child of `role` now.
    fn binds(&self, role: ObjectRole) -> bool {
        self.bind_hints.get()
            && self.trust_hints.get()
            && role != ObjectRole::InodeLeaf
            && !crate::encoding::pool::program_page::is_program_role(role)
    }
    /// A walk that binds no member under `child` (a pooled leaf; a program
    /// page; any walk of a Save) is about to locate `base`, which `child`'s
    /// record names (#768):
    /// the deeper base ids its chain lets cached bytes name
    /// ([`Self::chain_ahead`]) join that locate, so the walk's later levels
    /// find their bases located. Nothing happens when `base` is already
    /// cached, when the walk binds, or when there is nothing to guess: the
    /// walk then locates as before. The rows are authoritative and every
    /// level still takes its base id from the record at its base's location.
    pub(crate) fn locate_ahead(
        &self,
        child: &ObjectLocation,
        base: ObjectId,
        packs: &PackCache,
        workspace: &mut crate::encoding::codec::DecompressionWorkspace,
    ) -> StorageResult<()> {
        if self.binds(child.role) {
            return Ok(());
        }
        let groups = crate::encoding::GroupCache::new();
        let ahead = self.chain_ahead(&[base], &[(child, base)], packs, &groups, workspace);
        if ahead.is_empty() {
            return Ok(());
        }
        self.absent.borrow_mut().remove(&base);
        self.locate(&[&[base][..], &ahead].concat())
    }
    /// A member whose pack descriptor does not contradict a known one.
    fn known(&self, member: &ChainMember) -> bool {
        let descriptors = self.descriptors.borrow();
        descriptors
            .get(&member.pack.pack_id)
            .is_none_or(|old| *old == member.pack)
    }
    /// Keeps the descriptor of a bound member's pack for the walk that
    /// bound it. One no other source gave is a hint: forgotten with the hints
    /// and at the next demand, unless an authoritative descriptor confirms it
    /// first ([`Self::remember_pack`]).
    fn remember_member_pack(&self, info: PackInfo) {
        let mut cache = self.descriptors.borrow_mut();
        // `known` refused a member that contradicts a kept descriptor.
        if cache.contains_key(&info.pack_id) {
            return;
        }
        if cache.len() >= READ_OBJECT_LIMIT {
            cache.clear();
            self.forget_member_marks();
        }
        cache.insert(info.pack_id, info);
        self.hints.borrow_mut().packs.insert(info.pack_id);
    }
    /// Whether `pack`'s kept descriptor came from a member alone; it no
    /// longer counts as one.
    pub(super) fn confirm_member_pack(&self, pack: i64) -> bool {
        self.hints.borrow_mut().packs.remove(&pack)
    }
    /// Forgets which descriptors came from members (their descriptors were
    /// cleared with the rest).
    pub(super) fn forget_member_marks(&self) {
        self.hints.borrow_mut().packs.clear();
    }
    /// Forgets which bases were bound, and every descriptor that only a bound
    /// member gave.
    pub(super) fn forget_member_packs(&self) {
        self.hints.borrow_mut().next.clear();
        let packs = std::mem::take(&mut self.hints.borrow_mut().packs);
        let mut cache = self.descriptors.borrow_mut();
        for pack in packs {
            cache.remove(&pack);
        }
    }
    pub(super) fn stale(&self) -> StorageResult<()> {
        self.note(|c| c.chain_hint_stale += 1);
        if self.strict_hints.get() {
            return Err(StorageError::Integrity("delta chain hint"));
        }
        Ok(())
    }
    /// After a failure that a hint may have caused, on the walk of `chain`
    /// (empty: any walk): when a hinted locator was on it, evicts every hinted
    /// locator, uses no hint until the next demand and returns true, so the
    /// caller rebuilds once from authoritative locates.
    pub(crate) fn drop_hints(&self, chain: &[ObjectId]) -> StorageResult<bool> {
        let involved = {
            let cache = self.locators.borrow();
            chain.is_empty() || chain.iter().any(|id| cache.is_hinted(id))
        };
        if !involved || self.forget_hints(&[]) == 0 {
            return Ok(false);
        }
        self.stale().map(|()| true)
    }
    /// Uses no hint until the next demand; returns how many hinted locators
    /// were evicted. The descriptors only their members gave go with them, and
    /// so does what the readers told each other of the files whose chains were
    /// used ([`Self::untell`]): those this demand bound a member of, and those
    /// with a member in one of `packs`, which did not answer as named.
    pub(super) fn forget_hints(&self, packs: &[i64]) -> usize {
        self.trust_hints.set(false);
        {
            let hints = self.hints.borrow();
            let bound = hints.next.values().map(|(root, ..)| root);
            let failed = |member: &ChainMember| packs.contains(&member.pack.pack_id);
            let named = (hints.chains.iter()).filter(|(_, (_, chain))| chain.iter().any(failed));
            self.untell(bound.chain(named.map(|(root, _)| root)));
        }
        self.forget_member_packs();
        *self.hints.borrow_mut() = Hints::default();
        self.locators.borrow_mut().remove_hinted()
    }
    /// The ids further down the chains of `edges` (each a walked child and
    /// the base its record names) that a locate of this level can carry
    /// (#758): member `k` of a child's chain says where its level-`k` base
    /// may be stored, so the base id the record there names, read from bytes
    /// the caches already hold ([`cached_base`]), is a guess for level
    /// `k + 1`. Nothing is trusted: the guesses are only located with the
    /// level's own ids, so their rows are authoritative, and the walk still
    /// takes every base id from the record at its base's authoritative
    /// location; a wrong guess only leaves the next level to locate its base
    /// as before. Empty unless this level locates anyway (`level` holds an
    /// id the cache lacks), and never more than fills that locate's page, so
    /// that locate is the only statement the guesses join. Only the chains of
    /// edges whose base this level has to locate are followed: a base already
    /// cached was bound from a member or located earlier, and a chain a read
    /// binds binds its deeper bases with no locate (fix 3b). So this serves
    /// the chains a read does not bind (program pages, pooled leaves) and a
    /// Save's reads, which bind none.
    ///
    /// Presence checks set no locator-cache referenced bit and the pack and
    /// decoded-group caches are only peeked. Effects that remain: a wrong
    /// guess's row is cached (or, when absent, remembered as absent), adding
    /// locator-cache pressure, and a guessed row's authoritative descriptor
    /// that contradicts a marked member descriptor makes the hints stale
    /// ([`Fetch::remember_pack`]). A group a guess needs decoded is
    /// decompressed into a decoded-group cache of this call's own (least
    /// recently used eviction, bounded by
    /// [`crate::policy::DECODED_GROUP_CACHE_BYTES`], dropped on return) and
    /// reused while it is held there: a call whose groups fit that bound
    /// decodes each once, but a body over the bound is never kept and a call
    /// that interleaves more distinct groups than fit decodes an evicted one
    /// again. Every decompression is counted in `prefetch_group_decodes`.
    pub(crate) fn chain_ahead(
        &self,
        level: &[ObjectId],
        edges: &[(&ObjectLocation, ObjectId)],
        packs: &PackCache,
        groups: &crate::encoding::GroupCache,
        workspace: &mut crate::encoding::codec::DecompressionWorkspace,
    ) -> Vec<ObjectId> {
        if !self.trust_hints.get() || self.hints.borrow().is_empty() {
            return Vec::new();
        }
        let cached = |id: &ObjectId| {
            self.locators.borrow().holds(id)
                || self.window_holds(id)
                || self.absent.borrow().contains(id)
        };
        let missing: BTreeSet<_> = level.iter().filter(|id| !cached(id)).collect();
        if missing.is_empty() {
            return Vec::new();
        }
        let room = READ_OBJECT_LIMIT.saturating_sub(missing.len());
        let hints = self.hints.borrow();
        let mut ahead = BTreeSet::new();
        let mut decoded = crate::encoding::GroupCache::new();
        let mut decodes = 0_u64;
        'edges: for (child, base) in edges {
            if !missing.contains(base) {
                continue;
            }
            let Some((_, _, _, rest)) = hints.rest(child.object_id) else {
                continue;
            };
            let mut id = *base;
            for member in rest.iter().take_while(|m| self.known(m)) {
                if ahead.len() >= room {
                    break 'edges;
                }
                let location = ObjectLocation {
                    object_id: id,
                    role: child.role,
                    canonical_length: member.canonical_length,
                    pack_id: member.pack.pack_id,
                    group_number: member.group_number,
                    record_number: member.record_number,
                    base: None,
                };
                let next = cached_base(
                    packs,
                    groups,
                    &mut decoded,
                    workspace,
                    &mut decodes,
                    &location,
                );
                let Some(next) = next else {
                    break;
                };
                if !cached(&next) && !missing.contains(&next) {
                    ahead.insert(next);
                }
                id = next;
            }
        }
        if decodes > 0 {
            self.note(|c| c.prefetch_group_decodes += decodes);
        }
        ahead.into_iter().collect()
    }
    /// The ids below `roots` in their chains that the cache does not hold, as
    /// far as the lists and the bytes already read name them: guesses for one
    /// locate, as [`Self::chain_ahead`]'s are.
    pub(crate) fn chain_ids(
        &self,
        roots: &[ObjectLocation],
        packs: &PackCache,
        groups: &crate::encoding::GroupCache,
        workspace: &mut crate::encoding::codec::DecompressionWorkspace,
    ) -> Vec<ObjectId> {
        let (mut decoded, mut decodes) = (crate::encoding::GroupCache::new(), 0_u64);
        let mut edges = Vec::new();
        for root in roots.iter().filter(|root| self.has_hint(root.object_id)) {
            let (own, count) = (&mut decoded, &mut decodes);
            if let Some(base) = cached_base(packs, groups, own, workspace, count, root) {
                edges.push((root, base));
            }
        }
        self.note(|c| c.prefetch_group_decodes += decodes);
        let mut ids: Vec<ObjectId> = edges.iter().map(|(_, base)| *base).collect();
        ids.extend(self.chain_ahead(&ids, &edges, packs, groups, workspace));
        ids
    }
    /// A per-object demand needs a separate result for every requested pack.
    pub(super) fn whole_packs_each(
        &self,
        wanted: Vec<PackInfo>,
        packs: &mut PackCache,
    ) -> StorageResult<()> {
        let mut reads = Vec::with_capacity(wanted.len());
        for info in wanted {
            match self.published_body(info.pack_id)? {
                Some((info, body)) => packs.insert(info.pack_id, body)?,
                None if self.is_refused(info.pack_id) => {}
                None => reads.push(GroupRead {
                    pack: info,
                    ranges: Vec::new(),
                    short: false,
                }),
            }
        }
        if reads.is_empty() {
            return Ok(());
        }
        self.note(|c| {
            c.read_packs += 1;
            c.pack_misses += reads.len() as u64;
        });
        let mut answers = Vec::new();
        self.waited(PortWait::Group, || {
            self.metadata.read_groups_classified(&reads, &mut answers)
        })?;
        if answers.len() != reads.len() {
            return Err(StorageError::Integrity("metadata pack cardinality/bytes"));
        }
        for (read, answer) in reads.iter().zip(answers) {
            let id = read.pack.pack_id;
            let pack = match answer {
                Ok(GroupReadAnswer::Whole(pack)) if pack.info() == read.pack => pack,
                Ok(_) => return Err(StorageError::Integrity("metadata pack descriptor")),
                Err(error @ (PersistenceError::Missing | PersistenceError::Malformed)) => {
                    self.refuse(id, error.into());
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            let (info, body) = pack.into_parts();
            if let Err(error) = super::fetch::validate_frame(info, &body) {
                self.refuse(id, error);
                continue;
            }
            self.remember_pack(info)?;
            self.note(|c| c.pack_read_bytes += body.len() as u64);
            packs.insert(id, body)?;
        }
        Ok(())
    }
    /// The groups `rows` need, each with its pack and whether an
    /// authoritative row names it: their own, their chains' members and,
    /// when the provider batches them, their local chains. True when a member
    /// or a local chain is involved.
    pub(super) fn needs(
        &self,
        rows: &[ObjectLocation],
        batched: bool,
        out: &mut Vec<(PackInfo, usize, bool)>,
    ) -> bool {
        let hints = self.hints.borrow();
        let mut members = false;
        for location in rows {
            let info = self.descriptors.borrow().get(&location.pack_id).copied();
            out.extend(info.map(|info| (info, location.group_number, true)));
            let rest = hints
                .rest(location.object_id)
                .map_or(&[][..], |hint| hint.3);
            members |= !rest.is_empty();
            let known = rest.iter().filter(|m| self.known(m));
            out.extend(known.map(|m| (m.pack, m.group_number, false)));
            if batched {
                members |= self.local_chain(location, &mut |info, group| {
                    out.push((info, group, true));
                });
            }
        }
        members
    }
    /// Adds the groups of `location`'s chain as this handle's cache knows
    /// it: published rows carry their `base`, followed through authoritative
    /// locators only (a lost row was invalidated, so its winner is located
    /// again) until a base is not cached or the record is FULL.
    fn local_chain(
        &self,
        location: &ObjectLocation,
        add: &mut impl FnMut(PackInfo, usize),
    ) -> bool {
        let cache = self.locators.borrow();
        let mut base = location.base;
        let mut found = false;
        for _ in 0..CHAIN_ENTRIES {
            let Some(row) = base.and_then(|id| cache.authoritative(&id)) else {
                break;
            };
            add(row.pack, row.location.group_number);
            found = true;
            base = row.location.base;
        }
        found
    }
    /// The authoritative locations this handle holds for `ids`, in order.
    pub(crate) fn located(&self, ids: impl Iterator<Item = ObjectId>) -> Vec<ObjectLocation> {
        let cache = self.locators.borrow();
        ids.filter_map(|id| cache.authoritative(&id).map(|row| row.location))
            .collect()
    }
    /// One pack's request and its returned-byte cost: the planned ranges where
    /// a directory is known, else the whole pack; `None` when the request
    /// would not fit one call.
    pub(super) fn plan_read(
        &self,
        info: PackInfo,
        groups: &[usize],
        compact_inode_packs: bool,
        acquired: bool,
    ) -> Option<(GroupRead, usize)> {
        let hints = self.hints.borrow();
        let whole = Some((
            GroupRead {
                pack: info,
                ranges: Vec::new(),
                short: false,
            },
            info.length,
        ))
        .filter(|_| info.length <= DEPENDENCY_PACK_CACHE_BYTES);
        let bound = self.metadata.whole_pack_bytes();
        let Some(prefix) = hints.prefix(info) else {
            // An acquisition takes a pack whole only within the provider's bound.
            let bound = bound.max(crate::port::PACK_READ_PREFIX_BYTES);
            return whole.filter(|_| !acquired || info.length <= bound);
        };
        let mut plan = if acquired {
            GroupPlan::new(info.pack_id, groups, false, bound)
        } else {
            GroupPlan::ranged(info.pack_id, groups)
        };
        match plan.select(info, prefix) {
            Ok(PackReadChoice::Ranges(ranges))
                if crate::port::check_ranges(info, prefix.len(), &ranges).is_ok() =>
            {
                if compact_inode_packs
                    && info.domain == crate::location::PackDomain::Metadata
                    && info.length <= crate::policy::PACK_LIMIT / 2
                {
                    return whole;
                }
                let cost = ranges.iter().map(|range| range.length).sum();
                let read = GroupRead {
                    pack: info,
                    ranges,
                    short: false,
                };
                Some((read, cost))
            }
            Ok(_) => whole,
            // A member naming a group the directory lacks is a stale position:
            // the walk meets it there and falls back.
            Err(_) => None,
        }
    }
    /// Checks one answer and turns it into the acquisition the pack cache admits.
    pub(super) fn admit(
        &self,
        read: &GroupRead,
        answer: GroupReadAnswer,
        groups: &[usize],
    ) -> StorageResult<PackAcquisition> {
        let bad = StorageError::Integrity("group read reply");
        match answer {
            GroupReadAnswer::Whole(pack) => {
                let (info, body) = pack.into_parts();
                let length = body.len() as u64;
                let whole = self.whole_reply(info == read.pack, "group read reply", info, body)?;
                self.note(|c| {
                    c.group_read_whole += 1;
                    c.group_read_bytes += length;
                });
                Ok(whole)
            }
            GroupReadAnswer::Ranges(bodies) => {
                let hints = self.hints.borrow();
                let prefix = hints.prefix(read.pack);
                let (Some(prefix), false) = (prefix, read.ranges.is_empty()) else {
                    return Err(bad);
                };
                let mut asked = read.ranges.iter().zip(&bodies);
                let as_asked = asked.all(|(range, body)| {
                    body.len() == range.length || read.short && body.len() < range.length
                });
                if bodies.len() != read.ranges.len() || !as_asked {
                    return Err(bad);
                }
                let mut plan = GroupPlan::ranged(read.pack.pack_id, groups);
                let acquired = AcquiredPackRead::acquire(read.pack, &mut plan, |at, out| {
                    let end = at + out.len();
                    if end <= prefix.len() {
                        out.copy_from_slice(&prefix[at..end]);
                        return Ok(());
                    }
                    let (range, body) = read
                        .ranges
                        .iter()
                        .zip(&bodies)
                        .find(|(range, _)| range.offset <= at && end <= range.offset + range.length)
                        .ok_or(PersistenceError::Malformed)?;
                    let bytes = body.get(at - range.offset..end - range.offset);
                    out.copy_from_slice(bytes.ok_or(PersistenceError::Malformed)?);
                    Ok(())
                });
                if let Some(error) = plan.error {
                    return Err(error);
                }
                let AcquiredPackRead::Units(units) = acquired? else {
                    return Err(bad);
                };
                drop(hints);
                self.remember_pack(read.pack)?;
                let returned: usize = bodies.iter().map(Vec::len).sum();
                self.note(|c| c.group_read_bytes += returned as u64);
                Ok(PackAcquisition::Units(PackUnit::from_acquired(units)?))
            }
        }
    }
}

/// A directory must be exactly `body[0..body_offset)` of a valid pack of its lane.
pub(super) fn check_directory(
    info: PackInfo,
    prefix: &[u8],
) -> StorageResult<(layout::PackHeader, Vec<layout::GroupView>)> {
    check_info(info)?;
    let header = layout::parse_directory_header(prefix, info.length)?;
    if prefix.len() != header.body_offset
        || crate::location::PackDomain::for_lane(header.lane) != info.domain
    {
        return Err(StorageError::Integrity("pack directory width"));
    }
    Ok((header, layout::directory_group_views(prefix, header)?))
}
