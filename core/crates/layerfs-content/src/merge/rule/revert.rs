//! A side with its changes in lost units reverted to the base (#352 F-057).
//!
//! The walk of base against the side restores lost paths to the base and
//! keeps the side's other entries. A new directory in a lost unit survives
//! only as an ancestor of a kept entry. The result is one backed update over the
//! merge plan's records, on the merge's own route ([`super::build`]). A
//! base directory the side lacks is rebuilt from its base listing; one the
//! side moved elsewhere is rebuilt under a fresh serial, so no directory is
//! bound twice. A restored file the side binds elsewhere too keeps one
//! serial with the base's value and is counted as a cross link.

use layerfs_telemetry::timer::{Active, TimingScope};

use super::units::{below, changed, is_directory, values_changed, DirectoryChanges, Units};
use crate::compare::changes::{ChangeWalk, Pair, Plan};
use crate::compare::tree::{same_value, EntryFacts, TreeTable};
use crate::compare::BindingHints;
use crate::error::{ContentError, ContentResult};
use crate::filesystem::name::path::PathName;
use crate::filesystem::tree::attribute::AttributeReadWork;
use crate::filesystem::{FilesystemObjects, FilesystemRootId};
use crate::merge::branch_time::with_time;
use crate::merge::decide::entries::{split, Resolver, BASE};
use crate::merge::plan::build::{self, Writer};
use crate::merge::plan::rows::ChangeWriter;
use crate::merge::plan::spill::{pair, single, Resident, Spill, UNIT_KEEP, UNIT_MOVE};
use crate::merge::serial::walk::built;
use crate::merge::{ConflictKind, Side, UnitChecks};
use crate::object::inode_leaf::InodeValue;
use crate::object::{AuthenticatedObjects, FinalizedConsumer};
use crate::policy::{ConstructionCapacities, ConstructionPolicy};
use crate::IndexedConstructionBacking;

/// The reverted side in the resolver, after the base.
const SIDE: usize = 1;
/// The original opposite side, before either side was reverted.
const PEER: usize = 2;

/// One side to revert.
pub struct RevertInput<'a> {
    /// Common ancestor root.
    pub base: FilesystemRootId,
    /// The side's root.
    pub side: FilesystemRootId,
    /// The request's units.
    pub units: &'a Units,
    /// Per unit, true when this side lost it.
    pub lost: &'a [bool],
    /// Recorded name bindings; without them the whole trees are walked.
    pub hints: Option<&'a dyn BindingHints>,
    /// Construction policy of the reverted root.
    pub policy: ConstructionPolicy,
    /// Construction capacities of the reverted root.
    pub capacities: &'a ConstructionCapacities,
}

/// The opposite side before reversion, with its own unit decisions.
pub struct RevertPeer<'a, 'records> {
    /// Identity of the side being reverted, stable across the two walks.
    pub side: Side,
    /// The same checks for both sides of this merge.
    pub checks: &'a mut UnitChecks<'records>,
    /// Unmodified root of the other side.
    pub root: FilesystemRootId,
    /// From [`crate::merge::classify_units`] on this root and the common base.
    pub directories: DirectoryChanges,
    /// Directory changes on the side being reverted.
    pub local: DirectoryChanges,
    /// Per unit, true when the other side lost it.
    pub lost: &'a [bool],
}

impl RevertPeer<'_, '_> {
    /// Even a side that only won can have deleted a base file whose
    /// replacement must carry a separate child, or moved a directory
    /// whose old path is still required by a separate unit. A moved file
    /// can also need a fresh binding if the peer dropped its old name.
    pub fn may_need_revert(&self, units: &Units) -> bool {
        if self.lost.len() != units.len() {
            return true; // Let the checked entry point report malformed decisions.
        }
        if self.local.unbound_file && self.local.unit_binding && self.directories.unbound_file {
            return self.lost.contains(&true);
        }
        (self.directories.replaced_file || self.local.removed)
            && self
                .lost
                .iter()
                .enumerate()
                .any(|(i, &lost)| lost && units.may_keep_below(i, self.lost))
    }
}

/// The reverted root and, per unit, its cross links.
pub struct Reverted {
    /// The side's root with its lost units as in the base.
    pub root: FilesystemRootId,
    /// Restored paths whose serial the side also binds at another path.
    pub cross_links: Vec<u64>,
}

