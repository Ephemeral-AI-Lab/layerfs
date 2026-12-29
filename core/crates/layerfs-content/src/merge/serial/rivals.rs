//! Two entries at one name (#355 M1), where the places the merge settled
//! ([`super::settle`]) put them together: which of them the name binds, and
//! where the other goes.

use super::settle::{leaves, left, number, Place, Round, DECIDED};
use super::walk::{is_directory, listing, Ctx};
use crate::error::{ContentError, ContentResult};
use crate::filesystem::name::path::PathName;
use crate::filesystem::tree::directory::read::lookup;
use crate::filesystem::tree::entries::{join, list_directory, EntryFacts};
use crate::filesystem::tree::pages::DirectoryRoot;
use crate::merge::decide::entries::{BASE, OURS, THEIRS};
use crate::merge::plan::spill::{SpillStack, DROP};
use crate::object::ObjectId;

/// A folder of one side, and the base's one it is, or was made again as, on a
/// stack.
fn put_pair(folder: u64, base: Option<u64>) -> Vec<u8> {
    let both = [Some(folder), base].into_iter().flatten();
    both.flat_map(u64::to_be_bytes).collect()
}

fn read_pair(bytes: &[u8]) -> ContentResult<(u64, Option<u64>)> {
    let folder = number(bytes, 0).ok_or(ContentError::InvalidRecord("merge folder"))?;
    Ok((folder, number(bytes, 8)))
}

impl Ctx<'_, '_> {
    /// A folder one side put at a name whose file the other deleted: decided
    /// once, as the two entries it is. Answers the round to do that in, when
    /// this one is too early.
    pub(super) fn replaced(
        &mut self,
        folder: u64,
        name: &PathName,
        b: Option<u64>,
        (place, serial): (Place, u64),
        round: Round,
    ) -> ContentResult<Option<Round>> {
        let Some(b) = b.filter(|b| *b != serial) else {
            return Ok(None);
        };
        let side = self.side(place);
        let (base, entry) = (self.entry(BASE, b)?, self.entry(side, serial)?);
        let is_folder = |entry: Option<EntryFacts>| is_directory(entry.map(|entry| entry.value));
        let Some(held) = entry.filter(|_| !is_folder(base) && is_folder(entry)) else {
            return Ok(None);
        };
        // One both sides hold but an older base does not replaced the file on
        // both.
        let old = self.value(BASE, serial)?.is_some() || !self.shared(Some(serial))?;
        if !old || self.flags(folder, name)? & DECIDED != 0 {
            return Ok(None);
        }
        let path = self.name_path(folder, name)?;
        let entries = match place {
            Place::From => [base, entry, None],
            Place::Into => [base, None, entry],
        };
        let only = self.alone(place, serial)?;
        let goes = self.goes(&path, entries, side)?;
        // A folder the other side deleted may still leave, or be merged with
        // one made again in its place.
        let open = self.target(folder)?.is_none() && self.alone(place, folder)?;
        let then = match goes && only {
            true => leaves(side),
            false if open => left(side),
            false => round,
        };
        if round < then {
            return Ok(Some(then));
        }
        if goes && self.stays(place, base, held, only)? {
            return Ok(None);
        }
        self.flag(folder, name, DECIDED, true)?;
        if self.decide(&path, entries)?.is_none() {
            self.lose(folder, name, place, serial)?;
        }
        Ok(None)
    }

    /// True when `side`'s entry leaves `path` without a conflict: the other
    /// side alone changed it, or a rule gives it the path.
    fn goes(
        &mut self,
        path: &str,
        entries: [Option<EntryFacts>; 3],
        side: usize,
    ) -> ContentResult<bool> {
        let entries = self.by_side(entries);
        let kept = self.decider.gets(&mut self.resolver, path, entries)?;
        Ok(kept.is_some_and(|(kept, _)| kept != side))
    }

