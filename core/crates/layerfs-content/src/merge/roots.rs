//! The merge entry point: the merge by serial ([`super::serial`]) and its
//! merged root.

use layerfs_telemetry::timer::{Active, TimingScope};

use super::pages::MergePages;
use super::plan::spill::{Resident, Spill};
use super::{
    decide::entries,
    plan::build,
    serial::{settle, walk},
    ConflictKind, LoadedRules, MergeInput, MergeOutcome, RuleFile, Rules, RulesFrom, Side,
    WalkSide,
};
use crate::compare::pages::LeafProbe;
use crate::compare::DifferenceWork;
use crate::error::{ContentError, ContentResult};
use crate::filesystem::tree::pages::format::CompactInodes;
use crate::filesystem::{FilesystemObjects, FilesystemRootId};
use crate::object::{AuthenticatedObjects, FinalizedConsumer};
use crate::IndexedConstructionBacking;

/// Merges ours into theirs against the base.
///
/// Merged and marker files are constructed into `consumer`, followed by the
/// merged root's own objects; `reader` must read what `consumer` accepted.
/// `fresh` returns one never-exposed serial of the roots' scope each call.
/// `records` holds the merge's working state: its decisions, corrections,
/// plan and the update's validation and reference state (#355). The caller owns their
/// scope and releases it after this call returns. Without records the same
/// state is kept in memory; a caller passes none only with a `bound`.
///
/// A merge walking theirs that meets a case only a walk of ours decides as
/// today stops there and walks ours instead, before building anything, in
/// records of its own kinds; the first walk's records stay in the caller's
/// scope until its release, and its work counts in the outcome. Those cases:
/// a serial one side deleted and the other changed or bound elsewhere, a
/// folder theirs moved, and a folder or a written file at a name both sides
/// rebound. The bounded lane never does: it walks theirs to the end.
/// [`WalkSide::Smaller`] with a bound is refused: the probe is not bounded.
pub fn merge_roots(
    reader: &dyn AuthenticatedObjects,
    consumer: &mut dyn FinalizedConsumer,
    input: &MergeInput<'_>,
    fresh: &mut dyn FnMut() -> ContentResult<u64>,
    records: Option<&mut dyn IndexedConstructionBacking>,
    timing: &TimingScope<'_, Active>,
) -> ContentResult<MergeOutcome> {
    if input.decide_from == WalkSide::Smaller && input.bound.is_some() {
        return Err(ContentError::InvalidRecord(
            "merge bound with a probed side",
        ));
    }
    let mut outcome = MergeOutcome {
        root: input.theirs,
        conflicts: Vec::new(),
        lww: Vec::new(),
        rules: None,
        verdicts: Vec::new(),
        decided: 0,
        work: DifferenceWork::default(),
        hinted: false,
        naming: Default::default(),
        walked: Side::Ours,
    };
    if input.ours == input.base || input.ours == input.theirs {
        // The caller goes on with the rules it holds: they must be theirs'.
        if let Some(reuse) = input.reuse_rules.filter(|_| input.ours != input.theirs) {
            let mut resolver = entries::Resolver::new(reader, [input.theirs; 3])?;
            if !reuse.reusable(&mut resolver, entries::THEIRS)? {
                outcome.rules = Some(LoadedRules::read(reader, input.theirs, timing)?);
            }
        }
        return Ok(outcome);
    }
    if input.theirs == input.base {
        outcome.root = input.ours;
        return Ok(outcome);
    }
    let pages = MergePages::new(reader);
    let reader: &dyn AuthenticatedObjects = &pages;
    let mut resolver = entries::Resolver::new(reader, [input.base, input.ours, input.theirs])?;
    if resolver.trees[entries::OURS].root.scope() != resolver.trees[entries::THEIRS].root.scope() {
        return Err(ContentError::InvalidRecord("merge scope"));
    }
    let rules_side = match input.rules_from {
        RulesFrom::Ours => entries::OURS,
        RulesFrom::Theirs => entries::THEIRS,
    };
    // A previous merge's rules are reused when every file their load read
    // has the same identity on this merge's rules side; one mismatch, an
    // added or a removed rule file included, loads again. A reuse borrows:
    // the lane's hold must not grow with the rule count (#341).
    let loaded = match input.reuse_rules {
        Some(reuse) if reuse.reusable(&mut resolver, rules_side)? => None,
        _ => Some(LoadedRules::load(
            &mut resolver,
            rules_side,
            &decider(input, &Rules::default(), timing),
            reader,
        )?),
    };
    let rules = match &loaded {
        Some(loaded) => &loaded.rules,
        None => &input.reuse_rules.expect("reuse checked").rules,
    };
    let mut resident = Resident::default();
    let records: &mut dyn IndexedConstructionBacking = match records {
        Some(records) => records,
        None => &mut resident,
    };
    let mut walk = Walk {
        reader,
        consumer,
        input,
        fresh,
        records,
        rules,
        timing,
    };
    let mut probe = DifferenceWork::default();
    let side = match input.decide_from {
        WalkSide::Ours => Side::Ours,
        WalkSide::Theirs => Side::Theirs,
        WalkSide::Smaller => {
            let table = |side: usize| resolver.trees[side].table.root;
            let tables = [entries::BASE, entries::OURS, entries::THEIRS].map(table);
            smaller_side(reader, tables, &mut probe)?
        }
    };
    outcome.walked = side;
    if !walk.side(resolver, side, 0, &mut outcome)? {
        let resolver = entries::Resolver::new(reader, [input.base, input.ours, input.theirs])?;
        if !walk.side(resolver, Side::Ours, 1, &mut outcome)? {
            return Err(ContentError::InvalidRecord("merge walk of ours"));
        }
        outcome.walked = Side::Ours;
    }
    outcome.work.add(probe);
    outcome.rules = loaded;
    Ok(outcome)
}

