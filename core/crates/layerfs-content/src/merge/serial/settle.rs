//! Where the result holds each folder (#355 M1): settled after every change is
//! read and before any content that depends on it is decided.
//!
//! The name points bind each name of a folder on its own. A folder that one
//! side moved, deleted or made again needs more: it has one place, that place
//! must be in the result, and no folder may end inside itself. Each side's
//! tree is right on its own, so every entry is held where one of them holds
//! it, its *place*: `from`'s or `into`'s. The rules:
//!
//! - One side moved a folder: its new place. Both moved it, to two places:
//!   `into`'s, and a `type` conflict. One path in two folders is one place
//!   when the two are merged by name, or when one side alone moved the folder
//!   it is in. A folder that an older base does not have was not moved by the
//!   side that holds it where the base had another one, now gone.
//! - One side deleted a folder and the other moved it: it is kept whole at the
//!   new place. Not moved, it stays with only what the other side added or
//!   changed in it ([`super::keep`]), and so does each folder above it that
//!   was deleted too.
//! - An entry a side took out of a folder, and put back into the one it made
//!   again there, was moved, but gives way where the other side moved it.
//! - Two folders at one name, each held by one side alone: they are one
//!   folder, merged name by name. A folder kept whole is no longer, once it is
//!   merged with the one the other side made again in its place. A folder both
//!   sides hold is never merged with another one. An empty folder at its name
//!   gives way; else it goes back to its other place, and the name is a `type`
//!   conflict.
//! - A folder and a file at one name: the rules of an entry decide
//!   ([`super::rivals`]). A folder that keeps nothing but what its side added
//!   to it gives way without a conflict; one with an edit or a moved entry in
//!   it does not.
//! - A folder that would end inside itself goes back to its other place, a
//!   `type` conflict.
//!
//! A name is settled again whenever one of these moves an entry onto it or
//! away from it. A conflict is decided at once; what leaves the result without
//! one leaves last ([`Round`]), as until then another name can still put an
//! entry into it. A folder moved twice ends where ours holds it and stays
//! there. Ours' places never meet each other, so this ends.

use std::collections::BTreeSet;

use super::places::{each_key, each_serial};
use super::walk::{is_directory, listing, Ctx};
use crate::error::{ContentError, ContentResult};
use crate::filesystem::name::path::PathName;
use crate::filesystem::tree::directory::read::lookup;
use crate::filesystem::tree::entries::{join, EntryFacts};
use crate::filesystem::tree::pages::DirectoryRoot;
use crate::merge::decide::entries::{split, BASE, OURS, THEIRS};
use crate::merge::plan::spill::{
    first, placed, single, Run, Spill, SpillStack, ABSORB, DROP, HELD, MOVED, REVIVE, REVIVE_ALL,
    SETTLE, SURVIVE, TARGET,
};
use crate::merge::{Conflict, ConflictKind};

/// Of a name to settle: `from`'s entry lost it, `into`'s did, or its only
/// entry is decided against a deleted one.
pub(super) const LOST_FROM: u8 = 1;
pub(super) const LOST_INTO: u8 = 2;
pub(super) const DECIDED: u8 = 4;

/// Most times one entry changes the side it is held at. It goes to theirs',
/// then to ours' and stays: this only makes sure that every merge ends.
const TURNS: u8 = 8;

/// Folders known to be below the root that one search for cycles keeps before
/// it starts again.
const BELOW: usize = 1 << 14;

/// The side that holds an entry where the result does.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Place {
    From = 1,
    Into = 2,
}

impl Place {
    pub(super) fn other(self) -> Self {
        match self {
            Self::From => Self::Into,
            Self::Into => Self::From,
        }
    }

    pub(super) fn lost(self) -> u8 {
        match self {
            Self::From => LOST_FROM,
            Self::Into => LOST_INTO,
        }
    }
}

/// When a name is settled. A folder that leaves the result without a conflict
/// does so when no other name is left that could put an entry into it: theirs'
/// first, whose entries go back to where ours holds them, then ours'. A name in
/// a folder that may still leave is settled right after, as it can send an entry
/// back too.
pub(super) type Round = usize;
/// Nothing leaves without a conflict.
const FIRST: Round = 0;
const LAST: Round = 4;

/// The round in which a folder of `side` leaves without a conflict.
pub(super) fn leaves(side: usize) -> Round {
    if side == THEIRS {
        1
    } else {
        3
    }
}