/// An excluded change needs a place in the ordinary merge. Only a child
/// with its own unit can require rejecting an incompatible parent early.
#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
enum Kept {
    /// The path has no lost ancestor to retain.
    Outside,
    /// A lost ancestor with no retained change seen so far.
    Empty,
    Excluded,
    Unit,
}

/// One directory of the result being written.
struct Frame {
    path: String,
    listing: Listing,
    /// Both sides moved this directory here with the same name bindings.
    common_move: bool,
    /// Whether a surviving change below needs this directory.
    kept: Kept,
    out: ChangeWriter,
}

enum Listing {
    /// A directory outside the lost units, including the root.
    Outside,
    /// A lost directory with its original serial. Defer restoring metadata
    /// until we know whether a retained deletion needs the original time.
    Existing(Option<EntryFacts>),
    /// The directory's listing starts empty.
    Rebuilt,
    /// A moved directory detached from a still-needed original path.
    Split,
    /// The side deleted this directory. Bind only the base names needed
    /// to undo losses below it, and leave it absent if there are none.
    Missing {
        serial: u64,
        value: InodeValue,
        required: bool,
    },
    /// A new directory in a lost unit. Defer its binding until we know
    /// whether any child needs it, including a child whose binding stays put.
    Conditional {
        dir: EntryFacts,
        /// A moved directory must not identify both the old and new paths.
        fresh: Option<u64>,
        /// A base file or symlink to restore if no child survives.
        replaced: Option<(usize, u64)>,
    },
}

impl Listing {
    fn rebuilt(&self) -> bool {
        matches!(
            self,
            Self::Rebuilt
                | Self::Split
                | Self::Missing { .. }
                | Self::Conditional { fresh: Some(_), .. }
        )
    }
}

impl Frame {
    fn bind(
        &mut self,
        spill: &Spill<'_>,
        name: &PathName,
        current: Option<u64>,
        wanted: Option<u64>,
    ) -> ContentResult<()> {
        let current = current.filter(|_| !self.listing.rebuilt());
        if current != wanted {
            self.out.push(spill, name, wanted)?;
        }
        Ok(())
    }
}

/// Reverts the side's changes in its lost units; objects of the new root go
/// to `consumer`, which `reader` must read back. `fresh` returns one
/// never-exposed serial of the roots' scope each call. Without a peer,
/// a directory needed only for its children retains its own metadata.
pub fn revert_units(
    reader: &dyn AuthenticatedObjects,
    consumer: &mut dyn FinalizedConsumer,
    input: &RevertInput<'_>,
    fresh: &mut dyn FnMut() -> ContentResult<u64>,
    records: Option<&mut dyn IndexedConstructionBacking>,
    timing: &TimingScope<'_, Active>,
) -> ContentResult<Reverted> {
    // A directory never conflicts with its own kind.
    let mut local = Resident::default();
    let peer = RevertPeer {
        side: Side::Ours,
        checks: &mut UnitChecks::new(&mut local, 0),
        root: input.side,
        directories: DirectoryChanges::default(),
        local: DirectoryChanges::default(),
        lost: input.lost,
    };
    revert_units_with_peer(reader, consumer, input, peer, fresh, records, timing)
}