/// Steps each side's probe takes per turn.
const PROBE_STEPS: u64 = 256;

/// The side whose inode table differs less from the base's
/// ([`WalkSide::Smaller`]): the two probes ([`LeafProbe`]) take turns of
/// [`PROBE_STEPS`], so the larger side is probed about as far as the smaller
/// one. The first to end is the smaller; both ending in one turn, the one
/// with fewer differing leaves, ours on a tie.
fn smaller_side(
    reader: &dyn AuthenticatedObjects,
    [base, ours, theirs]: [crate::object::ObjectId; 3],
    work: &mut DifferenceWork,
) -> ContentResult<Side> {
    let mut left = LeafProbe::<CompactInodes>::new(base, ours);
    let mut right = LeafProbe::<CompactInodes>::new(base, theirs);
    loop {
        let ours_ended = left.run(reader, PROBE_STEPS, work)?;
        let theirs_ended = right.run(reader, PROBE_STEPS, work)?;
        match (ours_ended, theirs_ended) {
            (true, true) if right.leaves < left.leaves => return Ok(Side::Theirs),
            (true, _) => return Ok(Side::Ours),
            (false, true) => return Ok(Side::Theirs),
            (false, false) => {}
        }
    }
}

/// Adds a conflict entry for every hard-linked path pointing to a conflicted
/// inode in the merged root, so callers and marker checks see all paths that
/// received conflict markers.
fn expand_hardlink_conflicts(
    reader: &dyn AuthenticatedObjects,
    root: FilesystemRootId,
    conflicts: &mut Vec<super::Conflict>,
) -> ContentResult<()> {
    if conflicts.is_empty() {
        return Ok(());
    }
    let mut resolver = entries::Resolver::new(reader, [root; 3])?;
    let mut wanted = std::collections::BTreeMap::new();
    let mut by_serial: std::collections::BTreeMap<u64, Vec<usize>> =
        std::collections::BTreeMap::new();
    for (idx, conflict) in conflicts.iter().enumerate() {
        let Some(entry) = resolver.entry(0, &conflict.path)? else {
            continue;
        };
        if entry.value.kind != crate::object::inode_leaf::InodeKind::Directory
            && entry.value.namespace_ref_count > 1
        {
            wanted.insert(entry.serial, entry.value.namespace_ref_count);
            by_serial.entry(entry.serial).or_default().push(idx);
        }
    }
    if wanted.is_empty() {
        return Ok(());
    }
    let (located, _) =
        crate::compare::tree::locate_all(reader, &resolver.trees[0], &wanted, usize::MAX)?;
    let mut seen: std::collections::BTreeSet<(String, ConflictKind)> =
        conflicts.iter().map(|c| (c.path.clone(), c.kind)).collect();
    let mut extra = Vec::new();
    for (serial, indices) in by_serial {
        let Some(paths) = located.get(&serial) else {
            continue;
        };
        for idx in indices {
            let base = &conflicts[idx];
            for path in paths {
                if seen.insert((path.clone(), base.kind)) {
                    let mut dup = base.clone();
                    dup.path = path.clone();
                    extra.push(dup);
                }
            }
        }
    }
    conflicts.extend(extra);
    Ok(())
}