/// The round in which every folder of `side` that leaves has left.
pub(super) fn left(side: usize) -> Round {
    leaves(side) + 1
}

/// What settling holds besides its records: the names still to settle, and
/// what the few entries it puts back need.
pub(crate) struct Settling {
    /// Names to settle, last first, by [`Round`].
    names: [SpillStack; LAST + 1],
    /// True when a folder has another place than at the last look for one
    /// inside itself.
    pub(super) moved: bool,
    /// True once each folder `from` moved has its first place.
    placed: bool,
    /// True once an entry is held at one side's place.
    holds: bool,
    /// True when a file with several names was held there since the last look
    /// for a name with two entries.
    linked: bool,
    /// True once a serial `into` deleted is resurrected.
    pub(super) resurrects: bool,
    /// True once a folder one side alone holds left the result.
    pub(super) dropped: bool,
    /// Directories put back where `from` holds them.
    returned: BTreeSet<u64>,
    /// The folder [`Ctx::whole`] answered last.
    pub(super) whole: Option<((Place, u64), bool)>,
    /// True once a folder kept whole was merged by name with the one the other
    /// side made again in its place.
    pub(super) split: bool,
    /// True when that happened since what one side deleted and the other
    /// changed was last given its place.
    pub(super) again: bool,
    /// The name being settled, with `from`'s and `into`'s entry there.
    pub(super) rivals: Option<([u64; 2], (u64, PathName))>,
}

impl Settling {
    pub(crate) fn new(spill: &Spill<'_>) -> Self {
        Self {
            names: [(); LAST + 1].map(|()| SpillStack::new(spill)),
            moved: true,
            placed: false,
            holds: false,
            linked: false,
            resurrects: false,
            dropped: false,
            returned: BTreeSet::new(),
            whole: None,
            split: false,
            again: false,
            rivals: None,
        }
    }
}

/// The side that moved an entry, of whether `into` and `from` have it where it
/// was.
fn only([into, from]: [bool; 2]) -> Option<Place> {
    match [into, from] {
        [true, false] => Some(Place::From),
        [false, true] => Some(Place::Into),
        _ => None,
    }
}

pub(super) fn number(bytes: &[u8], at: usize) -> Option<u64> {
    let bytes = bytes.get(at..at + 8)?;
    Some(u64::from_be_bytes(bytes.try_into().expect("eight bytes")))
}

/// One name of a folder, on a stack.
fn put_name(folder: u64, name: &PathName) -> Vec<u8> {
    [&folder.to_be_bytes(), name.as_bytes()].concat()
}

fn read_name(bytes: &[u8]) -> ContentResult<(u64, PathName)> {
    let folder = number(bytes, 0).ok_or(ContentError::InvalidRecord("merge name to settle"))?;
    Ok((folder, PathName::from_bytes(&bytes[8..])?))
}

impl Ctx<'_, '_> {
    /// Settles every place, then decides the contents of what one side
    /// deleted, and records the bindings the name points do not give.
    /// Returns the files kept whole, whose contents the writing pass decides.
    pub(super) fn places(&mut self, files: Run) -> ContentResult<Run> {
        self.moved()?;
        self.settling.placed = true;
        let mut files = self.deleted(files)?;
        self.settle()?;
        while std::mem::take(&mut self.settling.again) {
            files = self.deleted(files)?;
            self.keep_held()?;
            self.settle()?;
        }
        let whole = self.contents(files)?;
        self.settle()?;
        self.bind()?;
        Ok(whole)
    }

    pub(super) fn side(&self, place: Place) -> usize {
        match place {
            Place::From => self.from,
            Place::Into => self.into,
        }
    }

    pub(super) fn marked(&self, kind: u32, serial: u64) -> ContentResult<bool> {
        Ok(self.spill.get(kind, single(serial))?.is_some())
    }

    pub(super) fn mark(&self, kind: u32, serial: u64) -> ContentResult<()> {
        if self.marked(kind, serial)? {
            return Ok(());
        }
        self.spill.insert(kind, single(serial), Vec::new())
    }

    /// The side at whose place the merge holds `serial`, against what the
    /// other side did there. A file also has each name the other side gave it
    /// and it did not lose.
    pub(super) fn held(&self, serial: u64) -> ContentResult<Option<Place>> {
        if !self.settling.holds {
            return Ok(None);
        }
        Ok(match self.spill.get(HELD, single(serial))?.as_deref() {
            None => None,
            Some([1, _]) => Some(Place::From),
            Some([2, _]) => Some(Place::Into),
            Some(_) => return Err(ContentError::InvalidRecord("merge held entry")),
        })
    }

