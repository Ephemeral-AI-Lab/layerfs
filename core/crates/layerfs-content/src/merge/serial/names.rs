//! Name points (#355 M1): the names a directory's listing changed on the
//! `from` side, merged into the `into` side's listing of the same directory.
//!
//! At each name, `b`, `f` and `i` are what the base, `from` and `into`
//! listings bind there. `into` binding what `from` binds changes nothing.
//! `into` binding what the base bound takes `from`'s binding: a name `from`
//! added, a serial `from` moved away, a serial `from` deleted, or a
//! replacement. A replacement of a file `into` changed in place, and every
//! name both sides rebound, is decided by the entries the name binds; two
//! directories at one name that each side alone holds are merged by name into
//! `into`'s (`from`'s is *absorbed*). A name that needs to know where another
//! folder ends is settled with the folders ([`super::settle`]). The deciding
//! pass records each decision under its name; the writing pass reads them
//! back.

use std::collections::HashMap;

use super::settle::Place;
use super::walk::{is_directory, listing, same, Ctx};
use crate::compare::tree::binding_changes;
use crate::compare::DifferenceWork;
use crate::error::{ContentError, ContentResult};
use crate::filesystem::name::path::PathName;
use crate::filesystem::tree::directory::read::lookup;
use crate::filesystem::tree::entries::{join, list_directory, EntryFacts};
use crate::filesystem::tree::pages::DirectoryRoot;
use crate::merge::decide::entries::BASE;
use crate::merge::plan::rows::ChangeWriter;
use crate::merge::plan::spill::{
    first, placed, single, ABSORB, BOUND, DONE, DROP, EXTRA, MOVED, NAMED, REVIVE_ALL, TARGET,
};
use crate::object::inode_leaf::InodeValue;
use crate::object::ObjectId;

/// Names read together.
const BATCH: usize = 256;

/// What a pass over a listing does.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Mode {
    /// Decides and records.
    Decide,
    /// Records what `from` put into a directory `into` deleted: its names are
    /// decided once it is known what the result holds of it.
    Note,
    /// Writes the directory's header.
    Emit,
}

/// A directory's path, named only when a rule needs it.
pub(super) enum PathSlot {
    Known(String),
    Name(usize, u64),
}

/// One directory's three listings; the header is written for `target`.
pub(super) struct Listing {
    pub(super) target: u64,
    pub(super) base: Option<ObjectId>,
    pub(super) from: Option<ObjectId>,
    pub(super) into: Option<ObjectId>,
    pub(super) path: PathSlot,
    /// True for a directory one side deleted that is kept with all it holds:
    /// it keeps a name whose content did not change.
    pub(super) whole: bool,
}

/// Values of the serials one batch of names binds, by side.
#[derive(Default)]
struct Values {
    b: HashMap<u64, Option<InodeValue>>,
    f: HashMap<u64, Option<InodeValue>>,
    i: HashMap<u64, Option<InodeValue>>,
}

impl Values {
    fn get(map: &HashMap<u64, Option<InodeValue>>, serial: Option<u64>) -> Option<InodeValue> {
        serial.and_then(|serial| map.get(&serial).copied().flatten())
    }

    fn entry(map: &HashMap<u64, Option<InodeValue>>, serial: Option<u64>) -> Option<EntryFacts> {
        let serial = serial?;
        Self::get(map, Some(serial)).map(|value| EntryFacts { serial, value })
    }
}

/// One changed name: what the base, `from` and `into` bind there.
type Name = (PathName, Option<u64>, Option<u64>, Option<u64>);

/// A binding as its record holds it: a flag, then the serial bound.
fn put_binding(binding: Option<u64>) -> Vec<u8> {
    match binding {
        None => vec![0],
        Some(serial) => {
            let mut out = vec![1];
            out.extend_from_slice(&serial.to_be_bytes());
            out
        }
    }
}