/// The decider of one walk.
fn decider<'a>(
    input: &MergeInput<'a>,
    rules: &'a Rules,
    timing: &'a TimingScope<'a, Active>,
) -> entries::Decider<'a> {
    entries::Decider {
        labels: input.labels,
        rules,
        timing,
        conflicts: Vec::new(),
        lww: Vec::new(),
        verdicts: Vec::new(),
        // A bounded merge is the lane's (#355): its hold must not grow with
        // a file's size, so larger files are compared by root there (F-073).
        compared: match input.bound {
            Some(_) => crate::compare::MAXIMUM_TEXT_BYTES,
            None => u64::MAX,
        },
        lane: input.bound.is_some(),
    }
}

/// What every walk of one merge shares.
struct Walk<'w, 'a> {
    reader: &'w dyn AuthenticatedObjects,
    consumer: &'w mut dyn FinalizedConsumer,
    input: &'w MergeInput<'a>,
    fresh: &'w mut dyn FnMut() -> ContentResult<u64>,
    records: &'w mut dyn IndexedConstructionBacking,
    rules: &'w Rules,
    timing: &'w TimingScope<'w, Active>,
}

impl Walk<'_, '_> {
    /// Walks `side`'s changes and builds the merged root into `outcome`;
    /// false, with nothing built, when the merge must walk ours instead.
    fn side(
        &mut self,
        resolver: entries::Resolver<'_>,
        side: Side,
        attempt: u32,
        outcome: &mut MergeOutcome,
    ) -> ContentResult<bool> {
        let (from, into) = match side {
            Side::Ours => (entries::OURS, entries::THEIRS),
            Side::Theirs => (entries::THEIRS, entries::OURS),
        };
        let (reader, input, timing) = (self.reader, self.input, self.timing);
        let spill = Spill::attempt(&mut *self.records, attempt);
        let mut objects = FilesystemObjects::new_with_accepted(reader, &mut *self.consumer, reader);
        let mut ctx = walk::Ctx {
            reader,
            resolver,
            from,
            into,
            spill: &spill,
            decider: decider(input, self.rules, timing),
            hints: input.hints,
            naming: Default::default(),
            hinted: true,
            work: DifferenceWork::default(),
            plan: build::Plan::new(&spill),
            writer: build::Writer {
                policy: input.policy,
                capacities: input.capacities,
                fresh: &mut *self.fresh,
                timing,
            },
            objects: &mut objects,
            paths: Default::default(),
            decided: 0,
            times: 0,
            bound: input.bound,
            rerun: false,
            settling: settle::Settling::new(&spill),
        };
        if !ctx.run(timing)? {
            // The stopped walk's work is part of the merge's.
            outcome.decided += ctx.decided;
            outcome.work.add(std::mem::take(&mut ctx.work));
            outcome.naming.add(&ctx.naming);
            return Ok(false);
        }
        let walk::Ctx {
            resolver,
            mut decider,
            plan,
            writer,
            objects,
            naming,
            hinted,
            work,
            decided,
            ..
        } = ctx;
        outcome.root = build::finish(
            objects,
            resolver.roots[into],
            resolver.trees[into],
            plan,
            writer.timing,
        )?;
        expand_hardlink_conflicts(reader, outcome.root, &mut decider.conflicts)?;
        // Path, then kind with the metadata conflicts last, then hunks:
        // several conflicts at one path keep one order whichever side the
        // merge walks, and today's (the content decision, then the metadata
        // merge).
        let metadata = |kind| matches!(kind, ConflictKind::Mode | ConflictKind::Attribute);
        let order = |c: &super::Conflict| (metadata(c.kind), c.kind);
        decider
            .conflicts
            .sort_by(|x, y| (&x.path, order(x), &x.hunks).cmp(&(&y.path, order(y), &y.hunks)));
        decider
            .conflicts
            .dedup_by(|y, x| (&x.path, x.kind, &x.hunks) == (&y.path, y.kind, &y.hunks));
        decider.lww.sort_by(|x, y| {
            (&x.path, &x.rule, x.kept_ours, x.deleted).cmp(&(
                &y.path,
                &y.rule,
                y.kept_ours,
                y.deleted,
            ))
        });
        // A name and the file that was at it can both be given to one side.
        decider.lww.dedup();
        outcome.conflicts = decider.conflicts;
        outcome.lww = decider.lww;
        decider.verdicts.sort_unstable();
        decider.verdicts.dedup();
        outcome.verdicts = decider.verdicts;
        outcome.decided += decided;
        outcome.work.add(work);
        outcome.naming.add(&naming);
        outcome.hinted = hinted && input.hints.is_some();
        Ok(true)
    }
}