    pub(super) fn set_held(&mut self, serial: u64, place: Place) -> ContentResult<()> {
        self.settling.holds = true;
        self.settling.moved = true;
        let value = self.value(self.side(place), serial)?;
        self.settling.linked |= value.is_some_and(|value| value.namespace_ref_count > 1);
        let key = single(serial);
        let Some(old) = self.spill.get(HELD, key)? else {
            // After the first places, one not held yet comes from the other side's.
            let turns = u8::from(self.settling.placed);
            return self.spill.insert(HELD, key, vec![place as u8, turns]);
        };
        let turns = old[1] + u8::from(old[0] != place as u8);
        if turns > TURNS {
            return Err(ContentError::InvalidRecord("merge entry without a place"));
        }
        self.spill.replace(HELD, key, old, vec![place as u8, turns])
    }

    /// True when the merge put `serial` where ours holds it: it stays there.
    pub(super) fn fixed(&self, serial: u64) -> ContentResult<bool> {
        let held = self.held(serial)?;
        Ok(held.is_some_and(|place| self.side(place) == OURS))
    }

    /// True when it did so after `serial` lost its place in theirs.
    pub(super) fn came_back(&self, serial: u64) -> ContentResult<bool> {
        let held = self.spill.get(HELD, single(serial))?;
        Ok(self.fixed(serial)? && held.is_some_and(|held| held[1] > 0))
    }

    /// True when `place`'s side holds `serial` and the other does not.
    pub(super) fn alone(&self, place: Place, serial: u64) -> ContentResult<bool> {
        Ok(self.value(self.side(place.other()), serial)?.is_none())
    }

    pub(super) fn entry(&self, side: usize, serial: u64) -> ContentResult<Option<EntryFacts>> {
        let value = self.value(side, serial)?;
        Ok(value.map(|value| EntryFacts { serial, value }))
    }

    /// The folder and the name where one tree binds `serial`: those of the
    /// base, when it still does.
    pub(super) fn bound_at(&mut self, side: usize, serial: u64) -> ContentResult<(u64, PathName)> {
        if side != BASE {
            if let Some(place) = self.base_place(side, serial)? {
                return Ok(place);
            }
        }
        let path = self.path(side, serial)?;
        let (parent, name) = split(&path);
        let name = PathName::new(name)?;
        let folder = self.at(side, parent)?;
        self.named_path(side, folder, parent)?;
        Ok((folder, name))
    }

    /// The folder and the name where `place`'s side holds `serial`.
    pub(super) fn home(&mut self, place: Place, serial: u64) -> ContentResult<(u64, PathName)> {
        if place == Place::From {
            if let Some((parent, name)) = self.moved_to(serial)? {
                return Ok((parent, PathName::new(&name)?));
            }
        }
        if let Some(([from, into], home)) = &self.settling.rivals {
            if serial == if place == Place::From { *from } else { *into } {
                return Ok(home.clone());
            }
        }
        self.bound_at(self.side(place), serial)
    }

    /// The folder of the result that holds what `folder` held: itself, or the
    /// one it was merged into.
    pub(super) fn kept_as(&self, folder: u64) -> ContentResult<u64> {
        Ok(match self.spill.get(ABSORB, single(folder))? {
            Some(bytes) => {
                number(&bytes, 0).ok_or(ContentError::InvalidRecord("merge absorbed folder"))?
            }
            None => folder,
        })
    }

    /// The folder merged into `folder`, and the base's one both stand for.
    pub(super) fn target(&self, folder: u64) -> ContentResult<Option<(u64, Option<u64>)>> {
        Ok(match self.spill.get(TARGET, single(folder))? {
            Some(bytes) => Some((
                number(&bytes, 0).ok_or(ContentError::InvalidRecord("merge target"))?,
                number(&bytes, 8),
            )),
            None => None,
        })
    }

    /// What one side binds at a name of `folder`.
    pub(super) fn name_in(
        &self,
        side: usize,
        folder: u64,
        name: &PathName,
    ) -> ContentResult<Option<u64>> {
        match listing(self.value(side, folder)?) {
            Some(root) => lookup(self.reader, DirectoryRoot(root), name),
            None => Ok(None),
        }
    }