/// Like [`revert_units`], using the original opposite root for the winning
/// metadata when a new directory must remain to carry a retained child.
/// A file or symlink there conflicts with the child's required directory.
/// Both walks share the caller's checks. Reject the merge on a nonzero total.
pub fn revert_units_with_peer(
    reader: &dyn AuthenticatedObjects,
    consumer: &mut dyn FinalizedConsumer,
    input: &RevertInput<'_>,
    peer: RevertPeer<'_, '_>,
    fresh: &mut dyn FnMut() -> ContentResult<u64>,
    records: Option<&mut dyn IndexedConstructionBacking>,
    timing: &TimingScope<'_, Active>,
) -> ContentResult<Reverted> {
    if input.lost.len() != input.units.len() || peer.lost.len() != input.units.len() {
        return Err(ContentError::InvalidRecord("merge unit decision count"));
    }
    let cross_links = vec![0; input.units.len()];
    let has_losses = input.lost.contains(&true);
    if input.base == input.side || (!has_losses && !peer.lost.contains(&true)) {
        let unchanged = Reverted {
            root: input.side,
            cross_links,
        };
        return Ok(unchanged);
    }
    let mut revert = Revert {
        resolver: Resolver::new(reader, [input.base, input.side, peer.root])?,
        cross_links,
        moved: Vec::new(),
        checks: peer.checks,
    };
    let [base, side, _] = revert.resolver.trees;
    let plan = match input.hints {
        Some(hints) => Plan::make(reader, hints, &base, &side)?,
        None => None,
    };
    let walk = || match &plan {
        Some(plan) => ChangeWalk::planned(reader, &base, &side, plan, None),
        None => ChangeWalk::full(reader, &base, &side, None),
    };
    let mut resident = Resident::default();
    let spill = Spill::new(match records {
        Some(records) => records,
        None => &mut resident,
    });
    let has_wins = peer.lost.contains(&true);
    let peer_won = Need::PeerWon(input.lost);
    let peer_kept = Need::PeerKept(peer.lost);
    let moves = peer.local.created && peer.local.removed;
    if moves {
        revert.mark_moves(reader, &spill, input, peer.lost)?;
    }
    let mut walk = walk()?;
    let mut objects = FilesystemObjects::new_with_accepted(reader, consumer, reader);
    let mut changes = build::Plan::new(&spill);
    let mut work = AttributeReadWork::default();
    let mut frames = vec![Frame {
        path: "/".to_owned(),
        listing: Listing::Outside,
        common_move: false,
        kept: Kept::Outside,
        out: ChangeWriter::new(side.root_serial()),
    }];
    while let Some(pair) = walk.next_pair()? {
        let (path, b, s) = &pair;
        let member = input.units.unit_of(path);
        let lost = member.filter(|unit| input.lost[*unit]);
        while frames.len() > 1 && !below(&pair.0, &frames[frames.len() - 1].path) {
            revert.close(&spill, &mut changes, &mut frames, &mut objects)?;
        }
        let name = PathName::new(path.rsplit('/').next().unwrap_or_default())?;
        let parent = frames.last_mut().expect("the root frame");
        let current = s.map(|s| s.serial);
        let won = member.is_some_and(|i| peer.lost[i]);
        // A move can make two separately selected paths refer to one
        // serial even when neither original tree had a hard link.
        let relinked = current != b.map(|entry| entry.serial);
        let linked = [*b, *s]
            .into_iter()
            .flatten()
            .any(|e| e.value.namespace_ref_count > 1);
        if has_wins && has_losses && (won || lost.is_some()) && (linked || relinked) {
            let selected = if won {
                *s
            } else {
                revert.resolver.entry(PEER, path)?
            };
            if let Some(file) = selected.filter(|e| !is_directory(Some(*e))) {
                let opposite = if won { PEER } else { SIDE };
                if let Some(other) = revert.resolver.value(opposite, file.serial)? {
                    if !same_value(&file.value, &other) {
                        revert
                            .checks
                            .select(path, file.serial, peer.side, won, || {
                                values_changed(reader, file.value, other, &mut work)
                            })?;
                    }
                }
            }
        }
        // A common directory serial can still have two different listings.
        let common = if let Some(dir) =
            s.filter(|e| moves && peer.directories.removed && relinked && is_directory(Some(*e)))
        {
            revert
                .resolver
                .entry(PEER, path)?
                .filter(|e| e.serial == dir.serial)
                .map(|e| e.value.content_root == dir.value.content_root)
        } else {
            None
        };
        let Some(unit) = lost else {
            // An ordinary deletion takes its time from its parent. Restore
            // the other metadata once, keeping that time for all siblings.
            if s.is_none() && !won {
                if let Listing::Existing(pending) = &mut parent.listing {
                    if let Some(dir) = pending.take() {
                        let value = revert.deleted_directory(&mut objects, path, dir.value)?;
                        changes.value(dir.serial, value)?;
                    }
                }
            }
            // Outside a lost unit: the side's entry, below which a lost
            // unit may still lie.
            if parent.kept != Kept::Outside {
                let need = if member.is_some() {
                    Kept::Unit
                } else {
                    Kept::Excluded
                };
                if parent.kept < need && s.is_some() && changed(reader, *b, *s, &mut work)? {
                    parent.kept = need;
                }
            }
            if let Some(s) = s.filter(|s| is_directory(Some(*s))) {
                // A retained name must not follow its directory elsewhere.
                let split = moves
                    && relinked
                    && (matches!(parent.listing, Listing::Split)
                        || spill.get(UNIT_MOVE, single(s.serial))?.is_some()
                        || (won
                            && revert.resolver.value(BASE, s.serial)?.is_some()
                            && match common {
                                Some(same) => !same,
                                None => revert
                                    .required_directory(
                                        reader,
                                        &spill,
                                        input.units,
                                        path,
                                        peer_kept,
                                    )?
                                    .is_some(),
                            }));
                let (serial, listing) = if split {
                    let serial = revert.fresh_serial(&changes, fresh)?;
                    changes.fresh(serial)?;
                    changes.value(serial, built(s.value)?)?;
                    (serial, Listing::Split)
                } else {
                    (s.serial, Listing::Outside)
                };
                parent.bind(&spill, &name, current, Some(serial))?;
                let kept = parent.kept.min(Kept::Empty);
                frames.push(Frame {
                    path: path.clone(),
                    listing,
                    common_move: !split && common == Some(true),
                    kept,
                    out: ChangeWriter::new(serial),
                });
                walk.enter(&pair)?;
            } else if let Some(file) = s {
                // The other side can have won a name not present in the
                // base at all. Check its actual children, not just removals.
                if has_losses
                    && (is_directory(*b) || peer.directories.created)
                    && revert
                        .required_directory(reader, &spill, input.units, path, peer_won)?
                        .is_some()
                    && changed(reader, *b, *s, &mut work)?
                {
                    revert.checks.conflict(path, ConflictKind::Type)?;
                }
                // A common move keeps the child on its original inode.
                let moved = member.is_some()
                    && !parent.common_move
                    && (won || parent.kept != Kept::Outside)
                    && file.value.namespace_ref_count == 1
                    && relinked
                    && revert.resolver.value(BASE, file.serial)?.is_some()
                    && match revert.resolver.value(PEER, file.serial)? {
                        None => true,
                        Some(other) => {
                            won && other.namespace_ref_count == 1
                                && peer.directories.unit_binding
                                && revert
                                    .resolver
                                    .entry(PEER, path)?
                                    .is_some_and(|entry| entry.serial == file.serial)
                        }
                    };
                let wanted = if moved {
                    let serial = revert.fresh_serial(&changes, fresh)?;
                    changes.fresh(serial)?;
                    changes.value(serial, file.value)?;
                    Some(serial)
                } else {
                    current
                };
                parent.bind(&spill, &name, current, wanted)?;
            } else if let Some(base) = b {
                let retained = if won { peer_kept } else { peer_won };
                if is_directory(*b) {
                    // A file-to-directory change can be several levels
                    // below the deleted path, even on a side with no losses.
                    if peer.root == input.side || is_directory(revert.resolver.entry(PEER, path)?) {
                        let moved = revert.resolver.value(SIDE, base.serial)?.is_some();
                        let required =
                            moved && spill.get(UNIT_MOVE, single(base.serial))?.is_some();
                        if moved
                            && !required
                            && (!has_losses
                                || revert
                                    .required_directory(
                                        reader,
                                        &spill,
                                        input.units,
                                        path,
                                        peer_won,
                                    )?
                                    .is_none())
                        {
                            continue;
                        }
                        let serial = if moved {
                            revert.fresh_serial(&changes, fresh)?
                        } else {
                            base.serial
                        };
                        frames.push(Frame {
                            path: path.clone(),
                            common_move: false,
                            listing: Listing::Missing {
                                required,
                                serial,
                                value: base.value,
                            },
                            kept: Kept::Outside,
                            out: ChangeWriter::new(serial),
                        });
                        walk.enter(&pair)?;
                    }
                } else if peer.directories.replaced_file {
                    // A winning deletion can coexist with a child in a
                    // separate unit. Supply an empty directory so ordinary
                    // merge cannot discard the child, even through .lww.
                    if let Some(dir) =
                        revert.required_directory(reader, &spill, input.units, path, retained)?
                    {
                        let serial = revert.fresh_serial(&changes, fresh)?;
                        changes.fresh(serial)?;
                        let value = revert.deleted_directory(&mut objects, path, dir.value)?;
                        changes.value(serial, built(value)?)?;
                        ChangeWriter::new(serial).finish(&spill, &mut changes.counts)?;
                        parent.bind(&spill, &name, current, Some(serial))?;
                    }
                }
            }
            continue;
        };
        // Keep the agreed location and restore the value from the
        // original inode. The old occupant of this path may belong to
        // a different unit. Direct file swaps still revert by name.
        let common_move = common == Some(true);
        let child = parent.common_move && relinked && !is_directory(*s);
        let mut base = *b;
        if let Some(entry) = s.filter(|_| common_move || child) {
            if let Some(value) = revert.resolver.value(BASE, entry.serial)? {
                base = Some(EntryFacts { value, ..entry });
            }
        }
        let b = &base;
        let absent = b.is_some()
            && peer.root != input.side
            && (s.is_none() || !is_directory(*b))
            && revert.resolver.entry(PEER, path)?.is_none();
        // A move also vacates the old name. Undo a losing edit or deletion
        // in place so it cannot follow the winning directory to its new path.
        // Never reset a serial still bound elsewhere on the losing side.
        let moved = if let Some(base) =
            b.filter(|_| absent && !linked && !is_directory(*b) && (s.is_none() || !relinked))
        {
            revert
                .resolver
                .value(PEER, base.serial)?
                .is_some_and(|file| file.namespace_ref_count == 1)
                && (s.is_some() || revert.resolver.value(SIDE, base.serial)?.is_none())
        } else {
            false
        };
        let removed = absent && !moved;
        if removed && s.is_none() {
            // Both sides removed this name. Restoring it can overwrite
            // the retained value of a serial now bound at another name.
            continue;
        }
        if let Some(dir) = s.filter(|s| is_directory(Some(*s)) && !is_directory(*b)) {
            if input.units.may_keep_below(unit, input.lost) {
                let moved = revert.resolver.value(BASE, dir.serial)?.is_some();
                // A losing move with no retained child must not reserve
                // a serial. Its original name may be visited later.
                let replacement = if moved
                    && Need::Local(input.lost).below(
                        reader,
                        &spill,
                        input.units,
                        &side,
                        path,
                        dir,
                    )? {
                    Some(revert.fresh_serial(&changes, fresh)?)
                } else {
                    None
                };
                frames.push(Frame {
                    path: path.clone(),
                    common_move: false,
                    listing: Listing::Conditional {
                        dir,
                        fresh: replacement,
                        replaced: b.filter(|_| !removed).map(|entry| (unit, entry.serial)),
                    },
                    kept: Kept::Empty,
                    out: ChangeWriter::new(replacement.unwrap_or(dir.serial)),
                });
                walk.enter(&pair)?;
                continue;
            }
        }
        let Some(b) = b.filter(|_| !removed) else {
            parent.bind(&spill, &name, current, None)?;
            continue;
        };
        let here = s.is_some_and(|s| s.serial == b.serial);
        if !is_directory(Some(b)) {
            parent.bind(&spill, &name, current, Some(b.serial))?;
            let shared = if let Some(file) =
                s.filter(|e| peer.root != input.side && here && e.value.namespace_ref_count > 1)
            {
                match revert.resolver.value(PEER, file.serial)? {
                    Some(other) => !values_changed(reader, file.value, other, &mut work)?,
                    None => false,
                }
            } else {
                false
            };
            if !shared {
                revert.restore_file(&mut changes, unit, b, here)?;
            }
            continue;
        }
        // A lost directory may still contain an excluded deletion. Its
        // time comes from the original side even if the directory is rebuilt.
        let base_value = if !here && input.units.may_keep_below(unit, input.lost) {
            if let Some(dir) = s.filter(|entry| is_directory(Some(*entry))) {
                // The same name was recreated with a different serial. Its
                // own time still dates the missing children on this side.
                let time = super::units::mtime(reader, dir, &mut work)?;
                with_time(reader, &mut objects, b.value, time)?
            } else {
                revert.deleted_directory(&mut objects, path, b.value)?
            }
        } else {
            b.value
        };
        let (serial, listing) = match revert.resolver.value(SIDE, b.serial)? {
            Some(value) if here => {
                let dir = EntryFacts {
                    serial: b.serial,
                    value,
                };
                (
                    b.serial,
                    Listing::Existing(directory_metadata(dir, b.value)),
                )
            }
            None => {
                changes.fresh(b.serial)?;
                changes.value(b.serial, built(base_value)?)?;
                (b.serial, Listing::Rebuilt)
            }
            Some(_) => {
                // The side moved this directory elsewhere and keeps it there.
                let serial = revert.fresh_serial(&changes, fresh)?;
                changes.fresh(serial)?;
                changes.value(serial, built(base_value)?)?;
                (serial, Listing::Rebuilt)
            }
        };
        parent.bind(&spill, &name, current, Some(serial))?;
        frames.push(Frame {
            path: path.clone(),
            listing,
            common_move,
            kept: Kept::Empty,
            out: ChangeWriter::new(serial),
        });
        walk.enter(&pair as &Pair)?;
    }
    while !frames.is_empty() {
        revert.close(&spill, &mut changes, &mut frames, &mut objects)?;
    }
    let writer = Writer {
        policy: input.policy,
        capacities: input.capacities,
        fresh,
        timing,
    };
    let root = timing
        .child("merge.units")
        .run(|_| build::finish(&mut objects, input.side, side, changes, writer.timing))?;
    let reverted = crate::compare::tree::TreeTable::open(reader, root)?;
    let Revert {
        mut cross_links,
        moved,
        ..
    } = revert;
    let serials: Vec<u64> = moved.iter().map(|(_, serial, _)| *serial).collect();
    for ((unit, _, before), value) in moved.iter().zip(reverted.values(reader, &serials)?) {
        if value.is_some_and(|value| value.namespace_ref_count > *before) {
            cross_links[*unit] += 1;
        }
    }
    Ok(Reverted { root, cross_links })
}

