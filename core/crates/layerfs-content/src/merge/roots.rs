//! The merge entry point: the merge by serial ([`super::serial`]) and its
//! merged root.

use layerfs_telemetry::timer::{Active, TimingScope};

use super::plan::spill::{Resident, Spill};
use super::{
    decide::entries, plan::build, serial::walk, LoadedRules, MergeInput, MergeOutcome, RuleFile,
    Rules, RulesFrom, Side,
};
use crate::compare::DifferenceWork;
use crate::error::{ContentError, ContentResult};
use crate::filesystem::FilesystemObjects;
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
pub fn merge_roots(
    reader: &dyn AuthenticatedObjects,
    consumer: &mut dyn FinalizedConsumer,
    input: &MergeInput<'_>,
    fresh: &mut dyn FnMut() -> ContentResult<u64>,
    records: Option<&mut dyn IndexedConstructionBacking>,
    timing: &TimingScope<'_, Active>,
) -> ContentResult<MergeOutcome> {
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
    };
    if input.ours == input.base || input.ours == input.theirs {
        return Ok(outcome);
    }
    if input.theirs == input.base {
        outcome.root = input.ours;
        return Ok(outcome);
    }
    let mut resolver = entries::Resolver::new(reader, [input.base, input.ours, input.theirs])?;
    if resolver.trees[entries::OURS].root.scope() != resolver.trees[entries::THEIRS].root.scope() {
        return Err(ContentError::InvalidRecord("merge scope"));
    }
    let (from, into) = match input.decide_from {
        Side::Ours => (entries::OURS, entries::THEIRS),
        Side::Theirs => (entries::THEIRS, entries::OURS),
    };
    let mut resident = Resident::default();
    let spill = Spill::new(match records {
        Some(records) => records,
        None => &mut resident,
    });
    let rules_side = match input.rules_from {
        RulesFrom::Ours => entries::OURS,
        RulesFrom::Theirs => entries::THEIRS,
    };
    let mut decider = entries::Decider {
        labels: input.labels,
        rules: &Rules::default(),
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
            &decider,
            reader,
        )?),
    };
    decider.rules = match &loaded {
        Some(loaded) => &loaded.rules,
        None => &input.reuse_rules.expect("reuse checked").rules,
    };
    let mut objects = FilesystemObjects::new_with_accepted(reader, consumer, reader);
    let mut ctx = walk::Ctx {
        reader,
        resolver,
        from,
        into,
        spill: &spill,
        decider,
        hints: input.hints,
        naming: Default::default(),
        hinted: true,
        work: DifferenceWork::default(),
        plan: build::Plan::new(&spill),
        writer: build::Writer {
            policy: input.policy,
            capacities: input.capacities,
            fresh,
            timing,
        },
        objects: &mut objects,
        paths: Default::default(),
        decided: 0,
        bound: input.bound,
    };
    ctx.run(timing)?;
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
    decider.conflicts.sort_by(|x, y| x.path.cmp(&y.path));
    decider.lww.sort_by(|x, y| x.path.cmp(&y.path));
    outcome.conflicts = decider.conflicts;
    outcome.lww = decider.lww;
    decider.verdicts.sort_unstable();
    decider.verdicts.dedup();
    outcome.verdicts = decider.verdicts;
    outcome.decided = decided;
    outcome.work = work;
    outcome.naming = naming;
    outcome.hinted = hinted && input.hints.is_some();
    outcome.rules = loaded;
    Ok(outcome)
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