    /// What the base binds at one name of a folder of the result: in the folder
    /// itself, or in the one that two folders merged by name both stand for.
    pub(super) fn bound_in_base(&self, folder: u64, name: &PathName) -> ContentResult<Option<u64>> {
        match self.target(folder)?.map_or(Some(folder), |(_, base)| base) {
            Some(base) => self.name_in(BASE, base, name),
            None => Ok(None),
        }
    }

    /// What the base, `from` and `into` bind at one name of a folder of the
    /// result.
    pub(super) fn bound(&self, folder: u64, name: &PathName) -> ContentResult<[Option<u64>; 3]> {
        let from = self.target(folder)?.map_or(folder, |(from, _)| from);
        Ok([
            self.bound_in_base(folder, name)?,
            self.name_in(self.from, from, name)?,
            self.name_in(self.into, folder, name)?,
        ])
    }

    /// The path of one name of a folder of the result, on the tree that names
    /// decisions ([`Ctx::namer`]) or, when that side lacks the folder, on the
    /// other.
    pub(super) fn name_path(&mut self, folder: u64, name: &PathName) -> ContentResult<String> {
        let side = if self.bound.is_some() {
            self.from
        } else {
            OURS
        };
        let (side, folder) = match self.target(folder)? {
            Some((absorbed, _)) if side == self.from => (side, absorbed),
            _ if self.value(side, folder)?.is_some() => (side, folder),
            _ if side == self.from => (self.into, folder),
            _ => (self.from, folder),
        };
        Ok(join(&self.path(side, folder)?, name))
    }

    pub(super) fn type_conflict(&mut self, path: String) {
        self.decider.conflicts.push(Conflict {
            path,
            kind: ConflictKind::Type,
            hunks: Vec::new(),
        });
    }

    /// Has the binding of one name settled, now or again.
    pub(super) fn settle_name(&mut self, folder: u64, name: &PathName) -> ContentResult<()> {
        let key = placed(folder, name);
        if self.spill.get(SETTLE, key)?.is_none() {
            let mut value = vec![0];
            value.extend_from_slice(name.as_bytes());
            self.spill.insert(SETTLE, key, value)?;
        }
        self.settling.names[FIRST].push(self.spill, put_name(folder, name))
    }

    /// Has every name of `held` that was to settle settled again in `folder`:
    /// `held` itself, or the folder it was merged into.
    pub(super) fn settle_again(&mut self, held: u64, folder: u64) -> ContentResult<()> {
        let mut after = single(held);
        loop {
            let keys = self.spill.keys_after(SETTLE, Some(after))?;
            for key in &keys {
                if first(key) != held {
                    return Ok(());
                }
                let name = self.settled_name(*key)?;
                self.settle_name(folder, &name)?;
            }
            match keys.last() {
                Some(last) => after = *last,
                None => return Ok(()),
            }
        }
    }

    fn settled_name(&self, key: [u8; 32]) -> ContentResult<PathName> {
        let value = self.spill.get(SETTLE, key)?;
        let value = value.ok_or(ContentError::InvalidRecord("merge name to settle"))?;
        PathName::from_bytes(value.get(1..).unwrap_or_default())
    }

    /// What a name to settle lost so far.
    pub(super) fn flags(&self, folder: u64, name: &PathName) -> ContentResult<u8> {
        let value = self.spill.get(SETTLE, placed(folder, name))?;
        Ok(value.and_then(|value| value.first().copied()).unwrap_or(0))
    }

    pub(super) fn flag(
        &mut self,
        folder: u64,
        name: &PathName,
        flag: u8,
        on: bool,
    ) -> ContentResult<()> {
        let key = placed(folder, name);
        let old = self.spill.get(SETTLE, key)?;
        let old = old.ok_or(ContentError::InvalidRecord("merge name to settle"))?;
        let mut value = old.clone();
        value[0] = (value[0] & !flag) | if on { flag } else { 0 };
        self.spill.replace(SETTLE, key, old, value)
    }