    /// Two entries at one name, `from`'s and `into`'s. Answers the round to
    /// settle it in when one of them is a folder that leaves the result without
    /// a conflict, but not in this one.
    pub(super) fn rivals(
        &mut self,
        folder: u64,
        name: &PathName,
        [b, x, e]: [Option<u64>; 3],
        round: Round,
    ) -> ContentResult<Option<Round>> {
        let mut entries = [None; 3];
        for (entry, (side, serial)) in
            entries
                .iter_mut()
                .zip([(BASE, b), (self.from, x), (self.into, e)])
        {
            *entry = match serial {
                Some(serial) => self.entry(side, serial)?,
                None => None,
            };
        }
        let [base, Some(from), Some(into)] = entries else {
            return Err(ContentError::InvalidRecord("merge rival entry"));
        };
        let folders = [from, into].map(|entry| is_directory(Some(entry.value)));
        let alone = [
            self.alone(Place::From, from.serial)?,
            self.alone(Place::Into, into.serial)?,
        ];
        let (is_from, held, only) = match folders {
            [false, false] => {
                let path = self.name_path(folder, name)?;
                self.rival_files(folder, name, &path, entries)?;
                return Ok(None);
            }
            [true, true] if alone == [true; 2] => {
                let path = self.name_path(folder, name)?;
                self.name_decided(folder, name, e)?;
                self.absorb(base, from, into, path)?;
                return Ok(None);
            }
            [true, true] => return self.rival_folders(folder, name, [from, into], alone, round),
            [true, false] => (true, from, alone[0]),
            [false, true] => (false, into, alone[1]),
        };
        // A folder and a file.
        let (place, file) = if is_from {
            (Place::From, into)
        } else {
            (Place::Into, from)
        };
        let path = self.name_path(folder, name)?;
        let side = self.side(place);
        // The base's folder there, when it has one.
        let old = base.filter(|base| is_directory(Some(base.value)));
        let kept = if side == THEIRS
            && self.fixed(file.serial)?
            && !self.alone(place.other(), file.serial)?
        {
            // The file lost its place in theirs. An empty folder gives way to
            // it, unless theirs put that one there.
            let empty = only && old.is_some() && self.empty(place, held.serial)?;
            if !empty || self.firm(place, base, held, false)? {
                self.type_conflict(path);
            } else if round < leaves(side) {
                return Ok(Some(leaves(side)));
            }
            Some(file.serial)
        } else {
            // Against its base folder, a folder with nothing but what was
            // added to it loses to a file without a conflict.
            let firm = !only || old.is_none() || self.firm(place, base, held, false)?;
            let was = base.filter(|_| !firm || old.is_none());
            let entries = [was, Some(from), Some(into)];
            let goes = self.goes(&path, entries, side)?;
            if goes && firm && self.stays(place, base, held, only)? {
                self.type_conflict(path);
                Some(match side == OURS || !only {
                    true => held.serial,
                    false => file.serial,
                })
            } else if goes && only && round < leaves(side) {
                return Ok(Some(leaves(side)));
            } else {
                let decided = self.decide(&path, entries)?;
                decided.and_then(Result::ok).map(|entry| entry.serial)
            }
        };
        for (place, entry) in [(Place::From, from), (Place::Into, into)] {
            if kept != Some(entry.serial) {
                self.lose(folder, name, place, entry.serial)?;
            }
        }
        Ok(None)
    }

    /// Two folders at one name, at least one of them held by both sides.
    fn rival_folders(
        &mut self,
        folder: u64,
        name: &PathName,
        [from, into]: [EntryFacts; 2],
        alone: [bool; 2],
        round: Round,
    ) -> ContentResult<Option<Round>> {
        let entries = [
            (Place::Into, into.serial, alone[1]),
            (Place::From, from.serial, alone[0]),
        ];
        for (place, serial, only) in entries {
            if only && self.empty(place, serial)? {
                let then = leaves(self.side(place));
                if round < then {
                    return Ok(Some(then));
                }
                self.lose(folder, name, place, serial)?;
                return Ok(None);
            }
        }
        let path = self.name_path(folder, name)?;
        self.type_conflict(path);
        for (place, serial, only) in [entries[1], entries[0]] {
            if !only && !self.fixed(serial)? {
                self.hold(serial, place.other())?;
                return Ok(None);
            }
        }
        // One is where ours holds it, and theirs alone holds the other.
        let (place, serial) = if self.from == THEIRS {
            (Place::From, from.serial)
        } else {
            (Place::Into, into.serial)
        };
        self.lose(folder, name, place, serial)?;
        Ok(None)
    }