/// The binding at the front of a record, and what follows it.
fn read_binding(bytes: &[u8]) -> ContentResult<(Option<u64>, &[u8])> {
    match bytes {
        [0, rest @ ..] => Ok((None, rest)),
        [1, rest @ ..] if rest.len() >= 8 => {
            let (serial, rest) = rest.split_at(8);
            let serial = u64::from_be_bytes(serial.try_into().expect("eight bytes"));
            Ok((Some(serial), rest))
        }
        _ => Err(ContentError::InvalidRecord("merge binding record")),
    }
}

impl Ctx<'_, '_> {
    /// One pass over a listing's changed names.
    pub(super) fn names(&mut self, listing: &mut Listing, mode: Mode) -> ContentResult<()> {
        let mut out = (mode == Mode::Emit).then(|| ChangeWriter::new(listing.target));
        let mut extras = match mode {
            Mode::Emit => self.extras(listing.target)?,
            Mode::Decide | Mode::Note => Vec::new(),
        }
        .into_iter()
        .peekable();
        let mut batch: Vec<(PathName, Option<u64>, Option<u64>)> = Vec::new();
        let mut work = DifferenceWork::default();
        let reader = self.reader;
        if listing.base.is_some() || listing.from.is_some() {
            let mut stopped = false;
            let walked = binding_changes(
                reader,
                listing.base,
                listing.from,
                &mut work,
                |name, was, now| {
                    batch.push((name.clone(), was, now));
                    if batch.len() == BATCH {
                        let names = self.read_names(listing, std::mem::take(&mut batch))?;
                        self.name_batch(listing, mode, names, &mut out, &mut extras)?;
                        if self.rerun {
                            stopped = true;
                            return Err(ContentError::InvalidRecord("merge rerun"));
                        }
                    }
                    Ok(())
                },
            );
            if !stopped {
                walked?;
            }
        }
        if self.rerun {
            // Stopped for a walk of ours: nothing after the trigger runs.
            self.work.add(work);
            return Ok(());
        }
        let names = self.read_names(listing, batch)?;
        self.name_batch(listing, mode, names, &mut out, &mut extras)?;
        self.work.add(work);
        if self.rerun {
            return Ok(());
        }
        if let Some(mut out) = out {
            for (name, binding) in extras {
                self.write_name(&mut out, &name, binding)?;
            }
            if !out.is_empty() || listing.into.is_none() {
                out.finish(self.spill, &mut self.plan.counts)?;
                self.spill
                    .insert(DONE, single(listing.target), Vec::new())?;
            }
        }
        Ok(())
    }

    /// Writes one name of a header. A resurrected serial that no header binds
    /// is not written.
    pub(super) fn write_name(
        &self,
        out: &mut ChangeWriter,
        name: &PathName,
        binding: Option<u64>,
    ) -> ContentResult<()> {
        if let Some(serial) = binding.filter(|_| self.settling.resurrects) {
            let key = single(serial);
            if self.spill.get(REVIVE_ALL, key)?.is_some() && self.spill.get(BOUND, key)?.is_none() {
                self.spill.insert(BOUND, key, Vec::new())?;
            }
        }
        out.push(self.spill, name, binding)
    }

    /// Adds what `into` binds at each name.
    fn read_names(
        &self,
        listing: &Listing,
        batch: Vec<(PathName, Option<u64>, Option<u64>)>,
    ) -> ContentResult<Vec<Name>> {
        batch
            .into_iter()
            .map(|(name, b, f)| {
                let i = match listing.into {
                    Some(root) => lookup(self.reader, DirectoryRoot(root), &name)?,
                    None => None,
                };
                Ok((name, b, f, i))
            })
            .collect()
    }

    fn name_values(&self, names: &[Name]) -> ContentResult<Values> {
        let mut serials: Vec<u64> = names
            .iter()
            .flat_map(|(_, b, f, i)| [*b, *f, *i])
            .flatten()
            .collect();
        serials.sort_unstable();
        serials.dedup();
        let mut values = Values::default();
        for (side, map) in [
            (crate::merge::decide::entries::BASE, &mut values.b),
            (self.from, &mut values.f),
            (self.into, &mut values.i),
        ] {
            for (serial, value) in serials.iter().zip(self.values(side, &serials)?) {
                map.insert(*serial, value);
            }
        }
        Ok(values)
    }