    /// True when the result binds `serial` where `place`'s side binds it, at
    /// one name of `folder`.
    pub(super) fn holds(
        &mut self,
        place: Place,
        folder: u64,
        name: &PathName,
        serial: u64,
    ) -> ContentResult<bool> {
        if self.absorbed(serial)? {
            return Ok(false);
        }
        if let Some(held) = self.held(serial)? {
            if held == place || is_directory(self.value(self.side(place), serial)?) {
                return Ok(held == place);
            }
        }
        if place == Place::Into && self.marked(MOVED, serial)? {
            // Only `from` moved it: `into` binds it where the base does.
            return Ok(false);
        }
        let merged = self.target(folder)?;
        let own = match (place, merged) {
            (Place::From, Some((absorbed, _))) => absorbed,
            _ => folder,
        };
        let alone = self.alone(place, serial)?;
        if self.name_in(BASE, own, name)? != Some(serial) {
            // This side put it there. One it only put back, into a folder it
            // moved or made again there, goes where the other side moved it.
            return match merged.and_then(|(_, base)| base).filter(|_| !alone) {
                Some(base) if self.name_in(BASE, base, name)? == Some(serial) => {
                    let other = self.side(place.other());
                    Ok(self.name_in(other, base, name)? == Some(serial))
                }
                _ => Ok(true),
            };
        }
        // This side did not change the name: it stays where the other side
        // deleted the entry and the merge keeps it, or keeps the whole folder.
        // A file the other side holds elsewhere has both names then.
        if !alone && is_directory(self.value(self.side(place), serial)?) {
            return Ok(false);
        }
        match place {
            Place::From => Ok(self.marked(REVIVE, serial)?
                || ((!alone || self.marked(REVIVE_ALL, serial)?) && self.revived(own)?)),
            Place::Into => Ok(self.alone(place, folder)?
                && !self.marked(SURVIVE, folder)?
                && self.whole(place, folder)?),
        }
    }

    /// True when `folder`, which the other side deleted, is kept with all it
    /// holds: `place`'s side moved it, or a folder above it that the other side
    /// deleted too. One merged by name with a folder the other side made again
    /// in its place is not, nor is what it holds.
    pub(super) fn whole(&mut self, place: Place, folder: u64) -> ContentResult<bool> {
        let asked = (place, folder);
        if let Some((_, whole)) = self.settling.whole.filter(|(last, _)| *last == asked) {
            return Ok(whole);
        }
        let mut at = folder;
        let whole = loop {
            let merged = self.target(self.kept_as(at)?)?;
            if merged.is_some_and(|(_, base)| base == Some(at)) {
                break false;
            }
            let Some((parent, _)) = self.base_place(self.side(place), at)? else {
                break true;
            };
            if !self.alone(place, parent)? {
                break false;
            }
            at = parent;
        };
        self.settling.whole = Some((asked, whole));
        Ok(whole)
    }

    /// [`Self::whole`] of a folder `into` deleted: resurrected as `from` holds
    /// it, and not merged by name since.
    pub(super) fn revived(&mut self, folder: u64) -> ContentResult<bool> {
        Ok(self.marked(REVIVE_ALL, folder)?
            && (!self.settling.split || self.whole(Place::From, folder)?))
    }

    /// True when the result holds `folder`.
    pub(super) fn in_result(&mut self, folder: u64) -> ContentResult<bool> {
        if self.absorbed(folder)? {
            return Ok(false);
        }
        if self.target(folder)?.is_some() {
            return Ok(true);
        }
        let from = self.value(self.from, folder)?.is_some();
        let into = self.value(self.into, folder)?.is_some();
        if from == into || self.value(BASE, folder)?.is_none() {
            return Ok(from || into);
        }
        self.kept(if from { Place::From } else { Place::Into }, folder)
    }

    /// True when the merge keeps `folder`, which the other side deleted.
    fn kept(&mut self, place: Place, folder: u64) -> ContentResult<bool> {
        Ok(match place {
            Place::From => self.marked(REVIVE, folder)? || self.revived(folder)?,
            Place::Into => self.marked(SURVIVE, folder)? || self.whole(place, folder)?,
        })
    }

    /// The folders `from` moved: one `into` moved too, to another place, is a
    /// conflict and stays where `into` holds it. A folder whose path one side
    /// did not change, but only the folder above it, did not move there.
    fn moved(&mut self) -> ContentResult<()> {
        each_serial(self.spill, MOVED, |serial| {
            let (parent, name) = self.home(Place::From, serial)?;
            let there = self.bound_at(self.into, serial)?;
            if there == (self.kept_as(parent)?, name.clone()) {
                return Ok(());
            }
            let old = self.value(BASE, serial)?.is_some();
            if old && there == self.bound_at(BASE, serial)? {
                // A folder `from` deleted and `into` keeps whole binds it too.
                if self.alone(Place::Into, there.0)? {
                    self.settle_name(there.0, &there.1)?;
                }
                return Ok(());
            }
            let [path, here] = self.two_paths(serial)?;
            let mut place = self.mover(serial)?;
            if place.is_none() && path == here {
                place = self.at_one_path(parent, there.0)?;
            }
            if place.is_none() {
                self.type_conflict(here);
            }
            self.hold(serial, place.unwrap_or(Place::Into))
        })
    }

