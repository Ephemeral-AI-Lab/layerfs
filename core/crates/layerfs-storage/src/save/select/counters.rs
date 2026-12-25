//! Selection observations shared by codecs and the bounded save owner.
use std::time::Instant;
/// Codec and candidate selection measurements; nested spans are inclusive.
#[derive(Clone, Copy, Debug, Default)]
pub struct SaveProfile {
    /// FULL encoding wall.
    pub full_ns: u64,
    /// Delta trials wall.
    pub delta_ns: u64,
    /// Group codec/framing wall, including pooled value-group compression.
    pub group_ns: u64,
    /// Non-chunk records selected; one stored again FULL counts twice.
    pub stored_records: u64,
    /// Dependency selection work.
    pub resolve: ResolveProfile,
    /// Codec probe work.
    pub diag: DiagnosticProfile,
    /// Work of other threads during this Save; its times overlap the
    /// Save thread's and are never added to them.
    pub off_thread: OffThreadProfile,
    /// Where this Save's locates went and what its own bookkeeping did.
    pub index: IndexProfile,
}
/// Off-thread worker and publication-peer wall sums for one Save.
///
/// Worker `encode_ns` and peer `publish_ns` are summed across background
/// threads and may overlap Save-thread wall times; never add them to
/// Save-thread stage walls.
#[derive(Clone, Copy, Debug, Default)]
pub struct OffThreadProfile {
    /// Summed worker wall of the FULL records and the chunk trials
    /// admission took.
    pub encode_ns: u64,
    /// Save-thread wall across `shared.take(id)` when a worker record is
    /// taken (subset of `full_ns`; includes immediate takes).
    pub wait_ns: u64,
    /// Summed publication-peer call wall of `publish_captured_after` (excludes thread spawn/join).
    pub publish_ns: u64,
    /// Publications acknowledged from a publication peer.
    pub published: u64,
}
impl OffThreadProfile {
    fn add(&mut self, other: Self) {
        self.encode_ns = self.encode_ns.saturating_add(other.encode_ns);
        self.wait_ns = self.wait_ns.saturating_add(other.wait_ns);
        self.publish_ns = self.publish_ns.saturating_add(other.publish_ns);
        self.published = self.published.saturating_add(other.published);
    }
}
/// One locate call site's statements and the ids they sent.
#[derive(Clone, Copy, Debug, Default)]
pub struct SiteLocates {
    /// Locate statements sent from the site.
    pub statements: u64,
    /// Ids those statements asked for.
    pub ids: u64,
}
/// Locates by call site (#414): the statements a Save sent, attributed to
/// the step that asked. A call outside every marked step counts as `other`.
#[derive(Clone, Copy, Debug, Default)]
pub struct LocateSites {
    /// A wave slice's membership demand.
    pub membership: SiteLocates,
    /// Held objects and their bases, located before readmission.
    pub readmit: SiteLocates,
    /// Admission's exact-reuse check of an object.
    pub admission: SiteLocates,
    /// A new object's reference existence checks.
    pub reference: SiteLocates,
    /// A similarity-ring proposal.
    pub proposal: SiteLocates,
    /// Representation selection's walks.
    pub selection: SiteLocates,
    /// Registration: external references and signature checks.
    pub register: SiteLocates,
    /// The winners of lost registrations.
    pub lost: SiteLocates,
    /// The Save's own reads (`read_inner`, `prelocate`).
    pub read: SiteLocates,
    /// The one fill of the ring's earlier-Save entries.
    pub ring: SiteLocates,
    /// Anything else.
    pub other: SiteLocates,
}
/// Which [`LocateSites`] field a locate counts in.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum LocateSite {
    Membership,
    Readmit,
    Admission,
    Reference,
    Proposal,
    Selection,
    Register,
    Lost,
    Read,
    Ring,
    #[default]
    Other,
}
impl LocateSites {
    pub(crate) fn note(&mut self, site: LocateSite, ids: usize) {
        let row = match site {
            LocateSite::Membership => &mut self.membership,
            LocateSite::Readmit => &mut self.readmit,
            LocateSite::Admission => &mut self.admission,
            LocateSite::Reference => &mut self.reference,
            LocateSite::Proposal => &mut self.proposal,
            LocateSite::Selection => &mut self.selection,
            LocateSite::Register => &mut self.register,
            LocateSite::Lost => &mut self.lost,
            LocateSite::Read => &mut self.read,
            LocateSite::Ring => &mut self.ring,
            LocateSite::Other => &mut self.other,
        };
        row.statements += 1;
        row.ids += ids as u64;
    }
    fn rows(&mut self) -> [&mut SiteLocates; 11] {
        [
            &mut self.membership,
            &mut self.readmit,
            &mut self.admission,
            &mut self.reference,
            &mut self.proposal,
            &mut self.selection,
            &mut self.register,
            &mut self.lost,
            &mut self.read,
            &mut self.ring,
            &mut self.other,
        ]
    }
    /// These counts less `earlier`'s, a snapshot of the same handle.
    pub(crate) fn since(mut self, mut earlier: Self) -> Self {
        for (row, old) in self.rows().into_iter().zip(earlier.rows()) {
            row.statements -= old.statements;
            row.ids -= old.ids;
        }
        self
    }
    pub(crate) fn add(&mut self, mut other: Self) {
        for (row, more) in self.rows().into_iter().zip(other.rows()) {
            row.statements += more.statements;
            row.ids += more.ids;
        }
    }
}
/// Store calls a handle waited on, by kind: calls and wall ns (#414).
#[derive(Clone, Copy, Debug, Default)]
pub struct PortWaits {
    /// Locate statements (`locate_chains*`).
    pub locates: u64,
    /// Their wall, in nanoseconds.
    pub locate_ns: u64,
    /// Whole and scoped pack reads (`read_packs`, `read_scoped_pack`).
    pub pack_reads: u64,
    /// Their wall, in nanoseconds.
    pub pack_read_ns: u64,
    /// Group reads (`read_groups*`).
    pub group_reads: u64,
    /// Their wall, in nanoseconds.
    pub group_read_ns: u64,
}
/// Which [`PortWaits`] pair a call counts in.
#[derive(Clone, Copy)]
pub(crate) enum PortWait {
    Locate,
    Pack,
    Group,
}
impl PortWaits {
    pub(crate) fn note(&mut self, kind: PortWait, ns: u64) {
        let (calls, wall) = match kind {
            PortWait::Locate => (&mut self.locates, &mut self.locate_ns),
            PortWait::Pack => (&mut self.pack_reads, &mut self.pack_read_ns),
            PortWait::Group => (&mut self.group_reads, &mut self.group_read_ns),
        };
        *calls += 1;
        *wall += ns;
    }
    /// These counts less `earlier`'s, a snapshot of the same handle.
    pub(crate) fn since(self, earlier: Self) -> Self {
        Self {
            locates: self.locates - earlier.locates,
            locate_ns: self.locate_ns - earlier.locate_ns,
            pack_reads: self.pack_reads - earlier.pack_reads,
            pack_read_ns: self.pack_read_ns - earlier.pack_read_ns,
            group_reads: self.group_reads - earlier.group_reads,
            group_read_ns: self.group_read_ns - earlier.group_read_ns,
        }
    }
    fn add(&mut self, other: Self) {
        self.locates += other.locates;
        self.locate_ns += other.locate_ns;
        self.pack_reads += other.pack_reads;
        self.pack_read_ns += other.pack_read_ns;
        self.group_reads += other.group_reads;
        self.group_read_ns += other.group_read_ns;
    }
}
/// A Save's own bookkeeping counts (#414); diagnostics, not timings.
#[derive(Clone, Copy, Debug, Default)]
pub struct IndexProfile {
    /// Locate statements and ids, by call site.
    pub locates: LocateSites,
    /// The Store calls the Save's handle waited on (on the Save thread).
    pub waits: PortWaits,
    /// Records selected on a base in flight, those whose base another writer
    /// stored first, and those stored again FULL for it
    /// (`publish/unsettled.rs`).
    pub unsettled: [u64; 3],
    /// Membership ids this Save held itself (open, queued, sealed or deferred).
    pub membership_own: u64,
    /// Membership ids handed to the locate.
    pub membership_located: u64,
    /// Packer lookups: is an id pending or sealed, its length, which lanes
    /// hold some of a set of ids.
    pub packer_lookups: u64,
    /// Members those lookups compared (an upper bound for set lookups).
    pub packer_steps: u64,
    /// FULL records encode workers prepared for admission.
    pub ahead_by_workers: u64,
    /// FULL records admission claimed and encoded itself.
    pub ahead_by_save: u64,
    /// Chunk delta trials prepared ahead of admission and encoded by a worker.
    pub trials_by_workers: u64,
    /// Those the Save thread encoded itself: it reached them before any
    /// worker, or a worker gave them back undone.
    pub trials_by_save: u64,
    /// Those admission never asked for: work for nothing.
    pub trials_unused: u64,
    /// Those that took the base the trial before them had read.
    pub trial_bases_shared: u64,
    /// Those the losing memo then left out: 0, as only trials it is certain
    /// to want are prepared.
    pub trials_skipped: u64,
    /// Demanded ids the Save's published window answered with no locate.
    pub window_hits: u64,
    /// The most bytes that window allocated (the largest of a Save's).
    pub window_peak_bytes: u64,
    /// Demanded ids the ring locators answered with no locate.
    pub ring_hits: u64,
    /// Ring entries of earlier Saves located by the ring's one fill.
    pub ring_filled: u64,
    /// The most bytes the ring locators allocated.
    pub ring_peak_bytes: u64,
    /// Preparation waves the pending batch's object bound ended (#346).
    pub object_bound_waves: u64,
    /// Waves its byte bound ended; where both bounds held, the object bound
    /// is the one counted.
    pub byte_bound_waves: u64,
    /// Waves that were the batch the Save drained at its finish.
    pub finish_tail_waves: u64,
    /// The packs the Save published and kept for its own reads.
    pub own: OwnPacksProfile,
}
/// A Save's own published packs and its Store pack reads (#414).
#[derive(Clone, Copy, Debug, Default)]
pub struct OwnPacksProfile {
    /// Packs kept in memory, and their bytes.
    pub kept: u64,
    /// Their bytes.
    pub kept_bytes: u64,
    /// Kept packs dropped, least recently used first, past the bound.
    pub dropped: u64,
    /// Of the kept packs, those kept again after a Store read.
    pub kept_again: u64,
    /// Reads a kept pack answered.
    pub hits: u64,
    /// Store pack reads by call site: statements, and packs asked.
    pub sites: LocateSites,
    /// Store reads of packs this Save published, by lane: metadata, chunk,
    /// whole-file, singleton.
    pub own_reads: [u64; 4],
    /// Store reads of packs other Saves published.
    pub other_reads: u64,
    /// Store reads of a pack this Save had already read.
    pub repeats: u64,
    /// Kept-pack hits by age, in packs the Save published since: below 64,
    /// 256, 1,024, 4,096, 16,384, and above.
    pub hit_ages: [u64; 6],
    /// Store reads of the Save's own packs by the same ages.
    pub read_ages: [u64; 6],
    /// The most bytes kept at once.
    pub peak_bytes: u64,
    /// Packs dropped from memory and written to the Save's spill.
    pub spilled: u64,
    /// Their bytes.
    pub spilled_bytes: u64,
    /// Reads the spill answered.
    pub spill_hits: u64,
    /// Their bytes.
    pub spill_read_bytes: u64,
    /// Saves whose spill reached a bound (its bytes or packs, or the
    /// process's bytes) and took no more packs.
    pub spill_over: u64,
    /// Saves that decided not to spill (the folder gone, or too little free
    /// space): they read dropped packs from the Store.
    pub spill_off: u64,
    /// The most bytes the spill held at once.
    pub spill_peak_bytes: u64,
}
impl OwnPacksProfile {
    fn add(&mut self, other: Self) {
        self.kept += other.kept;
        self.kept_bytes += other.kept_bytes;
        self.dropped += other.dropped;
        self.kept_again += other.kept_again;
        self.hits += other.hits;
        self.sites.add(other.sites);
        for (sum, more) in self.own_reads.iter_mut().zip(other.own_reads) {
            *sum += more;
        }
        self.other_reads += other.other_reads;
        self.repeats += other.repeats;
        for (sum, more) in self.hit_ages.iter_mut().zip(other.hit_ages) {
            *sum += more;
        }
        for (sum, more) in self.read_ages.iter_mut().zip(other.read_ages) {
            *sum += more;
        }
        self.peak_bytes = self.peak_bytes.max(other.peak_bytes);
        self.spilled += other.spilled;
        self.spilled_bytes += other.spilled_bytes;
        self.spill_hits += other.spill_hits;
        self.spill_read_bytes += other.spill_read_bytes;
        self.spill_over += other.spill_over;
        self.spill_off += other.spill_off;
        self.spill_peak_bytes = self.spill_peak_bytes.max(other.spill_peak_bytes);
    }
}
impl IndexProfile {
    fn add(&mut self, other: Self) {
        self.locates.add(other.locates);
        self.waits.add(other.waits);
        for (sum, more) in self.unsettled.iter_mut().zip(other.unsettled) {
            *sum += more;
        }
        self.membership_own += other.membership_own;
        self.membership_located += other.membership_located;
        self.packer_lookups += other.packer_lookups;
        self.packer_steps += other.packer_steps;
        self.ahead_by_workers += other.ahead_by_workers;
        self.ahead_by_save += other.ahead_by_save;
        self.trials_by_workers += other.trials_by_workers;
        self.trials_by_save += other.trials_by_save;
        self.trials_unused += other.trials_unused;
        self.trial_bases_shared += other.trial_bases_shared;
        self.trials_skipped += other.trials_skipped;
        self.window_hits += other.window_hits;
        self.window_peak_bytes = self.window_peak_bytes.max(other.window_peak_bytes);
        self.ring_hits += other.ring_hits;
        self.ring_filled += other.ring_filled;
        self.ring_peak_bytes = self.ring_peak_bytes.max(other.ring_peak_bytes);
        self.object_bound_waves += other.object_bound_waves;
        self.byte_bound_waves += other.byte_bound_waves;
        self.finish_tail_waves += other.finish_tail_waves;
        self.own.add(other.own);
    }
}
/// Dependency selection measurements.
#[derive(Clone, Copy, Debug, Default)]
pub struct ResolveProfile {
    /// Cost reconstruction wall.
    pub cost_ns: u64,
    /// Candidate eligibility wall.
    pub eligible_ns: u64,
    /// Candidate acquisition wall.
    pub acquire_ns: u64,
}
/// Codec probe observations.
#[derive(Clone, Copy, Debug, Default)]
pub struct DiagnosticProfile {
    /// Bounded compression probe wall.
    pub probe_ns: u64,
}
impl SaveProfile {
    pub(crate) fn accumulate(&mut self, other: Self) {
        self.full_ns += other.full_ns;
        self.delta_ns += other.delta_ns;
        self.group_ns += other.group_ns;
        self.stored_records += other.stored_records;
        self.resolve.cost_ns += other.resolve.cost_ns;
        self.resolve.eligible_ns += other.resolve.eligible_ns;
        self.resolve.acquire_ns += other.resolve.acquire_ns;
        self.diag.probe_ns += other.diag.probe_ns;
        self.off_thread.add(other.off_thread);
        self.index.add(other.index);
    }

