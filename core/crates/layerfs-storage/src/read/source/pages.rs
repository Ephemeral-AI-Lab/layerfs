//! Group reads a page at a time (#758): what one page holds, the reads it
//! plans, and a Save's page read with the one before it (#433).
use super::super::Fetch;
use crate::{
    encoding::PackCache,
    error::{StorageError, StorageResult},
    location::{ObjectLocation, PackInfo},
    policy::DEPENDENCY_PACK_CACHE_BYTES,
    port::{GroupRead, GroupReadAnswer, PersistenceError},
    save::select::counters::PortWait,
};
use layerfs_content::ObjectRole;
use std::collections::{BTreeMap, BTreeSet};

/// One pack's answer in a classified group read.
pub(super) type Answer = Result<GroupReadAnswer, PersistenceError>;

/// One pack a page plans: its uncached wanted groups, sorted, whether an
/// authoritative row names it, and its request with its returned-byte cost.
#[derive(Clone)]
struct Planned {
    info: PackInfo,
    groups: Vec<usize>,
    own: bool,
    read: Option<(GroupRead, usize)>,
}
impl Planned {
    fn cost(&self) -> usize {
        self.read.as_ref().map_or(0, |read| read.1)
    }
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
        self.fetch_page([locations], packs, true, compact, false, &[])
            .map(drop)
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
        self.fetch_page(rows.chunks(1), packs, false, false, true, &[])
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
    /// chains to batch: the caller acquires as before.
    pub(crate) fn page<'a>(
        &self,
        consumers: impl IntoIterator<Item = &'a [ObjectLocation]>,
        packs: &mut PackCache,
    ) -> StorageResult<usize> {
        self.fetch_page(consumers, packs, false, false, false, &[])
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
        self.fetch_page(rows, packs, false, false, false, consumers)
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
                let (next, _, _) = self.plan_page(rows, packs, Some(page), false, false)?;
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
    /// [`Self::page`]; with `chained`, nothing is read unless a member or a
    /// local chain is involved; with `acquired`, packs are planned as
    /// [`GroupPlan::new`] plans an acquisition; with `ahead`, all of the
    /// consumers, the next page may be read too ([`Self::page_ahead`]).
    ///
    /// A pack only members name is a hint: a member whose descriptor
    /// contradicts a known one is left out, and a failure of a read planned
    /// for members alone makes the hints stale (counted, not used again this
    /// demand) while the read goes on as before. A failure of a pack that
    /// the rows themselves name stays hard.
    fn fetch_page<'a>(
        &self,
        consumers: impl IntoIterator<Item = &'a [ObjectLocation]>,
        packs: &mut PackCache,
        chained: bool,
        compact_inode_packs: bool,
        acquired: bool,
        ahead: &[Vec<ObjectLocation>],
    ) -> StorageResult<usize> {
        let batched = self.metadata.batched_chain_reads();
        let per_object = self.refused.borrow().is_some();
        if !self.trust_hints.get() || !batched && self.hints.borrow().is_empty() {
            return Ok(0);
        }
        let (page, covered, members) =
            self.plan_page(consumers, packs, None, compact_inode_packs, acquired)?;
        if chained && !members {
            return Ok(covered);
        }
        let (reads, planned): (Vec<GroupRead>, Vec<(Vec<usize>, bool)>) = page
            .iter()
            .filter_map(|p| {
                p.read
                    .clone()
                    .map(|(read, _)| (read, (p.groups.clone(), p.own)))
            })
            .unzip();
        if reads.is_empty() {
            return Ok(covered);
        }
        let mut answers = Vec::new();
        if compact_inode_packs || per_object {
            self.waited(PortWait::Group, || {
                self.metadata.read_groups_classified(&reads, &mut answers)
            })?;
            self.note(|c| c.group_reads += 1);
        } else {
            let hinted_only = planned.iter().any(|(_, own)| !own);
            // Where each read is a round trip, a slice's pages go in pairs.
            let read = if batched && !ahead.is_empty() {
                let rest = ahead.get(covered..).unwrap_or_default();
                self.read_pair(&reads, &page, rest, packs)?
            } else {
                let mut ordinary = Vec::new();
                let read = self.waited(PortWait::Group, || {
                    self.metadata.read_groups(&reads, &mut ordinary)
                });
                self.note(|c| c.group_reads += 1);
                read.map(|()| ordinary.into_iter().map(Ok).collect())
            };
            match read {
                Err(PersistenceError::Missing | PersistenceError::Malformed) if hinted_only => {
                    self.forget_hints();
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
        let mut stale = false;
        for ((read, answer), (groups, own)) in reads.iter().zip(answers).zip(&planned) {
            let id = read.pack.pack_id;
            let answer = match answer {
                Err(error @ (PersistenceError::Missing | PersistenceError::Malformed)) if !own => {
                    // An absent pack is absent whoever names it; a malformed
                    // reply to a member's ranges may be the hint's.
                    if error == PersistenceError::Missing {
                        self.refuse(id, error.into());
                    }
                    stale = true;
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
            let wanted = groups.iter().copied().collect();
            let admitted = self
                .admit(read, answer, groups)
                .and_then(|acquisition| packs.admit_groups(self, id, &wanted, groups, acquisition));
            match admitted {
                Err(_) if !own => stale = true,
                Err(error) if per_object && !super::super::objects::call_failure(&error) => {
                    self.refuse(id, error);
                }
                other => {
                    other?;
                }
            }
        }
        if stale {
            self.forget_hints();
            return self.stale().map(|()| covered);
        }
        Ok(covered)
    }
    /// The page [`Self::fetch_page`] reads for the longest leading run of
    /// `consumers` that fits it, that run's length, and whether a member or
    /// a local chain is involved. With `first`, the page read just before
    /// it: the page after that one, planned before it is admitted.
    fn plan_page<'a>(
        &self,
        consumers: impl IntoIterator<Item = &'a [ObjectLocation]>,
        packs: &PackCache,
        first: Option<&[Planned]>,
        compact_inode_packs: bool,
        acquired: bool,
    ) -> StorageResult<(Vec<Planned>, usize, bool)> {
        let batched = self.metadata.batched_chain_reads();
        let (mut page, mut bytes, mut covered, mut members) = (Vec::<Planned>::new(), 0, 0, false);
        // Cached entries the page keeps resident, counted in its bytes.
        let mut kept = BTreeSet::new();
        for rows in consumers {
            let mut needs = Vec::new();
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
            let mut trial: Vec<Planned> = Vec::new();
            let mut keep = BTreeMap::new();
            for (info, group, own) in needs {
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
                if cached(packs)? {
                    keep.extend(
                        packs
                            .held(info.pack_id, group)
                            .filter(|e| !kept.contains(&e.0)),
                    );
                    continue;
                }
                let at = match trial.iter().position(|p| p.info.pack_id == info.pack_id) {
                    Some(at) => at,
                    None => {
                        let known = page.iter().find(|p| p.info.pack_id == info.pack_id);
                        trial.push(known.cloned().unwrap_or(Planned {
                            info,
                            groups: Vec::new(),
                            own: false,
                            read: None,
                        }));
                        trial.len() - 1
                    }
                };
                trial[at].own |= own || authoritative.contains(&info.pack_id);
                if let Err(slot) = trial[at].groups.binary_search(&group) {
                    trial[at].groups.insert(slot, group);
                }
            }
            let cost = |page: &[Planned], id: i64| {
                page.iter()
                    .find(|p| p.info.pack_id == id)
                    .map_or(0, Planned::cost)
            };
            let mut next = bytes + keep.values().sum::<usize>();
            for planned in &mut trial {
                next -= cost(&page, planned.info.pack_id);
                planned.read =
                    self.plan_read(planned.info, &planned.groups, compact_inode_packs, acquired);
                next += planned.cost();
            }
            if next > DEPENDENCY_PACK_CACHE_BYTES && covered > 0 {
                break;
            }
            bytes += keep.values().sum::<usize>();
            kept.extend(keep.into_keys());
            for planned in trial {
                // A first consumer over the bound keeps the packs that fit.
                let after = bytes - cost(&page, planned.info.pack_id) + planned.cost();
                if after > DEPENDENCY_PACK_CACHE_BYTES {
                    continue;
                }
                bytes = after;
                match page
                    .iter()
                    .position(|p| p.info.pack_id == planned.info.pack_id)
                {
                    Some(at) => page[at] = planned,
                    None => page.push(planned),
                }
            }
            covered += 1;
            if next > DEPENDENCY_PACK_CACHE_BYTES {
                break;
            }
        }
        Ok((page, covered, members))
    }
}