/// Copy only metadata. The walk decides each name in this directory.
fn directory_metadata(mut dir: EntryFacts, source: InodeValue) -> Option<EntryFacts> {
    if dir.value.metadata_root == source.metadata_root {
        return None;
    }
    dir.value.metadata_root = source.metadata_root;
    Some(dir)
}

/// Each question uses a fixed tree and a fixed set of unit decisions for
/// the entire revert. A directory has a single path in that tree.
#[derive(Clone, Copy)]
enum Need<'a> {
    /// This side keeps a name, including one excluded from every unit.
    Local(&'a [bool]),
    /// A unit selected the peer.
    PeerWon(&'a [bool]),
    /// The peer did not lose this unit. An undecided unit counts too.
    PeerKept(&'a [bool]),
}

impl Need<'_> {
    fn key(self, serial: u64) -> [u8; 32] {
        let query = match self {
            Self::Local(_) => 0,
            Self::PeerWon(_) => 1,
            Self::PeerKept(_) => 2,
        };
        pair(query, serial)
    }

    /// Stop at the first retained name. Cache answers for nested directories
    /// in the merge records so later visits never rescan the same suffix.
    fn below(
        self,
        reader: &dyn AuthenticatedObjects,
        spill: &Spill<'_>,
        units: &Units,
        tree: &TreeTable,
        path: &str,
        dir: EntryFacts,
    ) -> ContentResult<bool> {
        if let Some(kept) = spill.get(UNIT_KEEP, self.key(dir.serial))? {
            return Ok(!kept.is_empty());
        }
        let mut walk = ChangeWalk::descendants(reader, tree, path, dir)?;
        let mut open: Vec<(String, u64)> = Vec::new();
        let mut found = false;
        while let Some(pair) = walk.next_pair()? {
            while open.last().is_some_and(|(path, _)| !below(&pair.0, path)) {
                let (_, serial) = open.pop().expect("open directory");
                spill.insert(UNIT_KEEP, self.key(serial), Vec::new())?;
            }
            let unit = units.unit_of(&pair.0);
            found = match self {
                Self::Local(lost) => unit.is_none_or(|i| !lost[i]),
                Self::PeerWon(local_lost) => unit.is_some_and(|i| local_lost[i]),
                Self::PeerKept(peer_lost) => unit.is_some_and(|i| !peer_lost[i]),
            };
            if found {
                break;
            }
            if let Some(child) = pair.2.filter(|entry| is_directory(Some(*entry))) {
                if let (Self::Local(lost), Some(i)) = (self, unit) {
                    if !units.may_keep_below(i, lost) {
                        continue;
                    }
                }
                walk.enter(&pair)?;
                open.push((pair.0, child.serial));
            }
        }
        // Only ancestors of the first survivor are still open at a hit.
        for (_, serial) in open {
            spill.insert(
                UNIT_KEEP,
                self.key(serial),
                if found { vec![1] } else { Vec::new() },
            )?;
        }
        Ok(found)
    }
}

struct Revert<'r, 'records> {
    resolver: Resolver<'r>,
    cross_links: Vec<u64>,
    checks: &'r mut UnitChecks<'records>,
    // Restored serials count as cross links only above their base link count.
    moved: Vec<(usize, u64, u64)>,
}

impl Revert<'_, '_> {
    fn fresh_serial(
        &self,
        changes: &build::Plan<'_, '_>,
        fresh: &mut dyn FnMut() -> ContentResult<u64>,
    ) -> ContentResult<u64> {
        let serial = fresh()?;
        if self.resolver.value(SIDE, serial)?.is_some() || changes.valued(serial)? {
            return Err(ContentError::InvalidRecord("merge unit fresh serial"));
        }
        Ok(serial)
    }

    /// The destination can sort before the source. Walk the peer's changes
    /// once, propagating additions up the open directory stack. A directory
    /// serial has only one name in the base. The main walk consults its mark
    /// only if the side actually moved that serial.
    fn mark_moves(
        &self,
        reader: &dyn AuthenticatedObjects,
        spill: &Spill<'_>,
        input: &RevertInput<'_>,
        peer_lost: &[bool],
    ) -> ContentResult<()> {
        let [base, _, peer] = self.resolver.trees;
        let plan = match input.hints {
            Some(hints) => Plan::make(reader, hints, &base, &peer)?,
            None => None,
        };
        let mut walk = match &plan {
            Some(plan) => ChangeWalk::planned(reader, &base, &peer, plan, None)?,
            None => ChangeWalk::full(reader, &base, &peer, None)?,
        };
        struct Ancestor {
            path: String,
            base: Option<u64>,
            unit: Option<usize>,
            needed: Kept,
        }
        let mut stack: Vec<Ancestor> = Vec::new();
        loop {
            let next = walk.next_pair()?;
            while let Some(dir) = stack.last() {
                if next.as_ref().is_some_and(|pair| below(&pair.0, &dir.path)) {
                    break;
                }
                let dir = stack.pop().expect("open ancestor");
                if let Some(parent) = stack.last_mut() {
                    parent.needed = parent.needed.max(dir.needed);
                }
                let lost = dir.unit.is_some_and(|i| input.lost[i]);
                let won = dir.unit.is_some_and(|i| peer_lost[i]);
                if let Some(serial) = dir.base {
                    if !lost && (dir.needed == Kept::Unit || (won && dir.needed == Kept::Excluded))
                    {
                        spill.insert(UNIT_MOVE, single(serial), Vec::new())?;
                    }
                }
            }
            let Some(pair) = next else { break };
            let (path, old, current) = &pair;
            if current.is_none() {
                continue;
            }
            let unit = input.units.unit_of(path);
            if old.is_none() {
                if let (Some(parent), Some(i)) = (stack.last_mut(), unit) {
                    if input.lost[i] {
                        parent.needed = Kept::Unit;
                    } else if !peer_lost[i] {
                        parent.needed = parent.needed.max(Kept::Excluded);
                    }
                }
            }
            if is_directory(*current) {
                walk.enter(&pair)?;
                stack.push(Ancestor {
                    base: old.filter(|_| is_directory(*old)).map(|e| e.serial),
                    path: pair.0,
                    unit,
                    needed: Kept::Empty,
                });
            }
        }
        Ok(())
    }

    /// Check the original peer tree, including children absent in the base.
    fn required_directory(
        &mut self,
        reader: &dyn AuthenticatedObjects,
        spill: &Spill<'_>,
        units: &Units,
        path: &str,
        need: Need<'_>,
    ) -> ContentResult<Option<EntryFacts>> {
        let Some(dir) = self
            .resolver
            .entry(PEER, path)?
            .filter(|e| is_directory(Some(*e)))
        else {
            return Ok(None);
        };
        let found = need.below(reader, spill, units, &self.resolver.trees[PEER], path, dir)?;
        Ok(found.then_some(dir))
    }

    /// Ordinary .lww dates an absent child by the nearest surviving
    /// parent. Inserting a directory must not change that deletion time.
    fn deleted_directory(
        &mut self,
        objects: &mut FilesystemObjects<'_>,
        path: &str,
        value: InodeValue,
    ) -> ContentResult<InodeValue> {
        let reader = objects.reader();
        let mut parent = split(path).0;
        loop {
            if let Some(entry) = self
                .resolver
                .entry(SIDE, parent)?
                .filter(|e| is_directory(Some(*e)))
            {
                let time = super::units::mtime(reader, entry, &mut AttributeReadWork::default())?;
                return with_time(reader, objects, value, time);
            }
            if parent == "/" {
                return Err(ContentError::InvalidRecord("merge unit root"));
            }
            parent = split(parent).0;
        }
    }

    fn restore_file(
        &mut self,
        changes: &mut build::Plan<'_, '_>,
        unit: usize,
        base: EntryFacts,
        here: bool,
    ) -> ContentResult<()> {
        match self.resolver.value(SIDE, base.serial)? {
            None => {
                changes.fresh(base.serial)?;
                changes.value(base.serial, base.value)?;
            }
            Some(value) => {
                let same = same_value(&value, &base.value);
                if !same {
                    changes.value(base.serial, base.value)?;
                }
                if !here {
                    self.moved
                        .push((unit, base.serial, base.value.namespace_ref_count));
                } else if !same && value.namespace_ref_count > 1 {
                    self.cross_links[unit] += 1;
                }
            }
        }
        Ok(())
    }

    /// Writes a directory's changed names; a rebuilt directory always has its
    /// header, so the update builds its page even when it binds nothing.
    fn close(
        &mut self,
        spill: &Spill<'_>,
        changes: &mut build::Plan<'_, '_>,
        frames: &mut Vec<Frame>,
        objects: &mut FilesystemObjects<'_>,
    ) -> ContentResult<()> {
        let frame = frames.pop().expect("an open directory");
        if let Listing::Existing(Some(dir)) = frame.listing {
            changes.value(dir.serial, dir.value)?;
        }
        if let Listing::Missing {
            serial,
            value,
            required,
        } = frame.listing
        {
            if !required && frame.out.is_empty() {
                return Ok(());
            }
            let value = self.deleted_directory(objects, &frame.path, value)?;
            changes.fresh(serial)?;
            changes.value(serial, built(value)?)?;
            let parent = frames.last_mut().expect("a missing directory has a parent");
            let name = PathName::new(frame.path.rsplit('/').next().unwrap_or_default())?;
            parent.bind(spill, &name, None, Some(serial))?;
        }
        if let Listing::Conditional {
            dir,
            fresh,
            replaced,
        } = frame.listing
        {
            let parent = frames.last_mut().expect("a new directory has a parent");
            let name = PathName::new(frame.path.rsplit('/').next().unwrap_or_default())?;
            if frame.kept == Kept::Empty {
                if let Some((unit, serial)) = replaced {
                    let value = self
                        .resolver
                        .value(BASE, serial)?
                        .ok_or(ContentError::InvalidRecord("merge unit base file"))?;
                    self.restore_file(changes, unit, EntryFacts { serial, value }, false)?;
                }
                return parent.bind(
                    spill,
                    &name,
                    Some(dir.serial),
                    replaced.map(|(_, serial)| serial),
                );
            }
            parent.bind(
                spill,
                &name,
                Some(dir.serial),
                Some(fresh.unwrap_or(dir.serial)),
            )?;
        }
        if matches!(frame.kept, Kept::Unit | Kept::Excluded) {
            if let Some(parent) = frames.last_mut().filter(|p| p.kept != Kept::Outside) {
                parent.kept = parent.kept.max(frame.kept);
            }
            if !matches!(frame.listing, Listing::Outside) {
                self.check_peer(changes, &frame)?;
            }
        }
        if frame.listing.rebuilt() || !frame.out.is_empty() {
            frame.out.finish(spill, &mut changes.counts)?;
        }
        Ok(())
    }

    /// The winning path must admit the other unit's child. Two new
    /// directories would otherwise take the metadata of theirs.
    fn check_peer(
        &mut self,
        changes: &mut build::Plan<'_, '_>,
        frame: &Frame,
    ) -> ContentResult<()> {
        let peer = self.resolver.entry(PEER, &frame.path)?;
        // In a new directory even an excluded child is a one-sided
        // addition. Ordinary merge must not replace a decided file to
        // keep that child. Existing excluded edits can still use .lww.
        if peer.is_some()
            && !is_directory(peer)
            && (frame.kept == Kept::Unit || matches!(frame.listing, Listing::Conditional { .. }))
        {
            self.checks.conflict(&frame.path, ConflictKind::Type)?;
        }
        if let Listing::Conditional { dir, fresh, .. } = frame.listing {
            let source = peer.filter(|e| is_directory(Some(*e))).unwrap_or(dir);
            if let Some(serial) = fresh {
                changes.fresh(serial)?;
                changes.value(serial, built(source.value)?)?;
            } else if let Some(update) = directory_metadata(dir, source.value) {
                changes.value(update.serial, update.value)?;
            }
        }
        Ok(())
    }
}