    /// Charges an inclusive elapsed span.
    pub fn charge(slot: &mut u64, start: Instant) {
        *slot = slot.saturating_add(start.elapsed().as_nanos() as u64);
    }
}
/// What the pooled metadata lane actually did for one save operation.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PoolCounters {
    /// Canonical inode leaves admitted.
    pub leaves: u64,
    /// Values that reused an existing ordinal.
    pub reused_values: u64,
    /// Values that received a new ordinal.
    pub new_values: u64,
    /// Value groups written.
    pub groups: u64,
    /// Pooled leaves stored against a direct base.
    pub delta_leaves: u64,
    /// Pooled leaves stored in full.
    pub full_leaves: u64,
    /// Delta trials attempted.
    pub trials: u64,
    /// Candidates refused because the resulting chain would exceed its budget.
    pub work_exceeded: u64,
    /// Candidates refused because their chain already reached the depth cap.
    pub depth_capped: u64,
    /// Bases counted within the cap and read at it or past it, as
    /// `DeltaCounters::counted_short`: not used. Is 0. One over a byte budget
    /// counts in `work_exceeded`, if anywhere.
    pub counted_short: u64,
    /// Leaves stored, by chain depth (FULL is 0).
    pub depths: crate::encoding::delta::select::DepthHistogram,
}
impl PoolCounters {
    /// Adds `other` to these counts.
    pub fn accumulate(&mut self, other: &Self) {
        for (total, value) in [
            (&mut self.leaves, other.leaves),
            (&mut self.reused_values, other.reused_values),
            (&mut self.new_values, other.new_values),
            (&mut self.groups, other.groups),
            (&mut self.delta_leaves, other.delta_leaves),
            (&mut self.full_leaves, other.full_leaves),
            (&mut self.trials, other.trials),
            (&mut self.work_exceeded, other.work_exceeded),
            (&mut self.depth_capped, other.depth_capped),
            (&mut self.counted_short, other.counted_short),
        ] {
            *total = total.saturating_add(value);
        }
        crate::encoding::delta::select::add_depths(&mut self.depths, &other.depths);
    }
}