    fn name_batch(
        &mut self,
        listing: &mut Listing,
        mode: Mode,
        names: Vec<Name>,
        out: &mut Option<ChangeWriter>,
        extras: &mut std::iter::Peekable<std::vec::IntoIter<(PathName, Option<u64>)>>,
    ) -> ContentResult<()> {
        if names.is_empty() {
            return Ok(());
        }
        let values = self.name_values(&names)?;
        for (name, b, f, i) in names {
            if self.rerun {
                return Ok(());
            }
            match (mode, out.as_mut()) {
                (Mode::Decide, _) => self.decide_name(listing, &name, [b, f, i], &values)?,
                (Mode::Note, _) => {
                    if let Some(added) = f {
                        self.added(listing.target, &name, added, &values)?;
                    }
                }
                (Mode::Emit, Some(out)) => {
                    let mut given = None;
                    while let Some((extra, _)) = extras.peek() {
                        if extra.as_bytes() > name.as_bytes() {
                            break;
                        }
                        let (extra, binding) = extras.next().expect("peeked");
                        if extra.as_bytes() == name.as_bytes() {
                            given = Some(binding);
                            break;
                        }
                        self.write_name(out, &extra, binding)?;
                    }
                    let result = match given {
                        Some(binding) => binding,
                        None => self.result_name(listing, &name, [b, f, i], &values)?,
                    };
                    let changed = match listing.into {
                        Some(_) => result != i,
                        None => result.is_some(),
                    };
                    if changed {
                        self.write_name(out, &name, result)?;
                    }
                }
                (Mode::Emit, None) => {
                    return Err(ContentError::InvalidRecord("merge directory writer"))
                }
            }
        }
        Ok(())
    }

    /// Deciding pass at one name.
    fn decide_name(
        &mut self,
        listing: &mut Listing,
        name: &PathName,
        [b, f, i]: [Option<u64>; 3],
        values: &Values,
    ) -> ContentResult<()> {
        if i == f {
            return Ok(());
        }
        if i == b {
            if let Some(added) = f {
                self.added(listing.target, name, added, values)?;
            }
            if let Some(c) = b {
                // A folder `into` changed, or a folder put there, is settled
                // with the folders.
                let changed = Values::get(&values.i, Some(c));
                let files = f.is_some()
                    && !is_directory(changed)
                    && !is_directory(Values::get(&values.f, f));
                let deleted = Values::get(&values.f, Some(c)).is_none();
                if deleted && files && !same(changed, Values::get(&values.b, Some(c))) {
                    if !self.decider.rules.is_empty()
                        && changed.is_some_and(|v| v.namespace_ref_count > 1)
                    {
                        let into_path = join(&self.path(self.into, listing.target)?, name);
                        if self.rule_path(self.into, c, &into_path)? != into_path {
                            self.name_decided(listing.target, name, f)?;
                            return Ok(());
                        }
                    }
                    return self.collide(listing, name, [b, f, i], values, false);
                }
                let target = self.target(listing.target)?;
                if target.is_some_and(|(_, base)| base != Some(listing.target)) {
                    // `into` put it back into a folder it moved or made again.
                    self.settle_name(listing.target, name)?;
                }
            }
            return Ok(());
        }
        self.collide(listing, name, [b, f, i], values, true)
    }

