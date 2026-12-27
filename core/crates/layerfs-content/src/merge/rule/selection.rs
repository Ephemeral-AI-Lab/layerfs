//! A unit constrains names in the result, never a rewritten input.
//! The ordinary serial walk supplies provisional placements outside units.
//! Resolve shared values, then stream both original deltas through those
//! placements into one filesystem update. No intermediate roots are saved.

use super::inputs::{Entries, Inputs};
use super::units::{changed, is_directory, UnitReport, Units};
use crate::compare::tree::{same_value, EntryFacts};
use crate::error::{ContentError, ContentResult};
use crate::filesystem::tree::attribute::AttributeReadWork;
use crate::filesystem::FilesystemRootId;
use crate::merge::decide::entries::{split, BASE, OURS, THEIRS};
use crate::merge::plan::spill::{pair, single, Spill};
use crate::merge::serial::walk::Ctx;
use crate::merge::{Conflict, ConflictKind, Side};
use crate::object::inode_leaf::InodeKind;

// One record per affected identity in the same bounded backing as the plan.
pub(super) const PICK: u32 = 0x4D47_001B;
pub(super) const PLACE: u32 = 0x4D47_001C;
const LINKS: u32 = 0x4D47_001D;
const BLOCK: u32 = 0x4D47_001E;
const LOST_NAMES: u32 = 0x4D47_001F;

pub(crate) struct Selection<'a> {
    pub(crate) units: &'a Units,
    reports: &'a mut [UnitReport],
    pub(crate) winners: Vec<Option<usize>>,
}

pub(super) fn invalid() -> ContentError {
    ContentError::InvalidRecord("merge unit selection")
}
pub(super) fn conflict(path: &str, kind: ConflictKind) -> Conflict {
    Conflict {
        path: path.to_owned(),
        kind,
        hunks: Vec::new(),
    }
}

impl<'a> Selection<'a> {
    pub(crate) fn new(units: &'a Units, reports: &'a mut [UnitReport]) -> ContentResult<Self> {
        if reports.windows(2).any(|w| w[0].unit >= w[1].unit)
            || reports.last().is_some_and(|r| r.unit >= units.len())
        {
            return Err(invalid());
        }
        let mut winners = vec![None; units.len()];
        for r in reports.iter() {
            winners[r.unit] = Some(if r.kept == Side::Ours { OURS } else { THEIRS });
        }
        Ok(Self {
            units,
            reports,
            winners,
        })
    }

    pub(super) fn winner(&self, path: &str) -> Option<usize> {
        self.units.unit_of(path).and_then(|i| self.winners[i])
    }

    // A name controls its binding. A selected file controls its value at
    // every surviving link. An absent name by itself imposes no value.
    pub(super) fn collect(&self, ctx: &mut Ctx<'_, '_>, inputs: &Inputs<'_>) -> ContentResult<()> {
        let spill = ctx.spill;
        inputs.walk(|path, entries| {
            let Some(won) = self.winner(path) else {
                return Ok(());
            };
            let lost = OURS + THEIRS - won;
            if let Some(e) = entries[lost].filter(|e| {
                e.value.kind != InodeKind::Directory
                    && entries[won].is_none_or(|w| w.serial != e.serial)
            }) {
                adjust(spill, LOST_NAMES, lost, e.serial, 1)?;
            }
            let before = entries[BASE].map(|e| e.serial);
            let after = entries[lost].map(|e| e.serial);
            if before != after {
                for (entry, delta) in [(entries[BASE], 1), (entries[lost], -1)] {
                    if let Some(e) = entry.filter(|e| e.value.kind != InodeKind::Directory) {
                        adjust(spill, LINKS, lost, e.serial, delta)?;
                    }
                }
            }
            let Some(e) = entries[won] else { return Ok(()) };
            let key = single(e.serial);
            let dir = is_directory(Some(e));
            let kind = if dir { PLACE } else { PICK };
            let old = spill.get(kind, key)?;
            let mut incompatible = false;
            let mut first = path;
            if let Some(bytes) = &old {
                let (side, name) = choice(bytes)?;
                first = first.min(name);
                if dir {
                    incompatible = name != path;
                } else if side != won {
                    let value = ctx.resolver.value(side, e.serial)?.ok_or_else(invalid)?;
                    incompatible = changed(
                        ctx.reader,
                        Some(e),
                        Some(EntryFacts { value, ..e }),
                        &mut AttributeReadWork::default(),
                    )?;
                }
            }
            if incompatible && spill.get(BLOCK, key)?.is_none() {
                spill.insert(BLOCK, key, vec![])?;
            }
            let mut data = vec![won as u8];
            data.extend_from_slice(first.as_bytes());
            match old {
                None => spill.insert(kind, key, data)?,
                Some(o) if o != data => spill.replace(kind, key, o, data)?,
                _ => {}
            }
            Ok(())
        })?;
        crate::merge::serial::places::each_key(spill, BLOCK, |key| {
            let (record, kind) = match spill.get(PICK, key)? {
                Some(v) => (v, ConflictKind::Content),
                None => (
                    spill.get(PLACE, key)?.ok_or_else(invalid)?,
                    ConflictKind::Type,
                ),
            };
            ctx.decider
                .conflicts
                .push(conflict(choice(&record)?.1, kind));
            Ok(())
        })
    }