    /// The paths at which `into` and `from` hold a folder both hold.
    fn two_paths(&mut self, serial: u64) -> ContentResult<[String; 2]> {
        let (parent, name) = self.home(Place::From, serial)?;
        let from = join(&self.path_anywhere(parent)?, &name);
        Ok([self.path(self.into, serial)?, from])
    }

    /// The side that moved a folder both hold, to where the other does not
    /// have it. `None` when both did, or when an older base does not tell.
    fn mover(&mut self, mut serial: u64) -> ContentResult<Option<Place>> {
        while self.value(BASE, serial)?.is_none() {
            let (parent, name) = self.home(Place::From, serial)?;
            // `from`'s own folder, when it was merged into another.
            let own = self.target(parent)?.map_or(parent, |(own, _)| own);
            let [into, from] = [self.bound_at(self.into, serial)?, (own, name)];
            if into != from {
                return Ok(only([self.remade(&into)?, self.remade(&from)?]));
            }
            serial = own;
        }
        let was = self.path(BASE, serial)?;
        Ok(only(self.two_paths(serial)?.map(|path| path == was)))
    }

    /// The place of a folder both sides moved to one path, but into two
    /// folders. Two that one side alone holds each are merged by name when
    /// they meet. Else the one both sides hold is in the result where the side
    /// that moved it has it, and so is what both put at that path.
    fn at_one_path(&mut self, from: u64, into: u64) -> ContentResult<Option<Place>> {
        let alone = [
            self.alone(Place::From, from)?,
            self.alone(Place::Into, into)?,
        ];
        match alone {
            [true, true] => Ok(self.meet(from, into)?.then_some(Place::From)),
            [false, true] => self.mover(from),
            [true, false] => self.mover(into),
            [false, false] => Ok(None),
        }
    }

    /// True when two folders that one side alone holds each are at one name of
    /// one folder, or of two of which that is true.
    fn meet(&mut self, mut from: u64, mut into: u64) -> ContentResult<bool> {
        while self.kept_as(from)? != into {
            if !self.alone(Place::From, from)? || !self.alone(Place::Into, into)? {
                return Ok(false);
            }
            let (f, i) = (self.home(Place::From, from)?, self.home(Place::Into, into)?);
            if f.1 != i.1 {
                return Ok(false);
            }
            (from, into) = (f.0, i.0);
        }
        Ok(true)
    }

    /// True when the base has a folder at one name that neither side holds any
    /// more. A folder new to an older base, which both sides hold, was made
    /// again there.
    fn remade(&self, (folder, name): &(u64, PathName)) -> ContentResult<bool> {
        let Some(was) = self.name_in(BASE, *folder, name)? else {
            return Ok(false);
        };
        Ok(is_directory(self.value(BASE, was)?)
            && self.value(self.from, was)?.is_none()
            && self.value(self.into, was)?.is_none())
    }

    /// Puts an entry both sides hold at one side's place, or at ours' when
    /// the folder theirs holds it in left the result.
    pub(super) fn hold(&mut self, serial: u64, mut place: Place) -> ContentResult<()> {
        if self.held(serial)? == Some(place) {
            return Ok(());
        }
        for place in [place, place.other()] {
            let (folder, name) = self.home(place, serial)?;
            self.settle_name(folder, &name)?;
        }
        let folder = self.home(place, serial)?.0;
        if !self.keep_folder(place, folder)? {
            if self.side(place) == THEIRS {
                place = place.other();
            }
            let folder = self.home(place, serial)?.0;
            if !self.keep_folder(place, folder)? {
                return Err(ContentError::InvalidRecord("merge folder without a place"));
            }
        }
        if self.held(serial)? == Some(place) {
            // Its other place left the result: it stays without the name it lost.
            return Ok(());
        }
        if place == Place::From && is_directory(self.value(self.from, serial)?) {
            self.settling.returned.insert(serial);
        }
        self.set_held(serial, place)?;
        // One that comes back to a name it lost has it again.
        let (folder, name) = self.home(place, serial)?;
        let folder = self.kept_as(folder)?;
        match self.flags(folder, &name)? & place.lost() {
            0 => Ok(()),
            lost => self.flag(folder, &name, lost, false),
        }
    }