    /// A name both sides rebound, or a replacement of a changed file:
    /// decided by the entries it binds.
    fn collide(
        &mut self,
        listing: &mut Listing,
        name: &PathName,
        [b, f, i]: [Option<u64>; 3],
        values: &Values,
        note_added: bool,
    ) -> ContentResult<()> {
        if self.named(listing.target, name)?.is_some() {
            return Ok(());
        }
        let base = Values::entry(&values.b, b);
        let ours = Values::entry(&values.f, f);
        let theirs = Values::entry(&values.i, i);
        if self.rerunnable()
            && [base, ours, theirs]
                .iter()
                .any(|entry| entry.is_some_and(|entry| is_directory(Some(entry.value))))
        {
            // A folder at a name both sides rebound: walking ours decides
            // which survives and whose serial carries it.
            self.rerun = true;
            return Ok(());
        }
        let folder = |entry: Option<EntryFacts>| is_directory(entry.map(|entry| entry.value));
        if let (true, true, Some(fe), Some(ie)) = (folder(ours), folder(theirs), ours, theirs) {
            let alone = Values::get(&values.i, Some(fe.serial)).is_none()
                && Values::get(&values.f, Some(ie.serial)).is_none();
            if alone {
                self.added(listing.target, name, fe.serial, values)?;
                let path = join(&self.slot_path(listing)?, name);
                self.name_decided(listing.target, name, Some(ie.serial))?;
                return self.absorb(base, fe, ie, path);
            }
        }
        if folder(ours) || folder(theirs) {
            // Which of them the name binds is settled with the folders.
            if let Some(added) = f {
                self.added(listing.target, name, added, values)?;
            }
            return self.settle_name(listing.target, name);
        }
        let path = join(&self.slot_path(listing)?, name);
        let write = !self.rerunnable();
        let entries = self.with_both([base, ours, theirs])?;
        let [_, ours, theirs] = entries;
        let ruled = self.decider.lww.len();
        let kept = ours
            .or(theirs)
            .filter(|_| ours.is_none() || theirs.is_none());
        let result = match self.decide_writing(&path, entries, write)? {
            // Its content is the base's there, and no rule took it: a folder
            // kept whole keeps the name, and so does a file moved to it.
            Some(None)
                if self.decider.lww.len() == ruled
                    && (listing.whole || self.shared(kept.map(|kept| kept.serial))?) =>
            {
                Some(kept.map(Ok))
            }
            Some(result) => Some(self.merge_replaced(&path, [base, ours, theirs], result)?),
            None => None,
        };
        let Some(result) = result.filter(|result| write || !matches!(result, Some(Err(_)))) else {
            // A file written, or given merged metadata, where both sides
            // bound a name: walking ours decides which serial carries it,
            // and this walk writes nothing.
            self.rerun = true;
            return Ok(());
        };
        if note_added {
            if let (Some(Ok(entry)), Some(added)) = (&result, f) {
                if entry.serial == added {
                    self.added(listing.target, name, added, values)?;
                }
            }
        }
        let carrier = self.carrier(result, theirs)?;
        if let Some(lost) = f.filter(|lost| carrier != Some(*lost)) {
            let new = Values::get(&values.b, Some(lost)).is_none()
                && Values::get(&values.i, Some(lost)).is_none();
            if new {
                self.drop_new(lost)?;
            }
        }
        if listing.from.is_none() {
            // No pass writes the names of a folder `into` keeps whole.
            self.settle_name(listing.target, name)?;
        }
        self.name_decided(listing.target, name, carrier)
    }

    /// True for an entry both sides hold.
    pub(super) fn shared(&self, serial: Option<u64>) -> ContentResult<bool> {
        let Some(serial) = serial else {
            return Ok(false);
        };
        Ok(!self.alone(Place::From, serial)? && !self.alone(Place::Into, serial)?)
    }

    /// Records the binding decided at one name.
    pub(super) fn name_decided(
        &mut self,
        target: u64,
        name: &PathName,
        binding: Option<u64>,
    ) -> ContentResult<()> {
        self.spill
            .insert(NAMED, placed(target, name), put_binding(binding))
    }

    /// The binding decided at one name.
    pub(super) fn named(&self, target: u64, name: &PathName) -> ContentResult<Option<Option<u64>>> {
        let bytes = self.spill.named(target, name)?;
        bytes.map(|bytes| Ok(read_binding(&bytes)?.0)).transpose()
    }

