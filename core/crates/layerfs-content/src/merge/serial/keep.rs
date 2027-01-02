//! What stays of the entries one side deleted and the other changed
//! (#355 M1): whether the result keeps each, decided before the places are
//! settled ([`super::settle`]), and its contents, decided after.
//!
//! - A file the rules keep stays where the side that changed it holds it.
//! - A folder stays when the merge keeps a name of what changed in it, or when
//!   the other side made a folder again at its place: the two are merged.
//! - A folder kept whole keeps every name: those the other side only deleted
//!   with it, and those whose content did not change. A changed file that a
//!   rule gives to its deletion goes.

use super::names::{Listing, Mode, PathSlot};
use super::places::each_key;
use super::settle::{Place, LOST_FROM, LOST_INTO};
use super::walk::{is_directory, listing, Change, Ctx};
use crate::compare::tree::{binding_changes, same_value};
use crate::compare::DifferenceWork;
use crate::error::{ContentError, ContentResult};
use crate::filesystem::name::path::PathName;
use crate::filesystem::tree::entries::{join, EntryFacts};
use crate::merge::decide::entries::{split, BASE};
use crate::merge::plan::codec::{put_entry, Cursor};
use crate::merge::plan::spill::{
    single, Run, RunReader, RunWriter, ABSORB, BOUND, DROP, LEFT, REVIVE_ALL, SURVIVE,
};
use crate::object::inode_leaf::InodeKind;

/// One entry a side deleted and the other, `place`'s, changed.
fn put_deleted(place: Place, b: &EntryFacts, kept: &EntryFacts) -> Vec<u8> {
    let mut bytes = vec![place as u8];
    put_entry(&mut bytes, b);
    put_entry(&mut bytes, kept);
    bytes
}

fn read_deleted(bytes: &[u8]) -> ContentResult<(Place, EntryFacts, EntryFacts)> {
    let mut cursor = Cursor(bytes);
    let place = match cursor.byte()? {
        1 => Place::From,
        2 => Place::Into,
        _ => return Err(ContentError::InvalidRecord("merge deferred change")),
    };
    let (b, kept) = (cursor.entry()?, cursor.entry()?);
    cursor.end()?;
    Ok((place, b, kept))
}

impl Ctx<'_, '_> {
    /// Leaves what one side deleted and the other changed until every change
    /// is read: a folder as a record, a file in the run.
    pub(super) fn defer(&self, files: &mut RunWriter, c: Change) -> ContentResult<()> {
        let (place, b, kept) = match (c.b, c.f, c.i) {
            (Some(b), Some(f), None) => (Place::From, b, f),
            (Some(b), None, Some(i)) => (Place::Into, b, i),
            _ => return Err(ContentError::InvalidRecord("merge deferred change")),
        };
        let folder = is_directory(Some(kept));
        let [b, kept] = [b, kept].map(|value| EntryFacts {
            serial: c.serial,
            value,
        });
        let bytes = put_deleted(place, &b, &kept);
        if folder {
            return self.spill.insert(LEFT, single(c.serial), bytes);
        }
        files.push(self.spill, &bytes)
    }

    fn left(&self, key: [u8; 32]) -> ContentResult<(Place, EntryFacts, EntryFacts)> {
        let bytes = self.spill.get(LEFT, key)?;
        read_deleted(&bytes.ok_or(ContentError::InvalidRecord("merge deferred change"))?)
    }

    /// Gives each entry one side deleted and the other changed its place when
    /// the result keeps it. Reuse this run until [`Self::contents`] consumes it.
    pub(super) fn deleted(&mut self, files: Run) -> ContentResult<()> {
        each_key(self.spill, LEFT, |key| {
            let (place, b, kept) = self.left(key)?;
            self.deleted_folder(place, b, kept)
        })?;
        let mut entries = RunReader::new(files, false);
        while let Some(bytes) = entries.next(self.spill)? {
            let (place, b, kept) = read_deleted(bytes)?;
            self.deleted_file(place, b, kept)?;
        }
        Ok(())
    }