impl LoadedRules {
    /// Loads `/.lww` and its includes from `side`'s tree, recording every
    /// path the load resolved with the entry's identity, in read order.
    fn load(
        resolver: &mut entries::Resolver<'_>,
        side: usize,
        decider: &entries::Decider<'_>,
        reader: &dyn AuthenticatedObjects,
    ) -> ContentResult<Self> {
        let mut files = Vec::new();
        let rules = Rules::load(&mut |path| {
            let entry = resolver.entry(side, path)?;
            files.push(RuleFile {
                path: path.to_owned(),
                entry: entry.map(|entry| (entry.value.kind, entry.value.content_root)),
            });
            decider.text(reader, entry)
        })?;
        Ok(Self { rules, files })
    }

    /// The rules `root` holds, for a merge that needed none to decide.
    pub(super) fn read(
        reader: &dyn AuthenticatedObjects,
        root: FilesystemRootId,
        timing: &TimingScope<'_, Active>,
    ) -> ContentResult<Self> {
        let mut resolver = entries::Resolver::new(reader, [root; 3])?;
        let decider = entries::Decider {
            labels: [""; 2],
            rules: &Rules::default(),
            timing,
            conflicts: Vec::new(),
            lww: Vec::new(),
            verdicts: Vec::new(),
            compared: 0,
            lane: false,
        };
        Self::load(&mut resolver, entries::THEIRS, &decider, reader)
    }

    /// True when every path this load resolved carries the same identity
    /// on `side`: the identity fixes the bytes, so loading there would
    /// read the same files again.
    fn reusable(&self, resolver: &mut entries::Resolver<'_>, side: usize) -> ContentResult<bool> {
        for file in &self.files {
            let entry = resolver.entry(side, &file.path)?;
            if entry.map(|entry| (entry.value.kind, entry.value.content_root)) != file.entry {
                return Ok(false);
            }
        }
        Ok(true)
    }
}