    /// Two directories at one name: `from`'s `fe`'s names go into `into`'s
    /// `ie`, against the base's directory there.
    pub(super) fn absorb(
        &mut self,
        base: Option<EntryFacts>,
        fe: EntryFacts,
        ie: EntryFacts,
        path: String,
    ) -> ContentResult<()> {
        let base_directory = base.filter(|entry| is_directory(Some(entry.value)));
        // A folder kept whole is no longer, once the other side's one, made
        // again in its place, is merged with it: what it holds is settled again.
        let whole = match base_directory.map(|base| base.serial) {
            Some(base) if base == fe.serial => self.revived(base)?,
            Some(base) if base == ie.serial => self.whole(Place::Into, base)?,
            _ => false,
        };
        self.settling.split |= whole;
        self.settling.again |= whole;
        self.settling.whole = None;
        let mut target = fe.serial.to_be_bytes().to_vec();
        if let Some(entry) = base_directory {
            target.extend_from_slice(&entry.serial.to_be_bytes());
        }
        self.spill
            .insert(ABSORB, single(fe.serial), ie.serial.to_be_bytes().to_vec())?;
        self.spill.insert(TARGET, single(ie.serial), target)?;
        self.settling.moved = true;
        // What was settled in either of them has other neighbours now.
        self.settle_again(fe.serial, ie.serial)?;
        self.settle_again(ie.serial, ie.serial)?;
        let mut inner = Listing {
            target: ie.serial,
            base: base_directory.map(|entry| entry.value.content_root),
            from: Some(fe.value.content_root),
            into: Some(ie.value.content_root),
            path: PathSlot::Known(path),
            whole: false,
        };
        self.names(&mut inner, Mode::Decide)?;
        match base_directory.filter(|base| base.serial != fe.serial) {
            Some(base) => self.put_back(base.value.content_root, fe.value.content_root, ie.serial),
            None => Ok(()),
        }
    }

    /// What `from` put back into a folder it moved or made again, at the name
    /// the base has it at in the folder there, is no changed name: it is
    /// settled in `target` where `into` binds something else, or nothing.
    fn put_back(&mut self, base: ObjectId, from: ObjectId, target: u64) -> ContentResult<()> {
        let reader = self.reader;
        list_directory(reader, from, |name, serial| {
            if lookup(reader, DirectoryRoot(base), name)? == Some(serial)
                && self.name_in(self.into, target, name)? != Some(serial)
            {
                self.settle_name(target, name)?;
            }
            Ok(true)
        })
    }

    /// `from` bound `serial` at `name`: one `into` deleted is resurrected from
    /// `from`; a directory `into` holds elsewhere is checked for a second move
    /// and for a cycle, also when an older base does not hold it; anything else
    /// new to the base needs nothing.
    fn added(
        &mut self,
        target: u64,
        name: &PathName,
        serial: u64,
        values: &Values,
    ) -> ContentResult<()> {
        let from = Values::get(&values.f, Some(serial));
        let deleted = Values::get(&values.i, Some(serial)).is_none();
        if Values::get(&values.b, Some(serial)).is_none() && (deleted || !is_directory(from)) {
            return Ok(());
        }
        if (deleted || is_directory(from)) && self.rerunnable() {
            // Theirs bound elsewhere what ours deleted, or moved a folder
            // (which ours may have moved too, or moved a folder into):
            // walking ours decides both.
            self.rerun = true;
            return Ok(());
        }
        if deleted {
            return self.resurrect(serial, from);
        }
        if is_directory(from) && self.spill.get(MOVED, single(serial))?.is_none() {
            if self.moved_along(target, name, serial)? {
                // `into` holds it elsewhere, and there it stays.
                return match self.held(serial)? {
                    Some(_) => Ok(()),
                    None => self.set_held(serial, Place::Into),
                };
            }
            let mut bytes = target.to_be_bytes().to_vec();
            bytes.extend_from_slice(name.as_bytes());
            self.spill.insert(MOVED, single(serial), bytes)?;
        }
        Ok(())
    }

    /// True when `from` holds `serial` in `target` only because it moved the
    /// folder merged into `target`, where the base already bound it.
    fn moved_along(&self, target: u64, name: &PathName, serial: u64) -> ContentResult<bool> {
        let Some((absorbed, _)) = self.target(target)? else {
            return Ok(false);
        };
        Ok(match listing(self.value(BASE, absorbed)?) {
            Some(root) => lookup(self.reader, DirectoryRoot(root), name)? == Some(serial),
            None => false,
        })
    }