    /// Two files at one name, one of them there by a rule: decided by their
    /// contents, as two files both sides put there are.
    pub(super) fn rival_files(
        &mut self,
        folder: u64,
        name: &PathName,
        path: &str,
        entries: [Option<EntryFacts>; 3],
    ) -> ContentResult<()> {
        let base = entries[0];
        let entries = self.with_both(entries)?;
        let [_, from, into] = entries;
        let result = self.decide(path, entries)?;
        let result = self.merge_replaced(path, [base, from, into], result)?;
        if let (Some(Ok(kept)), Some(from)) = (result, from) {
            // A serial `into` lacks is written as new with its value.
            if kept.serial == from.serial && self.alone(Place::From, kept.serial)? {
                self.set_held(kept.serial, Place::From)?;
                self.plan.fresh(kept.serial)?;
                self.plan.value(kept.serial, kept.value)?;
            }
        }
        let carrier = self.carrier(result, into)?;
        if let Some(lost) = from.filter(|from| carrier != Some(from.serial)) {
            if self.value(BASE, lost.serial)?.is_none() {
                self.drop_new(lost.serial)?;
            }
        }
        self.name_decided(folder, name, carrier)
    }

    /// An entry that lost its name: one both sides hold goes back to its other
    /// place; a folder one side alone holds leaves the result.
    fn lose(
        &mut self,
        folder: u64,
        name: &PathName,
        place: Place,
        serial: u64,
    ) -> ContentResult<()> {
        self.settle_name(folder, name)?;
        self.flag(folder, name, place.lost(), true)?;
        self.leave(place, serial, (folder, name))
    }

    fn leave(
        &mut self,
        place: Place,
        serial: u64,
        (folder, name): (u64, &PathName),
    ) -> ContentResult<()> {
        let value = self.value(self.side(place), serial)?;
        if self.alone(place, serial)? {
            if is_directory(value) {
                let was = self.bound_in_base(folder, name)?;
                return self.leave_folder(place, serial, was);
            }
            if place == Place::From && self.value(BASE, serial)?.is_none() {
                return self.drop_new(serial);
            }
            return Ok(());
        }
        if !is_directory(value) && self.keeps_own_name(place, serial, (folder, name))? {
            return Ok(());
        }
        self.hold(serial, place.other())
    }

    /// Takes a folder one side alone holds out of the result, with all that
    /// only this side holds in it: `was` is what the base has at its name. What
    /// both sides hold goes back to the other side's place.
    fn leave_folder(&mut self, place: Place, folder: u64, was: Option<u64>) -> ContentResult<()> {
        self.settling.dropped = true;
        let side = self.side(place);
        let mut stack = SpillStack::new(self.spill);
        stack.push(self.spill, put_pair(folder, was))?;
        while let Some(bytes) = stack.pop(self.spill)? {
            let (folder, was) = read_pair(&bytes)?;
            self.mark(DROP, folder)?;
            // The changed names of the base's own folder are reported with it
            // ([`super::keep`]), those of one made again here.
            let ruled = !self.decider.rules.is_empty() && was != Some(folder);
            let old = self.old_listing(was)?;
            let root = self.listed(place, folder)?;
            list_directory(self.reader, root, |name, child| {
                let is_folder = is_directory(self.value(side, child)?);
                let alone = self.alone(place, child)?;
                let was = match is_folder || ruled {
                    true => self.name_of(old, name)?,
                    false => None,
                };
                if let Some(was) = was.filter(|_| ruled && alone && !is_folder) {
                    let path = join(&self.path(side, folder)?, name);
                    self.gone_file(place, &path, was, child)?;
                }
                // `into`'s own files are gone with their folder.
                let gone = alone && !is_folder && place == Place::Into;
                if gone || !self.held_there(place, folder, name, child)? {
                    return Ok(true);
                }
                if alone && is_folder {
                    stack.push(self.spill, put_pair(child, was))?;
                } else {
                    self.leave(place, child, (folder, name))?;
                }
                Ok(true)
            })?;
        }
        Ok(())
    }

    /// The listing of a folder one side holds.
    fn listed(&self, place: Place, folder: u64) -> ContentResult<ObjectId> {
        listing(self.value(self.side(place), folder)?)
            .ok_or(ContentError::InvalidRecord("merge folder listing"))
    }

    /// The listing of the base's folder `was`, when that is one.
    fn old_listing(&self, was: Option<u64>) -> ContentResult<Option<ObjectId>> {
        Ok(match was {
            Some(was) => listing(self.value(BASE, was)?),
            None => None,
        })
    }

    fn name_of(&self, folder: Option<ObjectId>, name: &PathName) -> ContentResult<Option<u64>> {
        match folder {
            Some(root) => lookup(self.reader, DirectoryRoot(root), name),
            None => Ok(None),
        }
    }

    /// True when the result holds `child` at this name of a folder that one side
    /// alone holds.
    fn held_there(
        &mut self,
        place: Place,
        folder: u64,
        name: &PathName,
        child: u64,
    ) -> ContentResult<bool> {
        Ok(self.flags(folder, name)? & place.lost() == 0
            && self.holds(place, folder, name, child)?)
    }