    pub(super) fn count_link(
        &mut self,
        ctx: &Ctx<'_, '_>,
        path: &str,
        entries: Entries,
        won: usize,
    ) -> ContentResult<()> {
        let Some(b) = entries[BASE].filter(|e| e.value.kind != InodeKind::Directory) else {
            return Ok(());
        };
        if entries[won].is_none_or(|e| e.serial != b.serial) {
            return Ok(());
        }
        let lost = OURS + THEIRS - won;
        let here = entries[lost].filter(|s| s.serial == b.serial);
        let cross = if let Some(e) = here {
            e.value.namespace_ref_count > 1 && !same_value(&e.value, &b.value)
        } else if let Some(value) = ctx.resolver.value(lost, b.serial)? {
            let key = pair(lost as u64, b.serial);
            let delta = link_delta(ctx.spill.get(LINKS, key)?.as_deref())?;
            i128::from(value.namespace_ref_count) + i128::from(delta)
                > i128::from(b.value.namespace_ref_count)
        } else {
            false
        };
        if cross {
            let unit = self.units.unit_of(path).ok_or_else(invalid)?;
            let idx = self
                .reports
                .binary_search_by_key(&unit, |r| r.unit)
                .map_err(|_| invalid())?;
            self.reports[idx].cross_links += 1;
        }
        Ok(())
    }

    // If the only source of an edit is a discarded name, it cannot
    // reappear via a move. A retained hard link still supplies the edit.
    pub(super) fn resolve_value(&self, ctx: &Ctx<'_, '_>, e: &mut EntryFacts) -> ContentResult<()> {
        if is_directory(Some(*e)) {
            return Ok(());
        }
        if let Some(record) = ctx.spill.get(PICK, single(e.serial))? {
            e.value = ctx
                .resolver
                .value(choice(&record)?.0, e.serial)?
                .ok_or_else(invalid)?;
            return Ok(());
        }
        for side in [OURS, THEIRS] {
            let Some(bytes) = ctx.spill.get(LOST_NAMES, pair(side as u64, e.serial))? else {
                continue;
            };
            let count = link_delta(Some(&bytes))?;
            let value = ctx.resolver.value(side, e.serial)?.ok_or_else(invalid)?;
            if count as u64 == value.namespace_ref_count {
                if let Some(other) = ctx.resolver.value(OURS + THEIRS - side, e.serial)? {
                    e.value = other;
                }
            }
        }
        Ok(())
    }