    /// Writing pass at one name: the binding the result holds there.
    fn result_name(
        &mut self,
        listing: &Listing,
        name: &PathName,
        [b, f, i]: [Option<u64>; 3],
        values: &Values,
    ) -> ContentResult<Option<u64>> {
        if let Some(binding) = self.named(listing.target, name)? {
            return Ok(binding);
        }
        if i == f {
            return Ok(i);
        }
        if i != b {
            return Err(ContentError::InvalidRecord("merge name without a decision"));
        }
        // A folder both sides hold leaves a name for its other place only.
        if let Some(b) = b.filter(|b| is_directory(Values::get(&values.i, Some(*b)))) {
            let elsewhere = self.marked(MOVED, b)? || self.held(b)?.is_some();
            if !elsewhere && Values::get(&values.f, Some(b)).is_some() {
                return Err(ContentError::InvalidRecord("merge folder left out"));
            }
        }
        // An entry held where `into` has it stays where `from` removed it, and
        // a folder does not go where `from` put it.
        if let Some(f) = f {
            let folder = is_directory(Values::get(&values.f, Some(f)));
            if !folder || self.held(f)? != Some(Place::Into) {
                return Ok(Some(f));
            }
        }
        match b {
            Some(b) if self.held(b)? == Some(Place::Into) => Ok(Some(b)),
            _ => Ok(None),
        }
    }

    /// The bindings recorded for `target` outside its name points, by name.
    fn extras(&self, target: u64) -> ContentResult<Vec<(PathName, Option<u64>)>> {
        let mut extras = Vec::new();
        let mut after = single(target);
        loop {
            let keys = self.spill.keys_after(EXTRA, Some(after))?;
            let ours = keys.iter().take_while(|key| first(key) == target);
            for key in ours.clone() {
                let bytes = self
                    .spill
                    .get(EXTRA, *key)?
                    .ok_or(ContentError::InvalidRecord("merge extra binding"))?;
                let (binding, name) = read_binding(&bytes)?;
                extras.push((PathName::from_bytes(name)?, binding));
            }
            match keys.last() {
                Some(last) if ours.count() == keys.len() => after = *last,
                _ => break,
            }
        }
        extras.sort_by(|x, y| x.0.as_bytes().cmp(y.0.as_bytes()));
        Ok(extras)
    }

    /// Records one binding of `target` that its name points do not give.
    pub(super) fn extra(
        &mut self,
        target: u64,
        name: &PathName,
        binding: Option<u64>,
    ) -> ContentResult<()> {
        let mut bytes = put_binding(binding);
        bytes.extend_from_slice(name.as_bytes());
        self.spill.insert(EXTRA, placed(target, name), bytes)
    }

    /// True when `serial` is not written: absorbed into another directory,
    /// or held by one side alone and left unbound.
    pub(super) fn absorbed(&self, serial: u64) -> ContentResult<bool> {
        Ok(self.spill.get(ABSORB, single(serial))?.is_some()
            || self.spill.get(DROP, single(serial))?.is_some())
    }

    /// The listing's path, named once.
    pub(super) fn slot_path(&mut self, listing: &mut Listing) -> ContentResult<String> {
        if let PathSlot::Name(side, serial) = listing.path {
            listing.path = PathSlot::Known(self.path(side, serial)?);
        }
        match &listing.path {
            PathSlot::Known(path) => Ok(path.clone()),
            PathSlot::Name(..) => unreachable!("named above"),
        }
    }

    /// Marks a serial `from` bound that `into` deleted as resurrected with
    /// its whole subtree as `from` holds it.
    pub(super) fn resurrect(&mut self, serial: u64, from: Option<InodeValue>) -> ContentResult<()> {
        if self.spill.get(REVIVE_ALL, single(serial))?.is_some() {
            return Ok(());
        }
        self.settling.resurrects = true;
        self.spill.insert(REVIVE_ALL, single(serial), Vec::new())?;
        if let Some(root) = listing(from) {
            self.resurrect_below(root)?;
        }
        Ok(())
    }
}