    fn empty(&mut self, place: Place, folder: u64) -> ContentResult<bool> {
        let (root, mut empty) = (self.listed(place, folder)?, true);
        list_directory(self.reader, root, |name, child| {
            empty = !self.held_there(place, folder, name, child)?;
            Ok(empty)
        })?;
        Ok(empty)
    }

    /// True when a rule does not take a folder's name from it, since it would
    /// take away what both sides hold: something in the folder, or the folder
    /// itself, when it has no other place in the result.
    fn stays(
        &mut self,
        place: Place,
        base: Option<EntryFacts>,
        folder: EntryFacts,
        only: bool,
    ) -> ContentResult<bool> {
        if only {
            return self.firm(place, base, folder, true);
        }
        if self.side(place) == OURS && self.came_back(folder.serial)? {
            return Ok(true);
        }
        let above = self.home(place.other(), folder.serial)?.0;
        Ok(!self.keep_folder(place.other(), above)?)
    }

    /// True when a folder one side alone holds keeps more than what that side
    /// added to it: it is a base folder moved there, or below it the merge
    /// keeps an entry of the base moved there or a file with another content
    /// than the base has at its name, whether the side changed or replaced it.
    /// With `both`, only what both sides hold counts, and no name only added to
    /// a file.
    fn firm(
        &mut self,
        place: Place,
        base: Option<EntryFacts>,
        folder: EntryFacts,
        both: bool,
    ) -> ContentResult<bool> {
        let old = self.value(BASE, folder.serial)?.is_some();
        let base = base.map(|base| base.serial);
        if !both && old && base != Some(folder.serial) {
            return Ok(true);
        }
        let mut stack = SpillStack::new(self.spill);
        stack.push(self.spill, put_pair(folder.serial, base))?;
        let mut firm = false;
        while let Some(bytes) = stack.pop(self.spill)?.filter(|_| !firm) {
            let (folder, base) = read_pair(&bytes)?;
            let (side, root) = (self.side(place), self.listed(place, folder)?);
            let old = self.old_listing(base)?;
            let ctx = &mut *self;
            list_directory(ctx.reader, root, |name, child| {
                let was = ctx.name_of(old, name)?;
                // Most names the base has are gone with the folder, and need no more.
                if was.is_some() && !ctx.held_there(place, folder, name, child)? {
                    return Ok(true);
                }
                let Some(kept) = ctx.entry(side, child)? else {
                    return Err(ContentError::InvalidRecord("merge kept entry"));
                };
                let is_folder = is_directory(Some(kept.value));
                let (base, shared) = (ctx.value(BASE, child)?, !ctx.alone(place, child)?);
                // A file only added needs no more: a folder can have very many.
                let added = base.is_none() && was.is_none() && !shared && !is_folder;
                if added || !ctx.held_there(place, folder, name, child)? {
                    return Ok(true);
                }
                firm = match (base, was) {
                    _ if both => {
                        shared
                            && (is_folder || !ctx.keeps_own_name(place, child, (folder, name))?)
                    }
                    (Some(_), _) if is_folder => shared || was != Some(child),
                    // New to an older base, and moved by one of the sides.
                    (None, _) if shared => true,
                    (Some(base), _) => {
                        base.content_root != kept.value.content_root
                            || !ctx.keeps_own_name(place, child, (folder, name))?
                    }
                    (None, Some(was)) if !is_folder => {
                        let path = join(&ctx.path(side, folder)?, name);
                        let was = ctx.entry(BASE, was)?;
                        ctx.decider
                            .keeps(&mut ctx.resolver, &path, was, kept, side)?
                    }
                    (None, _) => false,
                };
                if is_folder && !firm {
                    stack.push(ctx.spill, put_pair(child, was))?;
                }
                Ok(!firm)
            })?;
        }
        Ok(firm)
    }

    /// True when a file bound at one name of `folder` has another one there
    /// already in the base: this name is only added to it.
    fn keeps_own_name(
        &mut self,
        place: Place,
        serial: u64,
        (folder, name): (u64, &PathName),
    ) -> ContentResult<bool> {
        if self.value(BASE, serial)?.is_none() {
            return Ok(false);
        }
        let (parent, own) = self.bound_at(BASE, serial)?;
        Ok((parent, &own) != (folder, name)
            && self.name_in(self.side(place), parent, &own)? == Some(serial))
    }
}