    fn deleted_folder(
        &mut self,
        place: Place,
        b: EntryFacts,
        kept: EntryFacts,
    ) -> ContentResult<()> {
        let s = kept.serial;
        if self.absorbed(s)? {
            return Ok(());
        }
        let whole = match place {
            Place::From => self.revived(s)?,
            Place::Into => self.whole(place, s)?,
        };
        if whole {
            // Kept with all it holds.
            return self.changed_names(place, b, kept, None).map(|_| ());
        }
        let path = self.path(self.side(place), s)?;
        let keeps = self.changed_names(place, b, kept, Some(&path))?;
        let [side, other] = [place, place.other()].map(|place| self.side(place));
        let home = self.home(place, s)?;
        let renewed = match self.instead(place, s, &home, &path)? {
            Some((_, there)) if is_directory(Some(there.value)) => {
                self.value(side, there.serial)?.is_none()
                    && self.value(other, there.serial)?.is_some()
            }
            _ => false,
        };
        let changed = b.value.content_root != kept.value.content_root
            || !self.same_but_time(b.value, kept.value)?;
        if keeps || (renewed && changed) {
            self.keep_folder(place, s)?;
        }
        Ok(())
    }

    /// True when the merge keeps a name that one side changed in a folder the
    /// other deleted: at `path`, none for a folder that is kept whole. Folders
    /// at these names are settled once the result holds the folder.
    fn changed_names(
        &mut self,
        place: Place,
        b: EntryFacts,
        kept: EntryFacts,
        path: Option<&str>,
    ) -> ContentResult<bool> {
        let (side, reader) = (self.side(place), self.reader);
        let mut work = DifferenceWork::default();
        let mut keeps = false;
        binding_changes(
            reader,
            Some(b.value.content_root),
            Some(kept.value.content_root),
            &mut work,
            |name, was, now| {
                let Some(now) = now else {
                    return Ok(());
                };
                let elsewhere = self.held(now)?.is_some_and(|held| held != place);
                let path = path.filter(|_| !keeps && !elsewhere);
                let Some(was) = was else {
                    // Only added, which needs no more reading: a folder can
                    // have very many of them.
                    keeps |= path.is_some();
                    return Ok(());
                };
                let entry = self
                    .entry(side, now)?
                    .ok_or(ContentError::InvalidRecord("merge kept entry"))?;
                let folder = is_directory(Some(entry.value));
                if folder {
                    self.settle_name(kept.serial, name)?;
                }
                let Some(path) = path else {
                    return Ok(());
                };
                if folder || self.shared(Some(now))? {
                    keeps = true;
                    return Ok(());
                }
                let was = self.entry(BASE, was)?;
                let path = join(path, name);
                keeps = self
                    .decider
                    .keeps(&mut self.resolver, &path, was, entry, side)?;
                Ok(())
            },
        )?;
        self.work.add(work);
        Ok(keeps)
    }