    // An edit outside all decided groups follows a single-link file to its
    // only new location. It cannot silently lose to a decision at that name.
    pub(super) fn check_moved_edit(
        &self,
        ctx: &mut Ctx<'_, '_>,
        entries: Entries,
    ) -> ContentResult<()> {
        let Some(b) = entries[BASE]
            .filter(|b| b.value.kind != InodeKind::Directory && b.value.namespace_ref_count == 1)
        else {
            return Ok(());
        };
        let Some(record) = ctx.spill.get(PICK, single(b.serial))? else {
            return Ok(());
        };
        let (won, name) = choice(&record)?;
        let other = OURS + THEIRS - won;
        if entries[won].is_some_and(|e| e.serial == b.serial) {
            return Ok(());
        }
        let Some(e) =
            entries[other].filter(|e| e.serial == b.serial && e.value.namespace_ref_count == 1)
        else {
            return Ok(());
        };
        let mut work = AttributeReadWork::default();
        let picked = ctx.resolver.value(won, b.serial)?.ok_or_else(invalid)?;
        if picked.namespace_ref_count == 1
            && changed(ctx.reader, Some(b), Some(e), &mut work)?
            && changed(
                ctx.reader,
                Some(e),
                Some(EntryFacts { value: picked, ..e }),
                &mut work,
            )?
        {
            ctx.decider
                .conflicts
                .push(conflict(name, ConflictKind::Content));
        }
        Ok(())
    }

    pub(super) fn ordinary(&self, ctx: &mut Ctx<'_, '_>, path: &str) -> ContentResult<bool> {
        let mut p = path;
        while p != "/" {
            if self.winner(p).is_some() {
                return Ok(false);
            }
            p = split(p).0;
        }
        for side in [OURS, THEIRS, BASE] {
            if let Some(e) = ctx.resolver.entry(side, path)? {
                if ctx.spill.get(PICK, single(e.serial))?.is_some() {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }
}

pub(super) fn choice(bytes: &[u8]) -> ContentResult<(usize, &str)> {
    let (&side, path) = bytes.split_first().ok_or_else(invalid)?;
    if ![OURS, THEIRS].contains(&usize::from(side)) {
        return Err(invalid());
    }
    Ok((
        usize::from(side),
        std::str::from_utf8(path).map_err(|_| invalid())?,
    ))
}
fn adjust(spill: &Spill<'_>, kind: u32, side: usize, serial: u64, delta: i64) -> ContentResult<()> {
    let key = pair(side as u64, serial);
    let old = spill.get(kind, key)?;
    let bytes = (link_delta(old.as_deref())? + delta).to_be_bytes().to_vec();
    match old {
        None => spill.insert(kind, key, bytes),
        Some(o) => spill.replace(kind, key, o, bytes),
    }
}

fn link_delta(bytes: Option<&[u8]>) -> ContentResult<i64> {
    bytes
        .map(|b| b.try_into().map(i64::from_be_bytes).map_err(|_| invalid()))
        .unwrap_or(Ok(0))
}

// Compare against the selected original, independently of the binding
// plan. This catches both lost names and unexpected additions. Synthesized
// ancestors may be absent there. File identities, metadata and bytes must
// still agree before destination-relative timestamps are assigned.
impl Selection<'_> {
    pub(super) fn verify(&self, ctx: &Ctx<'_, '_>, root: FilesystemRootId) -> ContentResult<()> {
        use crate::compare::changes::{ChangeWalk, Plan};
        use crate::compare::tree::TreeTable;
        let result = TreeTable::open(ctx.reader, root)?;
        for side in [OURS, THEIRS] {
            if !self.winners.contains(&Some(side)) || ctx.resolver.roots[side] == root {
                continue;
            }
            let input = &ctx.resolver.trees[side];
            let plan = match ctx.hints {
                Some(h) => Plan::together(ctx.reader, h, input, &result)?,
                None => None,
            };
            let mut walk = match &plan {
                Some(p) => ChangeWalk::planned(ctx.reader, input, &result, p, None)?,
                None => ChangeWalk::full(ctx.reader, input, &result, None)?,
            };
            let mut work = AttributeReadWork::default();
            while let Some(pair) = walk.next_pair()? {
                let (path, expected, actual) = &pair;
                if self.winner(path) == Some(side) && !(expected.is_none() && is_directory(*actual))
                {
                    let rebound = !is_directory(*expected)
                        && expected.map(|e| e.serial) != actual.map(|e| e.serial);
                    if rebound || changed(ctx.reader, *expected, *actual, &mut work)? {
                        return Err(ContentError::InvalidRecord(
                            "merge unit result disagrees with selected entry",
                        ));
                    }
                }
                if is_directory(*expected) || is_directory(*actual) {
                    walk.enter(&pair)?;
                }
            }
        }
        Ok(())
    }
}