    /// Keeps `folder` in the result, for something it holds on `place`'s side.
    /// One the other side deleted stays with only what the merge keeps in it,
    /// and so does each folder above it that the other side deleted too.
    /// False when one of them left the result.
    pub(super) fn keep_folder(&mut self, place: Place, folder: u64) -> ContentResult<bool> {
        let (mut at, mut keep) = (folder, Vec::new());
        while self.alone(place, at)? && self.value(BASE, at)?.is_some() {
            if self.marked(DROP, at)? {
                return Ok(false);
            }
            if !self.kept(place, at)? {
                keep.push(at);
            } else if !self.settling.dropped {
                break;
            }
            at = self.home(place, at)?.0;
        }
        if self.marked(DROP, at)? {
            return Ok(false);
        }
        for folder in keep {
            match place {
                Place::From => self.mark(REVIVE, folder)?,
                Place::Into => {
                    self.mark(SURVIVE, folder)?;
                    self.set_held(folder, Place::Into)?;
                }
            }
            self.settle_again(folder, folder)?;
            let (parent, name) = self.home(place, folder)?;
            self.settle_name(parent, &name)?;
        }
        Ok(true)
    }

    /// Keeps the folder of each entry both sides hold that the merge put at one
    /// side's place: it was kept whole then, and may no longer be.
    fn keep_held(&mut self) -> ContentResult<()> {
        each_serial(self.spill, HELD, |serial| {
            let held = self.held(serial)?;
            if let (Some(place), true) = (held, self.shared(Some(serial))?) {
                let folder = self.home(place, serial)?.0;
                self.keep_folder(place, folder)?;
            }
            Ok(())
        })
    }

    /// Settles names until none is left, no folder is inside itself, and no
    /// name has two entries.
    pub(super) fn settle(&mut self) -> ContentResult<()> {
        let mut round = FIRST;
        while round < self.settling.names.len() {
            if let Some(bytes) = self.settling.names[round].pop(self.spill)? {
                let (folder, name) = read_name(&bytes)?;
                self.settle_one(folder, &name, round)?;
                round = FIRST;
            } else if round > FIRST || !(self.cycles()? || self.linked()?) {
                round += 1;
            }
        }
        Ok(())
    }

    /// The entries the result binds at a name where `from` binds one and where
    /// `into` does: at most one of them, once the name is settled.
    fn holders(
        &mut self,
        folder: u64,
        name: &PathName,
        [_, f, i]: [Option<u64>; 3],
    ) -> ContentResult<[Option<u64>; 2]> {
        let flags = self.flags(folder, name)?;
        let mut holders = [None; 2];
        for (holder, place, entry) in [(0, Place::From, f), (1, Place::Into, i)] {
            if let Some(serial) = entry.filter(|_| flags & place.lost() == 0) {
                if self.holds(place, folder, name, serial)? {
                    holders[holder] = Some(serial);
                }
            }
        }
        Ok(holders)
    }

    fn settle_one(&mut self, folder: u64, name: &PathName, round: Round) -> ContentResult<()> {
        let kept = self.kept_as(folder)?;
        if kept != folder {
            return self.settle_name(kept, name);
        }
        if !self.in_result(folder)? || self.named(folder, name)?.is_some() {
            return Ok(());
        }
        let [b, f, i] = self.bound(folder, name)?;
        if f == i {
            return Ok(());
        }
        let later = match self.holders(folder, name, [b, f, i])? {
            [Some(x), Some(e)] => {
                self.settling.rivals = Some(([x, e], (folder, name.clone())));
                let later = self.rivals(folder, name, [b, Some(x), Some(e)], round)?;
                self.settling.rivals = None;
                later
            }
            [Some(x), None] if i.is_none() => {
                self.replaced(folder, name, b, (Place::From, x), round)?
            }
            [None, Some(e)] if f.is_none() => {
                self.replaced(folder, name, b, (Place::Into, e), round)?
            }
            _ => None,
        };
        match later {
            Some(round) => self.settling.names[round].push(self.spill, put_name(folder, name)),
            None => Ok(()),
        }
    }

    /// Has each name settled again that two entries hold, since a file has all
    /// its names back where one side holds it; false when none does.
    fn linked(&mut self) -> ContentResult<bool> {
        if !std::mem::take(&mut self.settling.linked) {
            return Ok(false);
        }
        let mut found = false;
        each_key(self.spill, SETTLE, |key| {
            let (folder, name) = (first(&key), self.settled_name(key)?);
            if !self.in_result(folder)? || self.named(folder, &name)?.is_some() {
                return Ok(());
            }
            let bound = self.bound(folder, &name)?;
            if bound[1] != bound[2] {
                if let [Some(_), Some(_)] = self.holders(folder, &name, bound)? {
                    found = true;
                    return self.settle_name(folder, &name);
                }
            }
            Ok(())
        })?;
        Ok(found)
    }