    fn deleted_file(&mut self, place: Place, b: EntryFacts, kept: EntryFacts) -> ContentResult<()> {
        let s = kept.serial;
        let side = self.side(place);
        let (home, path) = self.file_decision_home(place, kept)?;
        let (parent, name) = home.clone();
        let named = self.name_in(BASE, parent, &name)?;
        let own = named == Some(s);
        if place == Place::From
            && self.marked(REVIVE_ALL, s)?
            && !own
            && self.base_place(side, s)?.is_none()
        {
            // Kept where `from` moved it.
            return Ok(());
        }
        let there = self.instead(place, s, &home, &path)?;
        // A file the other side put at this name of a folder both hold.
        let rival = match there.filter(|(_, there)| !is_directory(Some(there.value))) {
            Some((folder, there)) if folder == parent => named != Some(there.serial),
            _ => false,
        };
        if place == Place::Into && rival && own {
            // Decided at the name, which `from` changed.
            return Ok(());
        }
        if (rival && own)
            || self
                .decider
                .keeps(&mut self.resolver, &path, Some(b), kept, side)?
        {
            self.set_held(s, place)?;
            self.keep_folder(place, parent)?;
            self.settle_name(parent, &name)?;
            if !(rival && own) && kept.value.namespace_ref_count > 1 {
                let home_folder = self.kept_as(parent)?;
                let paths = self.all_paths(side, s)?;
                for link in paths.iter() {
                    let (parent_path, link_name) = split(link);
                    let link_parent = self.at(side, parent_path)?;
                    let folder = self.kept_as(link_parent)?;
                    let link_name = PathName::new(link_name)?;
                    if folder == home_folder && link_name == name {
                        continue;
                    }
                    let other_bound = match place {
                        Place::From => self.bound(folder, &link_name)?[2],
                        Place::Into => self.bound(folder, &link_name)?[1],
                    };
                    if other_bound.is_none()
                        && self
                            .instead(place, s, &(link_parent, link_name.clone()), link)?
                            .is_none()
                    {
                        self.keep_folder(place, link_parent)?;
                        self.settle_name(link_parent, &link_name)?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Where `place`'s side holds and decides a file: when `/.lww` matches any
    /// hard link of a multi-linked file, the highest-precedence matching link;
    /// otherwise its base name when still bound there, else its first BFS link.
    fn file_decision_home(
        &mut self,
        place: Place,
        file: EntryFacts,
    ) -> ContentResult<((u64, PathName), String)> {
        let side = self.side(place);
        if !self.decider.rules.is_empty()
            && file.value.kind != InodeKind::Directory
            && file.value.namespace_ref_count > 1
        {
            let paths = self.all_paths(side, file.serial)?;
            if let Some((matched, _)) = self.decider.rules.matching_any(&paths) {
                let matched = matched.to_owned();
                let (parent_path, name) = split(&matched);
                let parent = self.at(side, parent_path)?;
                let name = PathName::new(name)?;
                return Ok(((parent, name), matched));
            }
        }
        let home = self.file_home(place, file)?;
        let path = join(&self.path(side, home.0)?, &home.1);
        Ok((home, path))
    }

    /// Where `place`'s side holds a file: at its base name when it still binds
    /// it there, whatever other names it gave the file.
    fn file_home(&mut self, place: Place, file: EntryFacts) -> ContentResult<(u64, PathName)> {
        if file.value.namespace_ref_count > 1 {
            let (parent, name) = self.bound_at(BASE, file.serial)?;
            if self.name_in(self.side(place), parent, &name)? == Some(file.serial) {
                return Ok((parent, name));
            }
        }
        self.home(place, file.serial)
    }

    /// What the other side binds where `place`'s side alone holds `serial`, and
    /// the folder it is in there: at that name of the same folder, or of the one
    /// merged with it, or, when the other side deleted that folder too, at the
    /// same path.
    fn instead(
        &mut self,
        place: Place,
        serial: u64,
        (parent, name): &(u64, PathName),
        path: &str,
    ) -> ContentResult<Option<(u64, EntryFacts)>> {
        let other = self.side(place.other());
        let folder = match place {
            Place::From => self.kept_as(*parent)?,
            Place::Into => self
                .target(*parent)?
                .map_or(*parent, |(absorbed, _)| absorbed),
        };
        if self.value(other, folder)?.is_some() {
            let there = match self.name_in(other, folder, name)? {
                Some(there) => self.entry(other, there)?,
                None => None,
            };
            return Ok(there.map(|there| (folder, there)));
        }
        if self
            .resolver
            .entry(BASE, path)?
            .is_none_or(|base| base.serial != serial)
        {
            return Ok(None);
        }
        let Some(there) = self.resolver.entry(other, path)? else {
            return Ok(None);
        };
        Ok(Some((self.at(other, split(path).0)?, there)))
    }

    /// The contents of what one side deleted and the other changed, now that
    /// it is known what the result holds. Returns the files kept whole, whose
    /// contents are decided where they are written.
    pub(super) fn contents(&mut self, files: Run) -> ContentResult<Run> {
        each_key(self.spill, LEFT, |key| {
            let (place, b, kept) = self.left(key)?;
            self.kept_names(place, b, kept)
        })?;
        let mut whole = RunWriter::new(self.spill);
        let mut entries = RunReader::new(files, true);
        while let Some(bytes) = entries.next(self.spill)? {
            let (place, b, kept) = read_deleted(bytes)?;
            let (home, path) = self.file_decision_home(place, kept)?;
            if self.held(kept.serial)? == Some(place) {
                self.kept_file(place, &home, &path, b, kept)?;
            } else if !self.made_again(place, &home, &path, b, kept)?
                && !self.ruled_out(place, &home, &path, b, kept)?
                && place == Place::From
                && self.marked(REVIVE_ALL, kept.serial)?
            {
                whole.push(self.spill, bytes)?;
            }
            let linked = kept.value.namespace_ref_count > 1 && place == Place::From;
            if linked && self.held(kept.serial)? == Some(place) {
                // Whatever one of its names was decided to bind, another can
                // bind the file: it then has its value.
                self.resurrect(kept.serial, None)?;
            }
        }
        whole.finish(self.spill)
    }

    /// Decides the names one side changed in a folder the other deleted and
    /// did not make again.
    fn kept_names(&mut self, place: Place, b: EntryFacts, kept: EntryFacts) -> ContentResult<()> {
        let s = kept.serial;
        if self.marked(ABSORB, s)? || self.target(s)?.is_some() {
            return Ok(());
        }
        if !self.in_result(s)? {
            return self.gone_names(place, b, kept);
        }
        let root = Some(kept.value.content_root);
        let mut names = Listing {
            target: s,
            base: listing(Some(b.value)),
            from: root.filter(|_| place == Place::From),
            into: root.filter(|_| place == Place::Into),
            path: PathSlot::Name(self.side(place), s),
            whole: match place {
                Place::From => self.revived(s)?,
                Place::Into => !self.marked(SURVIVE, s)?,
            },
        };
        self.names(&mut names, Mode::Decide)
    }

    /// The names one side changed in a folder that is not in the result: a file
    /// that a rule gives to its deletion is reported, and one `from` made is
    /// left unbound, unless it left with the folder.
    fn gone_names(&mut self, place: Place, b: EntryFacts, kept: EntryFacts) -> ContentResult<()> {
        let side = self.side(place);
        let unbinds = place == Place::From && !self.marked(DROP, kept.serial)?;
        let path = match self.decider.rules.is_empty() {
            true => None,
            false => Some(self.path(side, kept.serial)?),
        };
        let (reader, mut work) = (self.reader, DifferenceWork::default());
        binding_changes(
            reader,
            Some(b.value.content_root),
            Some(kept.value.content_root),
            &mut work,
            |name, was, now| {
                let Some(now) = now.filter(|_| path.is_some() || unbinds) else {
                    return Ok(());
                };
                if !self.alone(place, now)? {
                    return Ok(());
                }
                if let (Some(path), Some(was)) = (&path, was) {
                    self.gone_file(place, &join(path, name), was, now)?;
                }
                match unbinds && self.value(BASE, now)?.is_none() {
                    true => self.drop_new(now),
                    false => Ok(()),
                }
            },
        )?;
        self.work.add(work);
        Ok(())
    }

    /// Reports what one side has at a name of the base's `was`, and the result
    /// has not, when a rule gave it to its deletion.
    pub(super) fn gone_file(
        &mut self,
        place: Place,
        path: &str,
        was: u64,
        now: u64,
    ) -> ContentResult<()> {
        let (was, entry) = (self.entry(BASE, was)?, self.entry(self.side(place), now)?);
        let entries = match place {
            Place::From => [was, entry, None],
            Place::Into => [was, None, entry],
        };
        let lww_path = match entry {
            Some(entry) if was.is_some_and(|was| was.serial == entry.serial) => {
                self.rule_path(self.side(place), entry.serial, path)?
            }
            _ => path.to_owned(),
        };
        let ordered = self.by_side(entries);
        let kept = self.decider.gets(&mut self.resolver, &lww_path, ordered)?;
        let other = self.side(place.other());
        if kept.is_some_and(|(kept, rule)| kept == other && rule.is_some()) {
            self.decide(&lww_path, entries)?;
        }
        Ok(())
    }

    /// A file one side changed and the other deleted, where the result keeps
    /// it: decided against the deletion, unless its name decided it already.
    fn kept_file(
        &mut self,
        place: Place,
        (parent, name): &(u64, PathName),
        path: &str,
        b: EntryFacts,
        kept: EntryFacts,
    ) -> ContentResult<()> {
        let s = kept.serial;
        let folder = self.kept_as(*parent)?;
        let lost = self.flags(folder, name)?;
        if !self.in_result(folder)? || lost & place.lost() != 0 {
            return Ok(());
        }
        let from = place == Place::From;
        let [was, f, i] = self.bound(folder, name)?;
        let own = was == Some(s);
        let named = self.named(folder, name)?;
        if let Some(decided) = named {
            // Decided against what the other side put at its name. One moved
            // there, onto another file, is still to be decided.
            let there = if from { i } else { f };
            let rival = there.is_some() && there != was;
            if own || rival || decided != Some(s) || self.plan.given(s)? {
                return Ok(());
            }
        }
        let value = if own && lost & (LOST_FROM | LOST_INTO) != 0 {
            // Kept against what the other side put there.
            Some(kept.value)
        } else {
            let [f, i] = [from, !from].map(|here| here.then_some(kept));
            let result = self.decide(path, [Some(b), f, i])?;
            let change = Change {
                serial: s,
                b: Some(b.value),
                f: f.map(|f| f.value),
                i: i.map(|i| i.value),
            };
            self.result_value(change, result, None)?
        };
        match value {
            Some(value) if from => {
                self.plan.fresh(s)?;
                self.plan.value(s, value)
            }
            Some(value) if same_value(&value, &kept.value) => Ok(()),
            Some(value) => self.plan.value(s, value),
            // Its content did not change, but it was moved there.
            None if named.is_some() => Ok(()),
            None => self.name_decided(folder, name, None),
        }
    }

    /// True for a file one side changed that a rule gives to its deletion, or
    /// to the folder the other side put there, which is reported: a folder kept
    /// whole loses it.
    fn ruled_out(
        &mut self,
        place: Place,
        home: &(u64, PathName),
        path: &str,
        b: EntryFacts,
        kept: EntryFacts,
    ) -> ContentResult<bool> {
        let side = self.side(place);
        if self.decider.rules.matching(path).is_none()
            || self
                .decider
                .keeps(&mut self.resolver, path, Some(b), kept, side)?
        {
            return Ok(false);
        }
        let there = self.instead(place, kept.serial, home, path)?;
        let there = there.map(|(_, there)| there);
        let reported = self.decider.lww.len();
        let entries = match place {
            Place::From => [Some(b), Some(kept), there],
            Place::Into => [Some(b), there, Some(kept)],
        };
        self.decide(path, entries)?;
        if self.decider.lww.len() == reported {
            // Its content did not change.
            return Ok(false);
        }
        if kept.value.namespace_ref_count > 1 {
            let home_folder = self.kept_as(home.0)?;
            let paths = self.all_paths(side, kept.serial)?;
            for link in paths.iter() {
                let (parent_path, name) = split(link);
                let parent = self.at(side, parent_path)?;
                let folder = self.kept_as(parent)?;
                let name = PathName::new(name)?;
                if there.is_some() && folder == home_folder && name == home.1 {
                    continue;
                }
                let other_bound = match place {
                    Place::From => self.bound(folder, &name)?[2],
                    Place::Into => self.bound(folder, &name)?[1],
                };
                if self.in_result(folder)?
                    && self.named(folder, &name)?.is_none()
                    && other_bound.is_none()
                {
                    self.name_decided(folder, &name, None)?;
                    self.settle_name(folder, &name)?;
                }
            }
        } else if there.is_none() {
            let (folder, name) = (self.kept_as(home.0)?, &home.1);
            if self.in_result(folder)? && self.named(folder, name)?.is_none() {
                self.name_decided(folder, name, None)?;
                self.settle_name(folder, name)?;
            }
        }
        Ok(true)
    }

    /// A file one side changed besides its content, which the other made again
    /// together with its folder: the change is merged into the new file. False
    /// where the other side has no file, or only the base's own, which this
    /// side replaced.
    fn made_again(
        &mut self,
        place: Place,
        home: &(u64, PathName),
        path: &str,
        b: EntryFacts,
        kept: EntryFacts,
    ) -> ContentResult<bool> {
        let there = self.instead(place, kept.serial, home, path)?;
        let Some((parent, there)) = there.filter(|(_, there)| !is_directory(Some(there.value)))
        else {
            return Ok(false);
        };
        // The base's own can also be in a folder made again, put back there: it
        // is the one the base has at this name.
        let (folder, name) = (self.kept_as(home.0)?, &home.1);
        let own = [
            self.bound_in_base(folder, name)?,
            self.name_in(BASE, parent, name)?,
        ];
        if own.contains(&Some(there.serial)) {
            return Ok(false);
        }
        let named = self.name_in(self.side(place), parent, name)?.is_some()
            || self.named(parent, name)?.is_some();
        if named || !self.in_result(parent)? {
            // Decided at its name, but for one of another folder, which the
            // other side moved there.
            return Ok(self.kept_as(parent)? == folder);
        }
        let entries = match place {
            Place::From => [b, kept, there],
            Place::Into => [b, there, kept],
        };
        self.set_held(kept.serial, place)?;
        self.rival_files(parent, name, path, entries.map(Some))?;
        self.settle_name(parent, name)?;
        Ok(true)
    }

    /// The files `from` changed in what the merge keeps whole although `into`
    /// deleted it: each is decided as an edit against a deletion, where one of
    /// its names is written.
    pub(super) fn whole_files(&mut self, whole: Run) -> ContentResult<()> {
        let mut entries = RunReader::new(whole, true);
        while let Some(bytes) = entries.next(self.spill)? {
            let (_, b, f) = read_deleted(bytes)?;
            if !self.marked(BOUND, f.serial)?
                || self.plan.given(f.serial)?
                || self.held(f.serial)? == Some(Place::From)
            {
                continue;
            }
            let path = self.decision_path(self.from, f.serial)?;
            let value = match self.decide(&path, [Some(b), Some(f), None])? {
                Some(Ok(kept)) => kept.value,
                Some(Err((_, written))) => written,
                None => f.value,
            };
            self.plan.fresh(f.serial)?;
            self.plan.value(f.serial, value)?;
        }
        Ok(())
    }
}
