//! Group reads a page at a time (#758): what one page holds, the reads it
//! plans, and a Save's page read with the one before it (#433).
use super::{super::Fetch, units::Planned};
use crate::{
    encoding::PackCache,
    error::{StorageError, StorageResult},
    location::ObjectLocation,
    policy::DEPENDENCY_PACK_CACHE_BYTES,
    port::{GroupRead, GroupReadAnswer, PersistenceError},
    save::select::counters::PortWait,
};
use layerfs_content::ObjectRole;
use std::collections::{BTreeMap, BTreeSet};

/// One pack's answer in a classified group read.
pub(super) type Answer = Result<GroupReadAnswer, PersistenceError>;

/// The six ways a page can be requested.
enum PageMode<'a> {
    Chains,
    CompactChains,
    Acquire,
    Demand,
    /// More of the packs in which the demand goes on.
    Packs,
    /// The page after it, of these consumers, all of the slice
    /// ([`Fetch::page_ahead`]).
    Page(&'a [Vec<ObjectLocation>]),
}

impl Fetch {
    /// Fetches the uncached groups `locations` and their chains need in one
    /// `read_groups` call, as the first page of [`Self::page`] does. Nothing
    /// happens unless a member or a local chain is involved, so rows with no
    /// chain keep today's acquisition.
    pub(crate) fn prefetch_groups(
        &self,
        locations: &[ObjectLocation],
        packs: &mut PackCache,
    ) -> StorageResult<()> {
        let compact = self.compact_inodes(locations);
        let mode = if compact {
            PageMode::CompactChains
        } else {
            PageMode::Chains
        };
        self.fetch_page([locations], packs, mode).map(drop)
    }
    /// [`Self::page`] for a Save's read of `rows`, one consumer each (#272
    /// P1b), each pack planned as its acquisition would be (whole where the
    /// provider takes it whole, else the groups' ranges where a directory is
    /// known), so later demands still find it cached. It pages what
    /// [`Self::page`] pages: nothing unless hints are trusted and the
    /// provider batches group reads or chains are known. Rows that all read
    /// compact inode packs page nothing: they take the one prefetch of
    /// [`Self::prefetch_groups`], which decides compact packs over the rows
    /// it is given, so a demand's compact tail is decided over that tail.
    pub(crate) fn page_rows(
        &self,
        rows: &[ObjectLocation],
        packs: &mut PackCache,
    ) -> StorageResult<usize> {
        if self.compact_inodes(rows) {
            return Ok(0);
        }
        self.fetch_page(rows.chunks(1), packs, PageMode::Acquire)
    }
    fn compact_inodes(&self, rows: &[ObjectLocation]) -> bool {
        self.compact_inode_packs.get()
            && rows
                .iter()
                .all(|row| matches!(row.role, ObjectRole::InodeLeaf | ObjectRole::InodeBranch))
    }
    /// Pages a demand (#758): fetches the uncached groups of the longest
    /// leading run of `consumers` (each the rows one consumer reads next) and
    /// of their chains in one `read_groups` call of at most
    /// [`DEPENDENCY_PACK_CACHE_BYTES`] of returned bytes, into `packs`, and
    /// returns that run's length. The caller consumes the run before it asks
    /// for the next page, so the pack cache still holds every group of it. A
    /// first consumer that does not fit alone has the packs that fit read and
    /// counts as covered. Returns 0, reading nothing, when the provider has no
    /// chains to batch: the caller acquires as before. `onward` reads on in the
    /// packs of the demand ([`Self::read_on`]): for the reads of a mount and
    /// those with one result an object. A Save's own reads plan their packs
    /// themselves.
    pub(crate) fn page<'a>(
        &self,
        consumers: impl IntoIterator<Item = &'a [ObjectLocation]>,
        packs: &mut PackCache,
        onward: bool,
    ) -> StorageResult<usize> {
        let mode = if onward {
            PageMode::Packs
        } else {
            PageMode::Demand
        };
        self.fetch_page(consumers, packs, mode)
    }
    /// [`Self::page`] for a Save's slice of `consumers`, read in one trip
    /// with the page after it (#433): a provider whose every read is a round
    /// trip answers both in one, and the next call finds its own page here.
    /// At most one page is kept ahead, within the same byte bound as a page
    /// ([`DEPENDENCY_PACK_CACHE_BYTES`]). The pages, their order and what
    /// the pack cache holds are those of [`Self::page`].
    pub(crate) fn page_ahead(
        &self,
        consumers: &[Vec<ObjectLocation>],
        packs: &mut PackCache,
    ) -> StorageResult<usize> {
        let rows = consumers.iter().map(Vec::as_slice);
        self.fetch_page(rows, packs, PageMode::Page(consumers))
    }
    /// Drops what is left of the page kept ahead: its slice is admitted.
    pub(crate) fn drop_page_ahead(&self) {
        drop(std::mem::take(&mut self.hints.borrow_mut().page_ahead));
    }
    /// Takes the answer of `read` out of the page kept ahead, if it is there.
    fn take_ahead(&self, read: &GroupRead) -> Option<Answer> {
        let kept = &mut self.hints.borrow_mut().page_ahead;
        let at = kept.iter().position(|(ahead, _)| ahead == read)?;
        Some(kept.swap_remove(at).1)
    }
    /// The answers of `reads`: those the page kept ahead holds, and the rest
    /// in one classified call that also reads the page after this one. `page`
    /// covers the first of the slice's consumers and `ahead` is those that
    /// follow. Each pack answers for itself, so a failure in the page ahead
    /// is kept for its own turn, as an answer is, and nothing is read again.
    fn read_pair(
        &self,
        reads: &[GroupRead],
        page: &[Planned],
        ahead: &[Vec<ObjectLocation>],
        packs: &PackCache,
    ) -> StorageResult<Result<Vec<Answer>, PersistenceError>> {
        let mut kept: Vec<_> = reads.iter().map(|read| self.take_ahead(read)).collect();
        let missing = |kept: &[Option<Answer>]| -> Vec<GroupRead> {
            (reads.iter().zip(kept))
                .filter(|(_, kept)| kept.is_none())
                .map(|(read, _)| read.clone())
                .collect()
        };
        let mut both = missing(&kept);
        let asked = both.len();
        if asked > 0 {
            if !ahead.is_empty() {
                let rows = ahead.iter().map(Vec::as_slice);
                let (next, ..) = self.plan_page(rows, packs, Some(page), false, false)?;
                both.extend(next.into_iter().filter_map(|p| p.read.map(|read| read.0)));
            }
            let mut answers = Vec::new();
            let read = self.waited(PortWait::Group, || {
                self.metadata.read_groups_classified(&both, &mut answers)
            });
            if let Err(error) = read {
                return Ok(Err(error));
            }
            if answers.len() != both.len() {
                return Err(StorageError::Integrity("group read reply"));
            }
            self.note(|c| c.group_reads += 1);
            let next = answers.split_off(asked);
            self.hints.borrow_mut().page_ahead = both.drain(asked..).zip(next).collect();
            let mut answers = answers.into_iter();
            for kept in kept.iter_mut().filter(|kept| kept.is_none()) {
                *kept = answers.next();
            }
        }
        let page: Option<Vec<Answer>> = kept.into_iter().collect();
        page.map(Ok)
            .ok_or(StorageError::Integrity("group read reply"))
    }
    /// Page a demand, a chain prefetch or a Save acquisition.
    ///
    /// A pack only members name is a hint: a member whose descriptor
    /// contradicts a known one is left out, and a failure of a read planned
    /// for members alone makes the hints stale (counted, not used again this
    /// demand) while the read goes on as before. A failure of a pack that
    /// the rows themselves name stays hard. What [`Self::read_on`] added to a
    /// read fails nothing: it is left out where the pack is cut.
    fn fetch_page<'a>(
        &self,
        consumers: impl IntoIterator<Item = &'a [ObjectLocation]>,
        packs: &mut PackCache,
        mode: PageMode<'_>,
    ) -> StorageResult<usize> {
        let compact_inode_packs = matches!(mode, PageMode::CompactChains);
        let acquired = matches!(mode, PageMode::Acquire);
        let batched = self.metadata.batched_chain_reads();
        let per_object = self.refused.borrow().is_some();
        if !self.trust_hints.get() || !batched && self.hints.borrow().is_empty() {
            return Ok(0);
        }
        let (mut page, bytes, covered, members) =
            self.plan_page(consumers, packs, None, compact_inode_packs, acquired)?;
        if matches!(mode, PageMode::Chains | PageMode::CompactChains) && !members {
            return Ok(covered);
        }
        if batched && matches!(mode, PageMode::Packs) {
            self.read_on(&mut page, bytes, packs);
        }
        let (reads, planned): (Vec<GroupRead>, Vec<&Planned>) = page
            .iter()
            .filter_map(|p| p.read.as_ref().map(|(read, _)| (read.clone(), p)))
            .unzip();
        if reads.is_empty() {
            return Ok(covered);
        }
        let mut answers = Vec::new();
        let mut cut = BTreeMap::new();
        if compact_inode_packs || per_object {
            self.waited(PortWait::Group, || {
                self.metadata.read_groups_classified(&reads, &mut answers)
            })?;
            self.note(|c| c.group_reads += 1);
        } else {
            let hinted_only = planned.iter().any(|p| !p.own);
            // Where each read is a round trip, a slice's pages go in pairs.
            let read = match mode {
                PageMode::Page(slice) if batched => {
                    let rest = slice.get(covered..).unwrap_or_default();
                    self.read_pair(&reads, &page, rest, packs)?
                }
                _ => {
                    let mut ordinary = Vec::new();
                    let read = self.waited(PortWait::Group, || {
                        self.metadata.read_groups(&reads, &mut ordinary)
                    });
                    self.note(|c| c.group_reads += 1);
                    read.and_then(|()| {
                        cut = self.cut_packs(&reads, &planned, &ordinary)?;
                        Ok(ordinary.into_iter().map(Ok).collect())
                    })
                }
            };
            match read {
                Err(PersistenceError::Missing | PersistenceError::Malformed) if hinted_only => {
                    let hinted = planned.iter().filter(|p| !p.own);
                    self.forget_hints(&hinted.map(|p| p.info.pack_id).collect::<Vec<_>>());
                    return self.stale().map(|()| covered);
                }
                read => answers = read?,
            }
        }
        if answers.len() != reads.len() {
            return Err(StorageError::Integrity("group read reply"));
        }
        let ranges: usize = reads.iter().map(|read| read.ranges.len()).sum();
        self.note(|c| {
            c.group_read_packs += reads.len() as u64;
            c.group_read_ranges += ranges as u64;
        });
        let mut stale = Vec::new();
        for ((read, answer), p) in reads.iter().zip(answers).zip(planned) {
            let id = read.pack.pack_id;
            let answer = match answer {
                Err(error @ (PersistenceError::Missing | PersistenceError::Malformed))
                    if !p.own =>
                {
                    // An absent pack is absent whoever names it; a malformed
                    // reply to a member's ranges may be the hint's.
                    if error == PersistenceError::Missing {
                        self.refuse(id, error.into());
                    }
                    stale.push(id);
                    continue;
                }
                Err(error @ (PersistenceError::Missing | PersistenceError::Malformed))
                    if per_object =>
                {
                    self.refuse(id, error.into());
                    continue;
                }
                answer => answer?,
            };
            let groups = cut.get(&id).unwrap_or(&p.groups);
            let wanted = groups.iter().copied().collect();
            let admitted = self
                .admit(read, answer, groups)
                .and_then(|acquisition| packs.admit_groups(self, id, &wanted, groups, acquisition));
            match admitted {
                Err(_) if !p.own => stale.push(id),
                Err(error) if per_object && !super::super::objects::call_failure(&error) => {
                    self.refuse(id, error);
                }
                other => {
                    other?;
                }
            }
        }
        if !stale.is_empty() {
            self.forget_hints(&stale);
            return self.stale().map(|()| covered);
        }
        Ok(covered)
    }
    /// The page [`Self::fetch_page`] reads for the longest leading run of
    /// `consumers` that fits it, the bytes it reads and keeps cached, that
    /// run's length, and whether a member or a local chain is involved. With
    /// `first`, the page read just before it: the page after that one,
    /// planned before it is admitted.
    fn plan_page<'a>(
        &self,
        consumers: impl IntoIterator<Item = &'a [ObjectLocation]>,
        packs: &PackCache,
        first: Option<&[Planned]>,
        compact_inode_packs: bool,
        acquired: bool,
    ) -> StorageResult<(Vec<Planned>, usize, usize, bool)> {
        let batched = self.metadata.batched_chain_reads();
        let (mut page, mut bytes, mut covered, mut members) = (Vec::<Planned>::new(), 0, 0, false);
        // Cached entries the page keeps resident, counted in its bytes.
        let mut kept = BTreeSet::new();
        let mut needs = Vec::new();
        let mut trial: Vec<(Option<usize>, Planned)> = Vec::new();
        let mut largest = 0;
        for rows in consumers {
            members |= self.needs(rows, batched, &mut needs);
            // A retained unit can serve an authoritative group while another
            // group needs the whole pack. Its read still has pack authority.
            let authoritative: BTreeSet<_> = if compact_inode_packs {
                needs
                    .iter()
                    .filter_map(|(info, _, own)| own.then_some(info.pack_id))
                    .collect()
            } else {
                BTreeSet::new()
            };
            // This consumer's packs, each with the page's groups and its own,
            // and the cached entries it adds to the page.
            let mut keep = BTreeMap::new();
            for (info, group, own) in needs.drain(..) {
                // A held body is served to every read; a published one
                // only while serving published bodies (`published_has`).
                if self.published_has(info.pack_id) {
                    continue;
                }
                // A pack this per-object demand saw refused is not asked again.
                if self.is_refused(info.pack_id) {
                    continue;
                }
                let cached = |packs: &PackCache| match first {
                    None => {
                        Ok::<_, StorageError>(packs.group(self, info.pack_id, group)?.is_some())
                    }
                    // Judged before `first` is admitted: a guess, which
                    // leaves the cache as it is.
                    Some(first) => Ok(packs.held(info.pack_id, group).is_some()
                        || first.iter().any(|p| {
                            // A pack `first` takes whole has every group.
                            let whole = (p.read.as_ref()).is_some_and(|r| r.0.ranges.is_empty());
                            p.info.pack_id == info.pack_id
                                && (whole || p.groups.binary_search(&group).is_ok())
                        })),
                };
                let held = match cached(packs) {
                    // A member that names a group its held pack lacks is a
                    // stale position, as when the pack is not held: the page
                    // leaves it out, and the walk that meets it decides.
                    Err(_) if !own => continue,
                    held => held?,
                };
                if held {
                    keep.extend(
                        packs
                            .held(info.pack_id, group)
                            .filter(|e| !kept.contains(&e.0)),
                    );
                    continue;
                }
                let at = match trial
                    .iter()
                    .position(|(_, p)| p.info.pack_id == info.pack_id)
                {
                    Some(at) => at,
                    None => {
                        // Page entries are only replaced or appended. A pack above
                        // the largest accepted ID cannot already be on the page.
                        let slot = if info.pack_id > largest {
                            None
                        } else {
                            page.iter().rposition(|p| p.info.pack_id == info.pack_id)
                        };
                        let plan = slot.map(|i| page[i].clone()).unwrap_or(Planned {
                            info,
                            groups: Vec::new(),
                            own: false,
                            read: None,
                            extra: Vec::new(),
                        });
                        trial.push((slot, plan));
                        trial.len() - 1
                    }
                };
                let plan = &mut trial[at].1;
                plan.own |= own || authoritative.contains(&info.pack_id);
                if let Err(slot) = plan.groups.binary_search(&group) {
                    plan.groups.insert(slot, group);
                }
            }
            let retained = keep.values().sum::<usize>();
            let mut next = bytes + retained;
            for (_, planned) in &mut trial {
                // The copy still has the old read until it is replanned.
                next -= planned.cost();
                planned.read =
                    self.plan_read(planned.info, &planned.groups, compact_inode_packs, acquired);
                next += planned.cost();
            }
            if next > DEPENDENCY_PACK_CACHE_BYTES && covered > 0 {
                break;
            }
            bytes += retained;
            kept.extend(keep.into_keys());
            for (slot, planned) in trial.drain(..) {
                // A first consumer over the bound keeps the packs that fit.
                let after = bytes - slot.map_or(0, |i| page[i].cost()) + planned.cost();
                if after > DEPENDENCY_PACK_CACHE_BYTES {
                    continue;
                }
                bytes = after;
                if let Some(at) = slot {
                    page[at] = planned;
                } else {
                    largest = largest.max(planned.info.pack_id);
                    page.push(planned);
                }
            }
            covered += 1;
            if next > DEPENDENCY_PACK_CACHE_BYTES {
                break;
            }
        }
        Ok((page, bytes, covered, members))
    }
}