    /// Puts each folder that is inside itself back where the other side holds
    /// it; false when none is.
    fn cycles(&mut self) -> ContentResult<bool> {
        if !std::mem::take(&mut self.settling.moved) {
            return Ok(false);
        }
        let (mut found, mut below) = (false, BTreeSet::new());
        let mut each = |ctx: &mut Self, serial: u64| -> ContentResult<()> {
            if ctx.cycle(serial, &mut below)? {
                found = true;
                below.clear();
            }
            Ok(())
        };
        each_serial(self.spill, MOVED, |serial| each(self, serial))?;
        for serial in self.settling.returned.clone() {
            each(self, serial)?;
        }
        Ok(found)
    }

    /// Puts one folder of a cycle elsewhere, when `serial` is in one. `below`
    /// holds folders known to be below the root.
    fn cycle(&mut self, serial: u64, below: &mut BTreeSet<u64>) -> ContentResult<bool> {
        if self.held(serial)? == Some(Place::Into) {
            return Ok(false);
        }
        let Some(above) = self.above_itself(serial, below)? else {
            return Ok(false);
        };
        let (parent, name) = self.home(Place::From, serial)?;
        let path = join(&self.path_anywhere(parent)?, &name);
        self.type_conflict(path);
        if !self.fixed(serial)? {
            self.hold(serial, Place::Into)?;
            return Ok(true);
        }
        // It is where ours holds it: one of the folders above it is where
        // theirs moved it.
        for folder in above {
            let movable = !self.alone(Place::From, folder)?
                && !self.alone(Place::Into, folder)?
                && !self.fixed(folder)?;
            if movable && self.bound_at(self.into, folder)? != self.bound_at(self.from, folder)? {
                self.hold(folder, Place::From)?;
                return Ok(true);
            }
        }
        Err(ContentError::InvalidRecord("merge folder cycle"))
    }

    /// The folders of the result above `serial` when it is one of them.
    fn above_itself(
        &mut self,
        serial: u64,
        below: &mut BTreeSet<u64>,
    ) -> ContentResult<Option<Vec<u64>>> {
        let root = self.resolver.trees[self.into].root_serial();
        let (mut at, mut above, mut seen) = (serial, Vec::new(), BTreeSet::new());
        loop {
            let place = if self.alone(Place::From, at)? {
                Place::From
            } else if self.alone(Place::Into, at)? {
                Place::Into
            } else {
                match self.held(at)? {
                    Some(place) => place,
                    None if self.marked(MOVED, at)? => Place::From,
                    None => Place::Into,
                }
            };
            at = self.home(place, at)?.0;
            at = self.kept_as(at)?;
            if at == serial {
                return Ok(Some(above));
            }
            if at == root || below.contains(&at) {
                if below.len() > BELOW {
                    below.clear();
                }
                below.insert(serial);
                below.extend(above);
                return Ok(None);
            }
            if !seen.insert(at) {
                return Ok(None);
            }
            above.push(at);
        }
    }

    /// Records the binding of every settled name that the name points of its
    /// folder do not give.
    fn bind(&mut self) -> ContentResult<()> {
        each_key(self.spill, SETTLE, |key| {
            let name = self.settled_name(key)?;
            self.bind_one(first(&key), &name)
        })
    }

    fn bind_one(&mut self, folder: u64, name: &PathName) -> ContentResult<()> {
        if !self.in_result(folder)? {
            // Merged into another folder, where the name is settled too, or
            // not in the result.
            return Ok(());
        }
        let [b, f, i] = self.bound(folder, name)?;
        let binding = match self.named(folder, name)? {
            Some(binding) => binding,
            None if f == i => i,
            None => match self.holders(folder, name, [b, f, i])? {
                [Some(_), Some(_)] => {
                    return Err(ContentError::InvalidRecord("merge name without a decision"))
                }
                [from, into] => from.or(into),
            },
        };
        // The writing pass visits this name, and must not decide it alone.
        let visited = b != f
            && (self.value(self.from, folder)?.is_some()
                || self.target(folder)?.is_some()
                || self.marked(SURVIVE, folder)?);
        if visited || binding != i {
            self.extra(folder, name, binding)?;
        }
        Ok(())
    }
}
